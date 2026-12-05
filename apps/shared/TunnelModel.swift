import Foundation
import NetworkExtension
#if os(iOS)
import UIKit
#elseif os(macOS)
import AppKit
import CoreWLAN
#endif

/// What the exit says about this device (asked through the tunnel).
struct ExitReport: Equatable {
    struct Shield: Equatable {
        var on: Bool
        var pausedUntil: Date?
        var lookups24h: Int
        var blocked24h: Int
        var blockedTotal: Int
        /// Blocked lookups per hour, oldest first, ending with this hour.
        var hourly: [Int]
        var top: [(domain: String, count: Int)]
        /// Just blocked for this device, newest first.
        var recent: [Blocked] = []
        /// Domains this device let through, and those let through on every device.
        var allowed: [String] = []
        var allowedEverywhere: [String] = []

        static func == (a: Shield, b: Shield) -> Bool {
            a.on == b.on && a.pausedUntil == b.pausedUntil && a.lookups24h == b.lookups24h
                && a.blocked24h == b.blocked24h && a.blockedTotal == b.blockedTotal && a.hourly == b.hourly
                && a.top.map(\.domain) == b.top.map(\.domain) && a.top.map(\.count) == b.top.map(\.count)
                && a.recent == b.recent && a.allowed == b.allowed && a.allowedEverywhere == b.allowedEverywhere
        }

        var paused: Bool { (pausedUntil ?? .distantPast) > Date() }
        var active: Bool { on && !paused }
        /// Share of lookups that were trackers, 0...1.
        var share: Double { lookups24h == 0 ? 0 : Double(blocked24h) / Double(lookups24h) }
    }

    struct Blocked: Equatable, Hashable {
        var domain: String
        var count: Int
        var last: Date
    }

    var device: String
    var stealth: Bool
    /// The session keys came from X25519 and ML-KEM-768 together.
    var quantumSafe: Bool
    var exitCity: String
    var exitCountry: String
    var shield: Shield
    /// All of the owner's exits, as the exit tells it.
    var exits: [KestrelExit]
    /// How this device reached the exit: "direct" or "disguised" (the engine says).
    var link: String

    init(device: String, stealth: Bool, quantumSafe: Bool = true, exitCity: String, exitCountry: String,
         shield: Shield, exits: [KestrelExit] = [], link: String = "direct") {
        self.link = link
        self.device = device
        self.stealth = stealth
        self.quantumSafe = quantumSafe
        self.exitCity = exitCity
        self.exitCountry = exitCountry
        self.shield = shield
        self.exits = exits
    }

    init?(json: [String: Any]) {
        guard let device = json["device"] as? String else { return nil }
        let exit = json["exit"] as? [String: Any] ?? [:]
        let s = json["shield"] as? [String: Any] ?? [:]
        let int = { (v: Any?) in (v as? NSNumber)?.intValue ?? 0 }
        let paused = int(s["paused_until"])
        self.device = device
        stealth = json["stealth"] as? Bool ?? false
        quantumSafe = json["quantum_safe"] as? Bool ?? false
        exits = (json["exits"] as? [[String: Any]] ?? []).compactMap { e in
            guard let city = e["city"] as? String, let endpoint = e["endpoint"] as? String,
                  let key = e["pubkey"] as? String, key.count == 64, key.allSatisfy(\.isHexDigit) else { return nil }
            let disguise = (e["disguise"] as? String).flatMap { $0.hasPrefix("wss://") ? $0 : nil }
            return KestrelExit(c: city, e: endpoint, k: key, d: disguise)
        }
        link = json["link"] as? String ?? "direct"
        exitCity = exit["city"] as? String ?? ""
        exitCountry = exit["country"] as? String ?? ""
        shield = Shield(
            on: s["enabled"] as? Bool ?? true,
            pausedUntil: paused > 0 ? Date(timeIntervalSince1970: TimeInterval(paused)) : nil,
            lookups24h: int(s["lookups_24h"]),
            blocked24h: int(s["blocked_24h"]),
            blockedTotal: int(s["blocked_total"]),
            hourly: (s["hourly"] as? [Any] ?? []).map(int),
            top: (s["top"] as? [[Any]] ?? []).compactMap { pair in
                guard pair.count == 2, let d = pair[0] as? String else { return nil }
                return (d, int(pair[1]))
            },
            recent: (s["recent"] as? [[String: Any]] ?? []).compactMap { r in
                guard let d = r["domain"] as? String else { return nil }
                return Blocked(domain: d, count: int(r["count"]), last: Date(timeIntervalSince1970: TimeInterval(int(r["last"]))))
            },
            allowed: s["allowed"] as? [String] ?? [],
            allowedEverywhere: s["allowed_everywhere"] as? [String] ?? []
        )
    }
}

