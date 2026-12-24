import Foundation
import dnssd

/// Thin Swift wrapper over the geph5-client C interface (Geph.h).
enum Engine {

    /// Adds what the engine needs to run inside an Apple sandbox: a writable
    /// place for its database. Without one it falls back to a directory the
    /// extension may not be able to create.
    static func prepare(configJSON: String, cacheDirectory: URL) throws -> String {
        guard var cfg = try JSONSerialization.jsonObject(with: Data(configJSON.utf8)) as? [String: Any] else {
            throw EngineError("The saved Kestrel settings are unreadable.")
        }
        try FileManager.default.createDirectory(at: cacheDirectory, withIntermediateDirectories: true)
        cfg["cache"] = cacheDirectory.appendingPathComponent("engine.db").path
        // No task_limit: the engine's pool closes the oldest flow first, and
        // every DNS lookup is a flow of its own, so ordinary browsing would
        // close long-lived connections (push, calls, SSH, downloads). The
        // iPhone's memory cap belongs in the engine.
        // Look the disguised addresses up now, while the system's resolver
        // still answers: once the tunnel's settings apply, every lookup goes
        // into the tunnel, which can't answer until the link they are for is up.
        if var device = cfg["kestrel_device"] as? [String: Any], let exits = device["exits"] as? [[String: Any]] {
            let found = disguiseAddresses(exits: exits) { lookupAll($0) }
            device["exits"] = exits.map { exit -> [String: Any] in
                guard let city = exit["city"] as? String, let addrs = found[city], !addrs.isEmpty else { return exit }
                var exit = exit
                exit["disguise_addrs"] = addrs
                return exit
            }
            cfg["kestrel_device"] = device
        }
        let data = try JSONSerialization.data(withJSONObject: cfg, options: [.sortedKeys])
        return String(decoding: data, as: UTF8.self)
    }

    /// Each exit's disguised address looked up with `lookup` (several hosts
    /// at once), by city. Exits without one, or whose lookup found nothing,
    /// are left out.
    static func disguiseAddresses(exits: [[String: Any]], lookup: ([(String, Int)]) -> [[String]]) -> [String: [String]] {
        var cities: [String] = []
        var targets: [(String, Int)] = []
        for exit in exits {
            guard let city = exit["city"] as? String,
                  let target = (exit["disguise"] as? String).flatMap(hostAndPort) else { continue }
            cities.append(city)
            targets.append(target)
        }
        guard !targets.isEmpty else { return [:] }
        var found: [String: [String]] = [:]
        for (city, addrs) in zip(cities, lookup(targets)) where !addrs.isEmpty { found[city] = addrs }
        return found
    }

    /// The host and port of a `wss://` address.
    static func hostAndPort(_ url: String) -> (String, Int)? {
        guard let u = URLComponents(string: url), u.scheme == "wss", var host = u.host, !host.isEmpty else { return nil }
        // an IPv6 literal comes back in brackets, which the resolver refuses
        if host.hasPrefix("["), host.hasSuffix("]") { host = String(host.dropFirst().dropLast()) }
        return (host, u.port ?? 443)
    }

    /// One host's addresses as "ip:port" ("[ip]:port" for IPv6, IPv4 first)
    /// from the system resolver, or none if it doesn't answer within `timeout`.
    static func lookup(_ host: String, port: Int, timeout: TimeInterval = 3) -> [String] {
        lookupAll([(host, port)], timeout: timeout)[0]
    }

    /// Several hosts looked up at once, under one deadline: a host that
    /// hasn't answered by then gets no addresses (the engine then looks it up
    /// itself, as before).
    static func lookupAll(_ targets: [(String, Int)], timeout: TimeInterval = 3) -> [[String]] {
        let lock = NSLock()
        var results = [[String]](repeating: [], count: targets.count)
        let group = DispatchGroup()
        for (i, (host, port)) in targets.enumerated() {
            group.enter()
            DispatchQueue.global(qos: .userInitiated).async {
                let found = resolve(host, port: port)
                lock.lock()
                results[i] = found
                lock.unlock()
                group.leave()
            }
        }
        _ = group.wait(timeout: .now() + timeout)
        lock.lock()
        defer { lock.unlock() }
        return results
    }

