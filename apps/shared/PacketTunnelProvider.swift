import Foundation
import Network
import NetworkExtension
import os

/// Runs the Kestrel (Geph5) engine inside the packet tunnel, on iPhone and
/// Mac: packets from the system go into the engine's IP stack, and its
/// replies come back out.
///
/// The tunnel only counts as up while the engine has a session with an exit:
/// it says Connecting until the first one (up to `firstSessionWait`), and
/// `reasserting` whenever it has none, so the system and the app never show
/// Connected while nothing gets through. After sleep and on every network
/// change it looks the disguised addresses up again on the new network and
/// tells the engine to dial again at once.
final class PacketTunnelProvider: NEPacketTunnelProvider {
    private let log = Logger(subsystem: "dev.mandip.kestrel", category: "tunnel")
    /// Read by the packet threads, the health queue and the provider's own.
    private let runningLock = OSAllocatedUnfairLock(initialState: false)
    private var running: Bool {
        get { runningLock.withLock { $0 } }
        set { runningLock.withLock { $0 = newValue } }
    }

    /// start_client keeps the first config it gets for the life of the
    /// process, so a start that reaches a process whose engine already ran
    /// (the moment between a stop and the process leaving) can't apply new
    /// settings: it fails and leaves, and the next start gets a fresh process.
    private static var engineStarted = false
    static let firstSessionWait: TimeInterval = 10
    /// No session for this long: the tunnel says it is reasserting.
    static let reassertAfter: TimeInterval = 4

    /// Health checks, network changes and engine calls, one at a time.
    private let queue = DispatchQueue(label: "dev.mandip.kestrel.tunnel.health")
    private var health = EngineHealth(state: "unknown")
    private var downSince: Date?
    private var healthTimer: DispatchSourceTimer?
    private var pathMonitor: NWPathMonitor?
    private var lastPathKey: String?
    private var pendingChange: DispatchWorkItem?
    /// The Wi-Fi or cellular interface, for lookups outside the tunnel.
    private var physicalInterface: UInt32 = 0
    /// The exits as the engine got them (for looking their disguised addresses up again).
    private var exits: [[String: Any]] = []
    private var lastReset: (at: Date, reason: String, accepted: Bool)?