@MainActor
final class TunnelModel: ObservableObject {
    @Published var loaded = false
    @Published var device: DeviceKey?
    @Published var status: NEVPNStatus = .invalid
    @Published var connectedSince: Date?
    @Published var publicIP: String?
    @Published var onDemand = false
    @Published var trustedNetworks: [String] = []
    @Published var report: ExitReport?
    @Published var error: String?
    /// All of the owner's exits this device knows (from its setup code, or
    /// learned from an exit's report), and the one to stay on (nil: automatic).
    @Published var exits: [KestrelExit] = []
    @Published var exitChoice: String?
    /// nil: automatic (direct, disguised when direct doesn't answer); "disguised": always.
    @Published var link: String?

    private var manager: NETunnelProviderManager?
    private var observer: NSObjectProtocol?
    private var reportTask: Task<Void, Never>?
    private let defaults = UserDefaults.standard

    var isOn: Bool { status == .connected }
    var isBusy: Bool { [.connecting, .disconnecting, .reasserting].contains(status) }

    func load() async {
        trustedNetworks = defaults.stringArray(forKey: "trustedNetworks") ?? []
        exits = (defaults.data(forKey: "exits")).flatMap { try? JSONDecoder().decode([KestrelExit].self, from: $0) } ?? []
        exitChoice = defaults.string(forKey: "exitChoice")
        link = defaults.string(forKey: "link")
        switch await Self.savedManager() {
        case .manager(let m):
            manager = m
            settingsUnreadable = false
        case .none:
            manager = nil
            settingsUnreadable = false
        case .unreadable(let why):
            // Not "no key yet": the key is most likely still saved. Don't open
            // setup (a second setup would make a second VPN configuration);
            // say so and read again shortly.
            settingsUnreadable = true
            error = "The system didn't hand back Kestrel's VPN settings (\(why)). Kestrel will try again in a moment."
            scheduleReload()
        }
        if let proto = manager?.protocolConfiguration as? NETunnelProviderProtocol,
           let raw = proto.providerConfiguration?["key"] as? String {
            device = DeviceKey.parse(raw)
            if exits.isEmpty, let x = device?.x { exits = x }
        }
        onDemand = manager?.isOnDemandEnabled ?? false
        observe()
        // Settings saved by an older build are brought up to date (stealth
        // link, packet size, the exit list) here, once the tunnel is off:
        // saving while connected can drop the connection.
        refreshStatus()
        loaded = true
    }

    /// The configuration could not be read: true until a read works. While
    /// it is true the app doesn't ask for a key.
    @Published var settingsUnreadable = false
    private var reloadTask: Task<Void, Never>?

    private func scheduleReload() {
        guard reloadTask == nil else { return }
        reloadTask = Task { [weak self] in
            // every 5 s for the first two minutes, then every 30 s, until a read works
            var attempt = 0
            while true {
                try? await Task.sleep(nanoseconds: attempt < 24 ? 5_000_000_000 : 30_000_000_000)
                attempt += 1
                guard let self, self.settingsUnreadable else { break }
                switch await Self.savedManager() {
                case .unreadable:
                    continue
                case .none:
                    // read fine, and there is truly nothing: not set up
                    self.settingsUnreadable = false
                    self.error = nil
                case .manager(let m):
                    self.manager = m
                    self.settingsUnreadable = false
                    self.error = nil
                    if let raw = (m.protocolConfiguration as? NETunnelProviderProtocol)?.providerConfiguration?["key"] as? String {
                        self.device = DeviceKey.parse(raw)
                        if self.exits.isEmpty, let x = self.device?.x { self.exits = x }
                    }
                    self.onDemand = m.isOnDemandEnabled
                    self.refreshStatus()
                }
                break
            }
            self?.reloadTask = nil
        }
    }