    private static func resolve(_ host: String, port: Int) -> [String] {
        var hints = addrinfo()
        hints.ai_family = AF_UNSPEC
        hints.ai_socktype = SOCK_STREAM
        var list: UnsafeMutablePointer<addrinfo>?
        guard getaddrinfo(host, String(port), &hints, &list) == 0 else { return [] }
        defer { freeaddrinfo(list) }
        var v4: [String] = []
        var v6: [String] = []
        var next = list
        while let ai = next {
            var name = [CChar](repeating: 0, count: Int(NI_MAXHOST))
            if getnameinfo(ai.pointee.ai_addr, ai.pointee.ai_addrlen, &name, socklen_t(name.count), nil, 0, NI_NUMERICHOST) == 0 {
                let ip = String(decoding: name.prefix { $0 != 0 }.map { UInt8(bitPattern: $0) }, as: UTF8.self)
                if ai.pointee.ai_family == AF_INET6 {
                    let entry = "[\(ip)]:\(port)"
                    if !ip.contains("%"), !v6.contains(entry) { v6.append(entry) }
                } else {
                    let entry = "\(ip):\(port)"
                    if !v4.contains(entry) { v4.append(entry) }
                }
            }
            next = ai.pointee.ai_next
        }
        return v4 + v6
    }

    static func defaultCacheDirectory() -> URL {
        let base = FileManager.default.urls(for: .cachesDirectory, in: .userDomainMask).first
            ?? FileManager.default.temporaryDirectory
        return base.appendingPathComponent("Kestrel", isDirectory: true)
    }

    static func start(configJSON: String) throws {
        let rc = configJSON.withCString { start_client($0, -1) }
        guard rc == 0 else { throw EngineError("The Kestrel engine would not start (code \(rc)).") }
    }

    /// Calls one of the engine's control methods (conn_info, recent_logs, ...).
    /// Blocks until the engine answers.
    /// `readOnly`: the call changes nothing, so it may run again with a
    /// bigger buffer when the answer doesn't fit. Others get one larger
    /// buffer and run once.
    static func rpc(_ method: String, _ params: [Any] = [], readOnly: Bool = true) -> Any? {
        guard let paramData = try? JSONSerialization.data(withJSONObject: params) else { return nil }
        let req = #"{"jsonrpc":"2.0","method":"\#(method)","params":\#(String(decoding: paramData, as: UTF8.self)),"id":1}"#
        // Most answers are a few kB: start small (the iPhone's tunnel has
        // little memory to spare) and only grow for one that doesn't fit
        // (the engine answers -3 then).
        var size = readOnly ? rpcBufferStart : rpcBufferOnce
        var data = Data()
        while true {
            var buffer = [CChar](repeating: 0, count: size)
            let n = req.withCString { reqPtr in
                buffer.withUnsafeMutableBufferPointer { daemon_rpc(reqPtr, $0.baseAddress, Int32($0.count)) }
            }
            if n == -3, readOnly, size < rpcBufferMax {
                size *= 4
                continue
            }
            guard n > 0 else { return nil }
            // The reply is a C string: drop the trailing NUL before parsing.
            data = buffer.withUnsafeBytes { Data($0.prefix(Int(n))) }.filter { $0 != 0 }
            break
        }
        guard let reply = try? JSONSerialization.jsonObject(with: data) as? [String: Any] else { return nil }
        // A method that fails answers a JSON-RPC error instead of a result.
        if let error = reply["error"] as? [String: Any] {
            return EngineError(error["message"] as? String ?? "The engine reported an error.")
        }
        return reply["result"]
    }

    static let rpcBufferStart = 16 << 10
    static let rpcBufferOnce = 256 << 10
    static let rpcBufferMax = 4 << 20

    /// "Connected", "Connecting" or "Disconnected", as the engine sees it
    /// (conn_info answers {"state": ...}).
    static func connectionState() -> String {
        health().state
    }

    /// Whether the engine has a session with an exit, and why not if it
    /// says (conn_info).
    static func health() -> EngineHealth {
        EngineHealth(connInfo: rpc("conn_info"))
    }

    /// The engine's method for "the network changed (or the device woke):
    /// drop sessions that may be dead and dial again now", given the
    /// disguised addresses looked up afresh on the new network. Params:
    /// `[{"reason", "disguise_addrs": {"<city>": ["ip:port"]},
    /// "disguise_urls": {"<city>": "wss://..."}}]`; the engine answers
    /// `{closed_sessions, disguise_addrs_set, errors, disguises}`. An engine
    /// without it answers "method not found" and `networkChanged` returns nil.
    static let networkChangedMethod = "kestrel_network_changed"