    override func startTunnel(options: [String: NSObject]?, completionHandler: @escaping (Error?) -> Void) {
        log.info("startTunnel")
        if Self.engineStarted {
            log.info("engine already ran in this process; leaving so the next start is fresh")
            completionHandler(fail("Kestrel is restarting its tunnel to apply new settings.", code: 2))
            DispatchQueue.global().asyncAfter(deadline: .now() + 0.3) { exit(0) }
            return
        }
        guard let proto = protocolConfiguration as? NETunnelProviderProtocol,
              let saved = proto.providerConfiguration?["config"] as? String else {
            completionHandler(fail("This device has no Kestrel key yet. Open Kestrel and add it."))
            return
        }
        let config: String
        do {
            config = try Engine.prepare(configJSON: saved, cacheDirectory: Engine.defaultCacheDirectory())
        } catch {
            completionHandler(fail("Could not prepare the engine: \(error.localizedDescription)"))
            return
        }
        let host = (proto.serverAddress ?? "").split(separator: ":").first.map(String.init) ?? "127.0.0.1"

        let settings = NEPacketTunnelNetworkSettings(tunnelRemoteAddress: host)
        let v4 = NEIPv4Settings(addresses: ["100.89.0.2"], subnetMasks: ["255.255.255.255"])
        v4.includedRoutes = [NEIPv4Route.default()]
        settings.ipv4Settings = v4
        // Route IPv6 in too, so nothing leaks around the tunnel. The exit is
        // IPv4-only, and apps fall back to IPv4 on their own.
        let v6 = NEIPv6Settings(addresses: ["fd89::2"], networkPrefixLengths: [128])
        v6.includedRoutes = [NEIPv6Route.default()]
        settings.ipv6Settings = v6
        // Lookups go to the exit, which answers them (and applies Shield).
        let dns = NEDNSSettings(servers: ["1.1.1.1", "9.9.9.9"])
        dns.matchDomains = [""]
        settings.dnsSettings = dns
        settings.mtu = 1450

        setTunnelNetworkSettings(settings) { [weak self] error in
            guard let self else { return }
            if let error {
                completionHandler(self.fail("The system refused the tunnel settings: \(error.localizedDescription)"))
                return
            }
            do {
                try Engine.start(configJSON: config)
            } catch {
                completionHandler(self.fail(error.localizedDescription))
                return
            }
            Self.engineStarted = true
            self.running = true
            self.exits = Self.exits(inConfig: config)
            self.readFromSystem()
            self.startWritingToSystem()
            self.watchNetwork()
            // Connected only once an exit answers: wait for the first
            // session, then report up either way and keep watching.
            self.queue.async {
                let deadline = Date().addingTimeInterval(Self.firstSessionWait)
                var health = Engine.health()
                while !health.connected, Date() < deadline, self.running {
                    Thread.sleep(forTimeInterval: 0.25)
                    health = Engine.health()
                }
                guard self.running else {
                    // stopped while it waited: the start is over
                    completionHandler(self.fail("The tunnel was stopped before an exit answered."))
                    return
                }
                self.health = health
                self.downSince = health.connected ? nil : Date().addingTimeInterval(-Self.firstSessionWait)
                self.log.info("tunnel up; engine \(health.state, privacy: .public)")
                completionHandler(nil)
                if !health.connected { self.reasserting = true }
                self.startHealthChecks()
            }
        }
    }

    override func stopTunnel(with reason: NEProviderStopReason, completionHandler: @escaping () -> Void) {
        log.info("stopTunnel reason=\(reason.rawValue, privacy: .public)")
        running = false
        healthTimer?.cancel()
        healthTimer = nil
        pathMonitor?.cancel()
        pathMonitor = nil
        completionHandler()
        // The engine lives for the life of the process; leave so the next
        // start gets a fresh one.
        DispatchQueue.global().asyncAfter(deadline: .now() + 0.5) { exit(0) }
    }

    /// The app asks the tunnel things it can't see itself:
    ///   "report"              the engine's state and recent log lines
    ///   "health"              whether an exit answers, why not, and since when
    ///   "reset"               dial again now (Try Again); answers whether the
    ///                         engine could (an older engine can't)
    ///   "exit:<request>"      the exit's answer about this device (status,
    ///                         shield-pause, shield-resume), via the tunnel
    override func handleAppMessage(_ messageData: Data, completionHandler: ((Data?) -> Void)?) {
        let message = String(decoding: messageData, as: UTF8.self)
        if message == "health" || message == "reset" {
            queue.async {
                var reply = self.healthReply()
                if message == "reset" {
                    self.networkChanged("retry")
                    reply = self.healthReply()
                    reply["reset_accepted"] = self.lastReset?.accepted ?? false
                }
                completionHandler?(try? JSONSerialization.data(withJSONObject: reply))
            }
            return
        }
        // Engine calls block; keep them off the provider's queue.
        DispatchQueue.global(qos: .userInitiated).async {
            let reply: [String: Any]
            if message.hasPrefix("exit:") {
                switch Engine.exitReport(String(message.dropFirst("exit:".count))) {
                case .success(let report): reply = ["exit": report]
                case .failure(let err): reply = ["error": err.message]
                }
            } else {
                var r: [String: Any] = ["state": Engine.connectionState(), "logs": Engine.recentLogs(30)]
                self.queue.sync {
                    if let reset = self.lastReset {
                        r["last_reset"] = "\(reset.reason) at \(reset.at.formatted(date: .omitted, time: .standard)), "
                            + (reset.accepted ? "engine dialled again" : "engine has no reset hook yet")
                    }
                }
                reply = r
            }
            completionHandler?(try? JSONSerialization.data(withJSONObject: reply))
        }
    }