    enum SavedConfiguration {
        case manager(NETunnelProviderManager)
        /// This app has no VPN configuration (not set up yet).
        case none
        /// macOS didn't answer; the configuration may well be there.
        case unreadable(String)
    }

    /// This app's saved VPN configuration, the one holding the key. macOS can
    /// fail to answer for a moment (while another save is in flight), so it
    /// asks a few times; a read that keeps failing is reported as such, never
    /// as "not set up".
    static func savedManager() async -> SavedConfiguration {
        var lastError: Error?
        for attempt in 0..<5 {
            do {
                let managers = try await NETunnelProviderManager.loadAllFromPreferences()
                let withKey = managers.first { m in
                    (m.protocolConfiguration as? NETunnelProviderProtocol)?.providerConfiguration?["key"] != nil
                }
                if let m = withKey ?? managers.first { return .manager(m) }
                return .none
            } catch {
                lastError = error
                if attempt < 4 { try? await Task.sleep(nanoseconds: UInt64(300_000_000 * (attempt + 1))) }
            }
        }
        NSLog("Kestrel: could not read the VPN configuration: \(lastError?.localizedDescription ?? "?")")
        return .unreadable(lastError?.localizedDescription ?? "no answer")
    }

    private func observe() {
        guard observer == nil else { return }
        observer = NotificationCenter.default.addObserver(forName: .NEVPNStatusDidChange, object: nil, queue: .main) { [weak self] _ in
            Task { @MainActor in self?.refreshStatus() }
        }
    }

    private var attempting = false

    private func refreshStatus() {
        let conn = manager?.connection
        let previous = status
        status = conn?.status ?? .invalid
        if status == .connected { attempting = false }
        // A start that ends in Off: ask the system why, and say so.
        if status == .disconnected, attempting, previous != .disconnected, let conn {
            attempting = false
            conn.fetchLastDisconnectError { [weak self] err in
                guard let err = err as NSError? else { return }
                Task { @MainActor in self?.error = TunnelModel.explain(err) }
            }
        }
        connectedSince = status == .connected ? conn?.connectedDate : nil
        if status == .connected {
            if previous != .connected {
                Task { await checkAddress() }
                startReports()
            }
        } else {
            publicIP = nil
            reportTask?.cancel()
            reportTask = nil
            if status == .disconnected { Task { await applyConfigIfIdle() } }
        }
    }

    /// Asks Cloudflare which address we appear from: the exit's, if all is well.
    func checkAddress() async {
        guard let url = URL(string: "https://1.1.1.1/cdn-cgi/trace") else { return }
        for _ in 0..<3 {
            if let (data, _) = try? await URLSession.shared.data(from: url),
               let text = String(data: data, encoding: .utf8),
               let line = text.split(separator: "\n").first(where: { $0.hasPrefix("ip=") }) {
                publicIP = String(line.dropFirst(3))
                return
            }
            try? await Task.sleep(nanoseconds: 1_500_000_000)
        }
    }

    // MARK: - The exit's report

    /// Keeps the exit's report fresh while connected.
    private func startReports() {
        reportTask?.cancel()
        reportTask = Task { [weak self] in
            // the first session takes a moment to come up
            try? await Task.sleep(nanoseconds: 1_000_000_000)
            while !Task.isCancelled {
                await self?.askExit("status")
                try? await Task.sleep(nanoseconds: 30_000_000_000)
            }
        }
    }

    func refreshReport() async {
        guard isOn else { return }
        await askExit("status")
    }

