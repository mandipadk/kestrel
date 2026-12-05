import Foundation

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
        // Look the disguised addresses up now, while the system's resolver
        // still answers: once the tunnel's settings apply, every lookup goes
        // into the tunnel, which can't answer until the link they are for is up.
        if var device = cfg["kestrel_device"] as? [String: Any], let exits = device["exits"] as? [[String: Any]] {
            let targets = exits.map { ($0["disguise"] as? String).flatMap(hostAndPort) }
            let found = lookupAll(targets.compactMap { $0 })
            var next = found.makeIterator()
            device["exits"] = zip(exits, targets).map { exit, target -> [String: Any] in
                guard target != nil, let addrs = next.next(), !addrs.isEmpty else { return exit }
                var exit = exit
                exit["disguise_addrs"] = addrs
                return exit
            }
            cfg["kestrel_device"] = device
        }
        let data = try JSONSerialization.data(withJSONObject: cfg, options: [.sortedKeys])
        return String(decoding: data, as: UTF8.self)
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
    static func rpc(_ method: String, _ params: [Any] = []) -> Any? {
        guard let paramData = try? JSONSerialization.data(withJSONObject: params) else { return nil }
        let req = #"{"jsonrpc":"2.0","method":"\#(method)","params":\#(String(decoding: paramData, as: UTF8.self)),"id":1}"#
        var buffer = [CChar](repeating: 0, count: 1 << 20)
        let n = req.withCString { reqPtr in
            buffer.withUnsafeMutableBufferPointer { daemon_rpc(reqPtr, $0.baseAddress, Int32($0.count)) }
        }
        guard n > 0 else { return nil }
        // The reply is a C string: drop the trailing NUL before parsing.
        let data = buffer.withUnsafeBytes { Data($0.prefix(Int(n))) }.filter { $0 != 0 }
        guard let reply = try? JSONSerialization.jsonObject(with: data) as? [String: Any] else { return nil }
        // A method that fails answers a JSON-RPC error instead of a result.
        if let error = reply["error"] as? [String: Any] {
            return EngineError(error["message"] as? String ?? "The engine reported an error.")
        }
        return reply["result"]
    }

    /// "Connected", "Connecting" or "Disconnected", as the engine sees it
    /// (conn_info answers {"state": ...}).
    static func connectionState() -> String {
        (rpc("conn_info") as? [String: Any])?["state"] as? String ?? "unknown"
    }

    static func recentLogs(_ count: Int) -> [String] {
        ((rpc("recent_logs") as? [String]) ?? []).suffix(count).map { $0 }
    }

    /// Asks the exit about this device, through the tunnel: "status",
    /// "shield-pause" or "shield-resume". Answers the exit's JSON report.
    static func exitReport(_ request: String) -> Result<[String: Any], EngineError> {
        switch rpc("kestrel_exit", [request]) {
        case let report as [String: Any]: return .success(report)
        case let err as EngineError: return .failure(err)
        default: return .failure(EngineError("The engine gave no answer."))
        }
    }
}

struct EngineError: LocalizedError {
    let message: String
    init(_ message: String) { self.message = message }
    var errorDescription: String? { message }
}