    /// Tells the engine the network changed (see `networkChangedMethod`).
    /// `disguiseAddrs`: each exit's disguised-address IPs by city;
    /// `disguiseURLs`: the disguised address each was looked up for, so the
    /// engine can refuse a lookup for an address it has since replaced. The
    /// engine's answer, or nil when it doesn't know the method (or isn't
    /// running).
    @discardableResult
    static func networkChanged(reason: String, disguiseAddrs: [String: [String]],
                               disguiseURLs: [String: String] = [:]) -> [String: Any]? {
        var change: [String: Any] = ["reason": reason, "disguise_addrs": disguiseAddrs]
        if !disguiseURLs.isEmpty { change["disguise_urls"] = disguiseURLs }
        switch rpc(networkChangedMethod, [change], readOnly: false) {
        case nil, is EngineError: return nil
        case let reply as [String: Any]: return reply
        default: return [:]
        }
    }

    /// Each exit's disguised address by city (exits without one left out).
    static func disguiseURLs(exits: [[String: Any]]) -> [String: String] {
        var urls: [String: String] = [:]
        for exit in exits {
            if let city = exit["city"] as? String, let url = exit["disguise"] as? String { urls[city] = url }
        }
        return urls
    }

    /// The reason for the one extra network-change call that only hands the
    /// engine disguised addresses just looked up: it closes no sessions.
    static let addressesReason = "addresses"

    /// The cities whose disguised address to look up again at once, from the
    /// engine's network-change answer: those whose address as the engine
    /// knows it now (`disguises`) is on another host than the one the
    /// tunnel looked up (`lookedUp`, by city; a city it didn't look up
    /// counts), and those whose lookup it refused as stale.
    static func citiesToLookUpAgain(reply: [String: Any], lookedUp: [String: String]) -> [String] {
        func lookedUpURL(_ city: String) -> String? {
            lookedUp.first { $0.key.caseInsensitiveCompare(city) == .orderedSame }?.value
        }
        var cities = Set<String>()
        for (city, url) in reply["disguises"] as? [String: String] ?? [:] {
            guard let now = hostAndPort(url) else { continue }
            if let before = lookedUpURL(city).flatMap(hostAndPort), before == now { continue }
            cities.insert(city)
        }
        let stale = ": looked up for another disguised address"
        for error in reply["errors"] as? [String] ?? [] where error.hasSuffix(stale) {
            let city = String(error.dropLast(stale.count))
            if !city.isEmpty { cities.insert(city) }
        }
        // one entry per city, whatever the case
        var seen = Set<String>()
        return cities.sorted().filter { seen.insert($0.lowercased()).inserted }
    }

    /// `exits` brought up to date with the disguised addresses the engine
    /// knows now (`disguises`, by city, from its network-change answer):
    /// a known city's address replaced, a new city added.
    static func exits(_ exits: [[String: Any]], withDisguises disguises: [String: String]) -> [[String: Any]] {
        var next = exits
        for (city, url) in disguises.sorted(by: { $0.key < $1.key }) {
            if let i = next.firstIndex(where: { ($0["city"] as? String)?.caseInsensitiveCompare(city) == .orderedSame }) {
                next[i]["disguise"] = url
            } else {
                next.append(["city": city, "disguise": url])
            }
        }
        return next
    }

    static func recentLogs(_ count: Int) -> [String] {
        ((rpc("recent_logs") as? [String]) ?? []).suffix(count).map { $0 }
    }

    /// Asks the exit about this device, through the tunnel: "status",
    /// "shield-pause" or "shield-resume". Answers the exit's JSON report.
    static func exitReport(_ request: String) -> Result<[String: Any], EngineError> {
        switch rpc("kestrel_exit", [request], readOnly: request == "status") {
        case let report as [String: Any]: return .success(report)
        case let err as EngineError: return .failure(err)
        default: return .failure(EngineError("The engine gave no answer."))
        }
    }
}

/// The engine's answer to conn_info: {"state": "Connected", "sessions": [...]}
/// or {"state": "Connecting"}. An engine that knows why no exit lets it in
/// adds a reason; older engines don't, so every field is optional.
struct EngineHealth: Equatable {
    var state: String
    var reason: String?

    var connected: Bool { state == "Connected" }