    override func sleep(completionHandler: @escaping () -> Void) {
        log.info("sleep")
        completionHandler()
    }

    /// Sessions opened before the sleep may be dead: the engine checks each
    /// still answers now (closing the ones that don't) rather than wait for
    /// them to time out, and dials again without waiting out its backoff.
    override func wake() {
        log.info("wake")
        queue.async { self.networkChanged("wake") }
    }

    // MARK: - Health

    private func startHealthChecks() {
        let timer = DispatchSource.makeTimerSource(queue: queue)
        timer.schedule(deadline: .now() + 2, repeating: 2, leeway: .milliseconds(500))
        timer.setEventHandler { [weak self] in self?.checkHealth() }
        healthTimer = timer
        timer.resume()
    }

    /// On `queue`.
    private func checkHealth() {
        guard running else { return }
        let now = Engine.health()
        if now.connected {
            if downSince != nil { log.info("an exit answers again") }
            downSince = nil
            if reasserting { reasserting = false }
        } else {
            if downSince == nil {
                downSince = Date()
                log.info("no session with an exit (\(now.reason ?? "no reason given", privacy: .public))")
            }
            if !reasserting, let since = downSince, Date().timeIntervalSince(since) >= Self.reassertAfter {
                reasserting = true
            }
        }
        health = now
    }

    /// On `queue`.
    private func healthReply() -> [String: Any] {
        var reply: [String: Any] = ["state": health.state]
        if let reason = health.reason { reply["reason"] = reason }
        if let downSince { reply["down_since"] = downSince.timeIntervalSince1970 }
        if let reset = lastReset, reset.reason != "retry" {
            reply["reset_at"] = reset.at.timeIntervalSince1970
            reply["reset_accepted"] = reset.accepted
        }
        return reply
    }

    // MARK: - Network changes

    /// Follows the default path (the Wi-Fi or cellular network under the
    /// tunnel). A new network, or the network coming back, is a reset.
    private func watchNetwork() {
        let monitor = NWPathMonitor(prohibitedInterfaceTypes: [.other])
        monitor.pathUpdateHandler = { [weak self] path in self?.defaultPathChanged(path) }
        monitor.start(queue: queue)
        pathMonitor = monitor
    }

    /// On `queue`.
    private func defaultPathChanged(_ path: Network.NWPath) {
        let interface = path.availableInterfaces.first
        physicalInterface = interface.map { UInt32($0.index) } ?? 0
        let key = path.status == .satisfied
            ? "\(interface?.name ?? "?") " + path.gateways.map { "\($0)" }.joined(separator: ",")
            : "unsatisfied"
        let previous = lastPathKey
        lastPathKey = key
        // the first answer is the network the tunnel started on
        guard let previous, previous != key, path.status == .satisfied else { return }
        log.info("network changed: \(previous, privacy: .public) -> \(key, privacy: .public)")
        // a change comes in bursts (interface, then gateway): act once it settles
        pendingChange?.cancel()
        let work = DispatchWorkItem { [weak self] in self?.networkChanged("network-change") }
        pendingChange = work
        queue.asyncAfter(deadline: .now() + 1, execute: work)
    }