    /// Pauses Shield on this device for an hour (a site that needs a blocked
    /// domain), or ends the pause.
    func setShieldPaused(_ paused: Bool) async {
        await askExit(paused ? "shield-pause" : "shield-resume")
    }

    /// Lets a domain through Shield for this device, or for all of them.
    func allow(_ domain: String, everywhere: Bool = false) async {
        await askExit("\(everywhere ? "shield-allow-all" : "shield-allow").\(domain)")
    }

    /// Blocks a domain again (undoes either kind of allow).
    func unallow(_ domain: String) async {
        await askExit("shield-unallow.\(domain)")
    }

    private func askExit(_ request: String) async {
        guard let reply = await message("exit:\(request)") else { return }
        if let json = reply["exit"] as? [String: Any], let report = ExitReport(json: json) {
            self.report = report
            await learnExits(report.exits)
        }
    }

    // MARK: - Exits

    /// The engine config for this device with its exits and choice. "Always
    /// disguise" only goes to the engine once an exit has a disguised address:
    /// without one it could never connect, and so never learn the addresses.
    func config(for key: DeviceKey) -> String {
        // "Always disguise" goes to the engine even before an address is
        // known: the engine then connects directly, and moves onto the
        // disguise by itself as soon as an exit tells it the address
        key.clientConfig(exits: exits, choice: exitChoice, link: link)
    }

    /// Whether the exits this device may use have a disguised address: the
    /// pinned exit's own, or any exit's in automatic mode.
    var disguiseUsable: Bool {
        if let choice = exitChoice, let pinned = exits.first(where: { $0.c == choice }) {
            return pinned.d != nil
        }
        return canDisguise
    }

    /// An exit told us the owner's exits (it came through the tunnel, so it is
    /// ours): keep the list. Saving a changed VPN configuration can drop a live
    /// connection, so the engine gets it once the tunnel is next off.
    private func learnExits(_ told: [KestrelExit]) async {
        guard !told.isEmpty, Set(told) != Set(exits), device != nil else { return }
        exits = told
        defaults.set(try? JSONEncoder().encode(told), forKey: "exits")
        if let choice = exitChoice, !told.contains(where: { $0.c == choice }) {
            exitChoice = nil
            defaults.removeObject(forKey: "exitChoice")
        }
        await applyConfigIfIdle()
    }

    /// Saves the engine config if it changed and the tunnel is off. A save
    /// makes the system announce a status change, which calls this again: the
    /// comparison must then find nothing to do, or the two feed each other.
    /// `userAsked`: Connect, which must start what the owner last chose: it
    /// waits for a save in flight and ignores the backoff after a failed one.
    private func applyConfigIfIdle(userAsked: Bool = false) async {
        if userAsked {
            guard await waitForInstall() else { return }
        } else {
            if let failed = lastFailedSave, Date().timeIntervalSince(failed) < 60 { return }
            guard !installing else { return }
        }
        guard !forgetting, !isOn, !isBusy, let key = device,
              let proto = manager?.protocolConfiguration as? NETunnelProviderProtocol,
              let raw = proto.providerConfiguration?["key"] as? String,
              !DeviceKey.sameConfig(proto.providerConfiguration?["config"] as? String, config(for: key))
        else { return }
        await install(key, raw: raw)
    }

    /// Stays on one exit (a city), or nil for automatic; reconnects to apply it.
    func setExitChoice(_ city: String?) async {
        guard city != exitChoice else { return }
        exitChoice = city
        defaults.set(city, forKey: "exitChoice")
        await reinstallAndReconnect()
    }

    /// Always disguised ("disguised") or automatic (nil); reconnects to apply it.
    func setLink(_ mode: String?) async {
        guard mode != link else { return }
        link = mode
        defaults.set(mode, forKey: "link")
        await reinstallAndReconnect()
    }

    /// Whether any exit has a disguised address (the setting means nothing otherwise).
    var canDisguise: Bool { exits.contains { $0.d != nil } }

    /// Whether to show "Always disguise": when it can be used, and whenever it
    /// is on, so it can always be turned off again.
    var showsDisguise: Bool { canDisguise || link != nil }