    init(state: String, reason: String? = nil) {
        self.state = state
        self.reason = reason
    }

    init(connInfo: Any?) {
        guard let info = connInfo as? [String: Any] else {
            self.init(state: "unknown")
            return
        }
        let state = info["state"] as? String ?? "unknown"
        var reason: String?
        for key in ["reason", "refusal", "last_error", "error"] {
            if let text = Self.text(info[key]) {
                reason = text
                break
            }
        }
        self.init(state: state, reason: reason)
    }

    /// A reason as the engine may give it: plain text, or an object with a
    /// message (and perhaps a code).
    private static func text(_ value: Any?) -> String? {
        if let s = value as? String {
            let t = s.trimmingCharacters(in: .whitespacesAndNewlines)
            return t.isEmpty ? nil : t
        }
        if let obj = value as? [String: Any] {
            for key in ["message", "detail", "reason", "code"] {
                if let t = text(obj[key]) { return t }
            }
        }
        return nil
    }
}

/// Name lookups that go out over one network interface (the Wi-Fi or
/// cellular one), not the tunnel's own resolver. Inside a running tunnel an
/// ordinary lookup goes into the tunnel, and waits on the very link it is for.
enum ScopedLookup {
    private final class Found {
        var v4: [String] = []
        var v6: [String] = []
        var last = Date.distantPast
        var more = false
    }

    /// `host`'s addresses as "ip:port" ("[ip]:port" for IPv6, IPv4 first),
    /// asked on interface `index` (0: the system's default), within `timeout`.
    static func resolve(_ host: String, port: Int, interface index: UInt32, timeout: TimeInterval = 3) -> [String] {
        let found = Found()
        var ref: DNSServiceRef?
        let context = Unmanaged.passUnretained(found).toOpaque()
        let started = DNSServiceGetAddrInfo(
            &ref, DNSServiceFlags(kDNSServiceFlagsTimeout), index,
            DNSServiceProtocol(kDNSServiceProtocol_IPv4 | kDNSServiceProtocol_IPv6), host,
            { _, flags, _, code, _, addr, _, context in
                guard let context else { return }
                let found = Unmanaged<Found>.fromOpaque(context).takeUnretainedValue()
                found.more = flags & DNSServiceFlags(kDNSServiceFlagsMoreComing) != 0
                guard code == kDNSServiceErr_NoError, let addr,
                      flags & DNSServiceFlags(kDNSServiceFlagsAdd) != 0 else { return }
                let v6 = addr.pointee.sa_family == sa_family_t(AF_INET6)
                let length = socklen_t(v6 ? MemoryLayout<sockaddr_in6>.size : MemoryLayout<sockaddr_in>.size)
                var name = [CChar](repeating: 0, count: Int(NI_MAXHOST))
                guard getnameinfo(addr, length, &name, socklen_t(name.count), nil, 0, NI_NUMERICHOST) == 0 else { return }
                let ip = String(cString: name)
                if v6 {
                    if !ip.contains("%"), !found.v6.contains(ip) { found.v6.append(ip) }
                } else if !found.v4.contains(ip) {
                    found.v4.append(ip)
                }
                found.last = Date()
            }, context)
        guard started == kDNSServiceErr_NoError, let ref else { return [] }
        defer { DNSServiceRefDeallocate(ref) }
        var poller = pollfd(fd: DNSServiceRefSockFD(ref), events: Int16(POLLIN), revents: 0)
        let deadline = Date().addingTimeInterval(timeout)
        while Date() < deadline {
            let ready = poll(&poller, 1, 100)
            if ready < 0 && errno != EINTR { break }
            if ready > 0, poller.revents & Int16(POLLIN) != 0 {
                guard DNSServiceProcessResult(ref) == kDNSServiceErr_NoError else { break }
            }
            // both families had a moment to answer once the first did
            if !found.more, !(found.v4.isEmpty && found.v6.isEmpty), Date().timeIntervalSince(found.last) > 0.3 { break }
        }
        return found.v4.map { "\($0):\(port)" } + found.v6.map { "[\($0)]:\(port)" }
    }

    /// Several hosts at once, under one deadline, in order.
    static func resolveAll(_ targets: [(String, Int)], interface index: UInt32, timeout: TimeInterval = 3) -> [[String]] {
        var results = [[String]](repeating: [], count: targets.count)
        let lock = NSLock()
        DispatchQueue.concurrentPerform(iterations: targets.count) { i in
            let found = resolve(targets[i].0, port: targets[i].1, interface: index, timeout: timeout)
            lock.lock()
            results[i] = found
            lock.unlock()
        }
        return results
    }
}