    /// Looks the disguised addresses up again on the network now under the
    /// tunnel and tells the engine to dial again. On `queue`.
    private func networkChanged(_ reason: String) {
        guard running else { return }
        let interface = physicalInterface
        let lookedUp = Engine.disguiseURLs(exits: exits)
        let addrs = Engine.disguiseAddresses(exits: exits) { ScopedLookup.resolveAll($0, interface: interface) }
        let urls = lookedUp.filter { addrs[$0.key] != nil }
        let reply = Engine.networkChanged(reason: reason, disguiseAddrs: addrs, disguiseURLs: urls)
        let accepted = reply != nil
        // the engine learns exits and new disguised addresses from the exits'
        // reports: follow its list
        if let disguises = reply?["disguises"] as? [String: String] {
            exits = Engine.exits(exits, withDisguises: disguises)
        }
        lastReset = (Date(), reason, accepted)
        log.info("\(reason, privacy: .public): disguised addresses for \(addrs.count) exits; engine reset \(accepted ? "done" : "not supported", privacy: .public)")
        if let reply { lookUpNewDisguises(after: reply, lookedUp: lookedUp) }
        checkHealth()
    }

    /// The engine's answer named a disguised address on a host the tunnel
    /// didn't look up (or refused a lookup as stale), so the engine has no
    /// usable address for it: look those hosts up now and hand them over in
    /// one more call that closes no sessions. That call's answer is only
    /// followed (its list kept), never looked up again, so this can't loop.
    /// On `queue`.
    private func lookUpNewDisguises(after reply: [String: Any], lookedUp: [String: String]) {
        let cities = Set(Engine.citiesToLookUpAgain(reply: reply, lookedUp: lookedUp).map { $0.lowercased() })
        guard !cities.isEmpty else { return }
        let changed = exits.filter { exit in
            guard let city = exit["city"] as? String else { return false }
            return cities.contains(city.lowercased())
        }
        let interface = physicalInterface
        let addrs = Engine.disguiseAddresses(exits: changed) { ScopedLookup.resolveAll($0, interface: interface) }
        guard !addrs.isEmpty else {
            log.info("new disguised addresses for \(cities.count) exits did not resolve")
            return
        }
        let urls = Engine.disguiseURLs(exits: changed).filter { addrs[$0.key] != nil }
        let again = Engine.networkChanged(reason: Engine.addressesReason, disguiseAddrs: addrs, disguiseURLs: urls)
        if let disguises = again?["disguises"] as? [String: String] {
            exits = Engine.exits(exits, withDisguises: disguises)
        }
        log.info("looked up new disguised addresses for \(addrs.count) exits; engine \(again != nil ? "took them" : "did not answer", privacy: .public)")
    }

    /// The exit list in a prepared engine config.
    static func exits(inConfig config: String) -> [[String: Any]] {
        let cfg = (try? JSONSerialization.jsonObject(with: Data(config.utf8))) as? [String: Any]
        return (cfg?["kestrel_device"] as? [String: Any])?["exits"] as? [[String: Any]] ?? []
    }

    private func readFromSystem() {
        packetFlow.readPackets { [weak self] packets, _ in
            guard let self, self.running else { return }
            for packet in packets {
                packet.withUnsafeBytes { raw in
                    guard let base = raw.baseAddress else { return }
                    _ = send_pkt(base.assumingMemoryBound(to: CChar.self), Int32(raw.count))
                }
            }
            self.readFromSystem()
        }
    }

    private func startWritingToSystem() {
        let thread = Thread { [weak self] in
            var buffer = [CChar](repeating: 0, count: 65_536)
            while self?.running == true {
                let n = buffer.withUnsafeMutableBufferPointer { recv_pkt($0.baseAddress, Int32($0.count)) }
                guard n > 0, let self else { continue }
                let packet = buffer.withUnsafeBytes { Data($0.prefix(Int(n))) }
                let family = (packet.first ?? 0x40) >> 4 == 6 ? AF_INET6 : AF_INET
                self.packetFlow.writePackets([packet], withProtocols: [NSNumber(value: family)])
            }
        }
        thread.name = "kestrel-down"
        thread.stackSize = 1 << 20
        thread.start()
    }

    private func fail(_ message: String, code: Int = 1) -> NSError {
        log.error("\(message, privacy: .public)")
        return NSError(domain: "dev.mandip.kestrel", code: code, userInfo: [NSLocalizedDescriptionKey: message])
    }
}