    /// What "Always disguise" does right now, in the settings' words.
    var disguiseDetail: String {
        if disguiseUsable {
            return "Kestrel switches to looking like ordinary web traffic by itself when a network blocks it. Turn this on to use it from the start."
        }
        if let choice = exitChoice, canDisguise {
            return "\(choice) has no disguised address on this device yet, so Kestrel connects to it directly and learns it from the exit."
        }
        return "Kestrel doesn't know the disguised addresses on this device yet, so it connects directly and learns them from the exit."
    }

    private func reinstallAndReconnect() async {
        guard let key = device,
              let proto = manager?.protocolConfiguration as? NETunnelProviderProtocol,
              let raw = proto.providerConfiguration?["key"] as? String
        else { return }
        // a setting that changes nothing the engine sees (Always disguise
        // while no disguised address is known): no save, no reconnect
        if DeviceKey.sameConfig(proto.providerConfiguration?["config"] as? String, config(for: key)) { return }
        let wasOn = isOn || isBusy
        // a failed save leaves the tunnel as it is (its error stays shown):
        // reconnecting would only restart the old settings
        guard await install(key, raw: raw) else { return }
        if wasOn, let m = manager {
            m.connection.stopVPNTunnel()
            for _ in 0..<40 where m.connection.status != .disconnected {
                try? await Task.sleep(nanoseconds: 100_000_000)
            }
            await toggle()
        }
    }

    /// The exit in use, as the exit says, or the only one there is.
    var exitName: String {
        if let city = report?.exitCity, !city.isEmpty { return city }
        if let choice = exitChoice { return choice }
        return exits.count > 1 ? "Automatic" : "Frankfurt"
    }

    private func message(_ text: String) async -> [String: Any]? {
        guard let session = manager?.connection as? NETunnelProviderSession, status == .connected else { return nil }
        return await withCheckedContinuation { cont in
            do {
                try session.sendProviderMessage(Data(text.utf8)) { data in
                    let obj = data.flatMap { try? JSONSerialization.jsonObject(with: $0) as? [String: Any] }
                    cont.resume(returning: obj)
                }
            } catch {
                cont.resume(returning: nil)
            }
        }
    }

    /// The engine's own view (state and recent log lines), from the running tunnel.
    func engineReport() async -> String {
        guard isOn else {
            return error ?? "Not connected. Last status: \(status.rawValue)."
        }
        guard let obj = await message("report") else { return "The tunnel didn't answer." }
        let logs = (obj["logs"] as? [String] ?? []).joined(separator: "\n")
        return "Engine: \(obj["state"] ?? "?")\n\n\(logs)"
    }

    // MARK: - Setup and switching

    /// A save is in flight. Background saves (from status changes) skip while
    /// it is; saves the owner asked for wait for it, then run.
    private var installing = false
    /// When a save last failed: background saves wait a minute before trying
    /// again, so a save that keeps failing doesn't repeat on every status change.
    private var lastFailedSave: Date?

    /// Sets this device up from a setup code: its exit list (with disguised
    /// addresses) replaces the one kept from before, keeping a disguised
    /// address learnt for an exit the code doesn't give one for.
    func setUp(_ key: DeviceKey, raw: String) async {
        if let x = key.x {
            exits = Self.exits(fromCode: x, keeping: exits)
            defaults.set(try? JSONEncoder().encode(exits), forKey: "exits")
        }
        await install(key, raw: raw)
    }

    /// A setup code's exit list, with a disguised address this device already
    /// learnt for an exit (same key) that the code gives none for.
    nonisolated static func exits(fromCode code: [KestrelExit], keeping known: [KestrelExit]) -> [KestrelExit] {
        code.map { e in
            var e = e
            if e.d == nil { e.d = known.first { $0.k == e.k }?.d }
            return e
        }
    }

    /// Counts removals: a save that waited while the device was removed must
    /// not bring it back.
    private var generation = 0