/// What happens when the network under the tunnel changes: the engine is told
/// at once, so it dials again with the disguised addresses it has, and those
/// addresses are looked up alongside and handed over when they come. A lookup
/// can take seconds (just after joining a network it often gets no answer),
/// and nothing waits for it.
///
/// Everything here runs on `queue`, except the lookups.
final class NetworkChange {
    /// Tells the engine (`Engine.networkChanged`); nil when it can't take it.
    typealias Tell = (_ reason: String, _ addrs: [String: [String]], _ urls: [String: String]) -> [String: Any]?
    /// Each exit's disguised addresses by city, asked on an interface.
    typealias LookUp = (_ exits: [[String: Any]], _ interface: UInt32) -> [String: [String]]

    /// The exits as the engine knows them.
    private(set) var exits: [[String: Any]]
    private let queue: DispatchQueue
    private let lookups = DispatchQueue(label: "dev.mandip.kestrel.tunnel.lookups", attributes: .concurrent)
    private let tell: Tell
    private let lookUp: LookUp
    private let note: (String) -> Void
    private let retryAfter: TimeInterval
    /// Counts the changes: what was looked up on an earlier network is dropped.
    private var change = 0

    init(exits: [[String: Any]], queue: DispatchQueue, retryAfter: TimeInterval = 2,
         tell: @escaping Tell, lookUp: @escaping LookUp, note: @escaping (String) -> Void = { _ in }) {
        self.exits = exits
        self.queue = queue
        self.retryAfter = retryAfter
        self.tell = tell
        self.lookUp = lookUp
        self.note = note
    }

    /// The network changed, or the device woke. Whether the engine took it.
    @discardableResult
    func happened(_ reason: String, interface: UInt32) -> Bool {
        change += 1
        guard let reply = tell(reason, [:], [:]) else { return false }
        follow(reply)
        findAddresses(of: exits, interface: interface, change: change, retry: true, again: true)
        return true
    }

    /// Looks `asked` up and hands the engine what was found, in a call that
    /// closes no sessions. `retry`: once more if nothing answers. `again`:
    /// the engine's answer may name a disguised address on another host than
    /// the one looked up (or refuse a lookup as stale); those are looked up
    /// in turn, once, so this can't loop.
    private func findAddresses(of asked: [[String: Any]], interface: UInt32, change: Int, retry: Bool, again: Bool) {
        let lookedUp = Engine.disguiseURLs(exits: asked)
        guard !lookedUp.isEmpty else { return }
        lookups.async { [weak self] in
            guard let self else { return }
            let addrs = self.lookUp(asked, interface)
            self.queue.async {
                guard change == self.change else { return }
                guard !addrs.isEmpty else {
                    self.note("no disguised address resolved\(retry ? "; trying once more" : "")")
                    guard retry else { return }
                    self.queue.asyncAfter(deadline: .now() + self.retryAfter) {
                        guard change == self.change else { return }
                        self.findAddresses(of: self.exits, interface: interface, change: change, retry: false, again: again)
                    }
                    return
                }
                let reply = self.tell(Engine.addressesReason, addrs, lookedUp.filter { addrs[$0.key] != nil })
                self.note("disguised addresses for \(addrs.count) exits; engine \(reply != nil ? "took them" : "did not answer")")
                guard let reply else { return }
                self.follow(reply)
                guard again else { return }
                let cities = Set(Engine.citiesToLookUpAgain(reply: reply, lookedUp: lookedUp).map { $0.lowercased() })
                let moved = self.exits.filter { ($0["city"] as? String).map { cities.contains($0.lowercased()) } ?? false }
                self.findAddresses(of: moved, interface: interface, change: change, retry: false, again: false)
            }
        }
    }

    /// The engine learns exits and new disguised addresses from the exits'
    /// reports: keep its list.
    private func follow(_ reply: [String: Any]) {
        if let disguises = reply["disguises"] as? [String: String] {
            exits = Engine.exits(exits, withDisguises: disguises)
        }
    }
}

struct EngineError: LocalizedError {
    let message: String
    init(_ message: String) { self.message = message }
    var errorDescription: String? { message }
}