    /// Waits for a save in flight to finish. False if it is still going after
    /// 30 s (a system call that never answered) or the wait was cancelled.
    private func waitForInstall() async -> Bool {
        let deadline = Date().addingTimeInterval(30)
        while installing {
            if Task.isCancelled || Date() > deadline { return false }
            try? await Task.sleep(nanoseconds: 50_000_000)
        }
        return true
    }

    /// Saves this device's VPN configuration. True when it was saved.
    @discardableResult
    func install(_ key: DeviceKey, raw: String) async -> Bool {
        let started = generation
        guard await waitForInstall() else {
            error = "Kestrel is still saving its VPN settings. Try again in a moment."
            return false
        }
        // removed while this waited: don't bring it back
        guard started == generation else { return false }
        installing = true
        defer { installing = false }
        if exits.isEmpty, let x = key.x { exits = x }
        // The first try uses the configuration this app last read. macOS
        // refuses that copy if anything else saved since ("configuration is
        // stale"): read it again and try once more. A configuration that
        // can't be read is never replaced by a new one, which would leave
        // two Kestrel VPNs behind.
        for attempt in 0..<2 {
            let m: NETunnelProviderManager
            // whether m is a configuration the system has (not a new one)
            var saved = true
            if attempt == 0, let current = manager {
                m = current
            } else {
                switch await Self.savedManager() {
                case .manager(let found): m = found
                case .none:
                    m = NETunnelProviderManager()
                    saved = false
                case .unreadable(let why):
                    lastFailedSave = Date()
                    error = "The system did not save the VPN: its settings couldn't be read (\(why))."
                    return false
                }
            }
            let proto = NETunnelProviderProtocol()
            proto.providerBundleIdentifier = "dev.mandip.kestrel.tunnel"
            proto.serverAddress = key.endpoint
            proto.providerConfiguration = ["config": config(for: key), "key": raw]
            proto.disconnectOnSleep = false
            m.protocolConfiguration = proto
            m.localizedDescription = "Kestrel"
            m.isEnabled = true
            do {
                try await m.saveToPreferences()
                try await m.loadFromPreferences()
                // removed while this saved: the removal (waiting for this
                // save) takes the configuration away; don't show it as set up
                guard started == generation else { return false }
                manager = m
                device = key
                error = nil
                settingsUnreadable = false
                lastFailedSave = nil
                observe()
                refreshStatus()
                return true
            } catch let err as NSError where attempt == 0 && Self.isStale(err) {
                continue
            } catch {
                // the copy in memory now holds what wasn't saved: read back
                // what is, so the next comparison sees the truth
                if saved {
                    if (try? await m.loadFromPreferences()) != nil {
                        manager = m
                    } else if case .manager(let fresh) = await Self.savedManager() {
                        manager = fresh
                    } else {
                        manager = nil
                    }
                }
                lastFailedSave = Date()
                self.error = "The system did not save the VPN: \(error.localizedDescription)"
                return false
            }
        }
        return false
    }

    /// NEVPNError.configurationStale, from either of the two domains the system uses.
    private static func isStale(_ err: NSError) -> Bool {
        (err.domain == NEVPNErrorDomain && err.code == NEVPNError.configurationStale.rawValue)
            || (err.domain == "NEConfigurationErrorDomain" && err.code == 5)
    }

    func toggle() async {
        guard let current = manager else { return }
        error = nil
        if isOn || isBusy {
            if current.isOnDemandEnabled { await setOnDemand(false) }
            current.connection.stopVPNTunnel()
            return
        }
        // a new exit list or choice waiting for the tunnel to be off; the
        // save may replace the manager (a stale copy is read again). If it
        // fails, the tunnel still starts, on the saved settings, and the
        // error says the change didn't take.
        await applyConfigIfIdle(userAsked: true)
        guard let m = manager else { return }
        do {
            if !m.isEnabled {
                m.isEnabled = true
                try await m.saveToPreferences()
                try await m.loadFromPreferences()
            }
            attempting = true
            try m.connection.startVPNTunnel()
        } catch {
            attempting = false
            self.error = "Could not connect: \(error.localizedDescription)"
        }
    }

    /// Turns the error the system kept from the last attempt into something
    /// readable, keeping the code so a report can say exactly what happened.
    static func explain(_ err: NSError) -> String {
        var text = "Couldn't connect: \(err.localizedDescription)"
        if err.domain != "dev.mandip.kestrel" {
            text += " [\(err.domain) \(err.code)]"
        }
        if let under = err.userInfo[NSUnderlyingErrorKey] as? NSError {
            text += " — \(under.localizedDescription) [\(under.domain) \(under.code)]"
        }
        return text
    }

    // MARK: - Connect automatically, except on trusted Wi-Fi

    /// The rules the system follows when "Connect automatically" is on: stay
    /// off on trusted Wi-Fi, connect everywhere else.
    static func onDemandRules(trusted: [String]) -> [NEOnDemandRule] {
        var rules: [NEOnDemandRule] = []
        if !trusted.isEmpty {
            let home = NEOnDemandRuleDisconnect()
            home.interfaceTypeMatch = .wiFi
            home.ssidMatch = trusted
            rules.append(home)
        }
        rules.append(NEOnDemandRuleConnect())
        return rules
    }

    func setOnDemand(_ on: Bool) async {
        guard let m = manager else { return }
        m.onDemandRules = on ? Self.onDemandRules(trusted: trustedNetworks) : []
        m.isOnDemandEnabled = on
        do {
            try await m.saveToPreferences()
            onDemand = on
        } catch {
            self.error = "Could not change that setting: \(error.localizedDescription)"
        }
    }

    func setTrusted(_ networks: [String]) async {
        var seen = Set<String>()
        trustedNetworks = networks
            .map { $0.trimmingCharacters(in: .whitespaces) }
            .filter { !$0.isEmpty && seen.insert($0).inserted }
        defaults.set(trustedNetworks, forKey: "trustedNetworks")
        if onDemand { await setOnDemand(true) }
    }

    /// The Wi-Fi network this device is on, when the system will say.
    func currentNetwork() async -> String? {
        #if os(iOS)
        return await withCheckedContinuation { cont in
            NEHotspotNetwork.fetchCurrent { cont.resume(returning: $0?.ssid) }
        }
        #elseif os(macOS)
        return CWWiFiClient.shared().interface()?.ssid()
        #endif
    }

    enum SampleState: String { case welcome, off, connected }

    /// Fills the model with labelled sample data instead of the real VPN
    /// (screenshots and previews only; the app does this when launched with
    /// -KestrelSample <state>).
    func applySample(_ state: SampleState) {
        loaded = true
        device = state == .welcome ? nil : Sample.device
        trustedNetworks = ["Home 5G", "Studio"]
        onDemand = true
        if state == .connected {
            status = .connected
            connectedSince = Calendar.current.date(bySettingHour: 9, minute: 41, second: 0, of: Date())
            publicIP = "203.0.113.7"
            report = Sample.report
            exits = Sample.exits
        } else {
            status = .disconnected
        }
    }

    static var launchSample: SampleState? {
        let args = ProcessInfo.processInfo.arguments
        guard let i = args.firstIndex(of: "-KestrelSample"), i + 1 < args.count else { return nil }
        return SampleState(rawValue: args[i + 1])
    }

    /// Removing this device: nothing may save its configuration back meanwhile.
    private var forgetting = false

    func forget() async {
        guard manager != nil else { return }
        forgetting = true
        defer { forgetting = false }
        // a save that started before or waits behind this one must not
        // bring the device back
        generation += 1
        // before the first await: a status change during the removal must
        // find no device to save
        device = nil
        // a save in flight finishes first, so the removal comes after it
        _ = await waitForInstall()
        guard let m = manager else { return }
        m.connection.stopVPNTunnel()
        try? await m.removeFromPreferences()
        manager = nil
        report = nil
        onDemand = false
        exits = []
        exitChoice = nil
        link = nil
        defaults.removeObject(forKey: "exits")
        defaults.removeObject(forKey: "exitChoice")
        defaults.removeObject(forKey: "link")
        refreshStatus()
    }
}
