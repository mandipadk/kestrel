import XCTest

/// The app's own bookkeeping, no exit needed: the saved VPN configuration must
/// not be rewritten when nothing changed (a rewrite loop failed saves and
/// dropped connections), and "Always disguise" must never stop a device that
/// doesn't know a disguised address from connecting.
final class SettingsTests: XCTestCase {
    private let secret = String(repeating: "a", count: 64)
    private let key1 = String(repeating: "b", count: 64)
    private let key2 = String(repeating: "c", count: 64)

    private func device(exits: [KestrelExit]? = nil) -> DeviceKey {
        DeviceKey(n: "mac", s: secret, e: "192.0.2.1:443", k: key1, x: exits)
    }

    private var twoExits: [KestrelExit] {
        [KestrelExit(c: "Chicago", e: "192.0.2.1:443", k: key1, d: "wss://edge.example.dev/a"),
         KestrelExit(c: "Frankfurt", e: "192.0.2.2:443", k: key2, d: "wss://edge-fra.example.dev/b")]
    }

    func testTheSameSettingsAlwaysGiveTheSameText() {
        let key = device(exits: twoExits)
        let first = key.clientConfig(exits: twoExits, choice: "Chicago", link: "disguised")
        for _ in 0..<50 {
            XCTAssertEqual(key.clientConfig(exits: twoExits, choice: "Chicago", link: "disguised"), first)
        }
    }

    func testConfigsCompareByMeaningNotKeyOrder() {
        XCTAssertTrue(DeviceKey.sameConfig(#"{"a":1,"b":{"c":[1,2],"d":"x"}}"#, #"{"b":{"d":"x","c":[1,2]},"a":1}"#))
        XCTAssertFalse(DeviceKey.sameConfig(#"{"a":1}"#, #"{"a":2}"#))
        XCTAssertFalse(DeviceKey.sameConfig(nil, #"{"a":1}"#))
        XCTAssertTrue(DeviceKey.sameConfig(nil, nil))
        XCTAssertFalse(DeviceKey.sameConfig("not json", #"{"a":1}"#))
    }

    func testASetupCodeCarriesTheDisguisedAddresses() throws {
        let payload: [String: Any] = [
            "n": "mac", "s": secret, "e": "192.0.2.1:443", "k": key1,
            "x": [["c": "Chicago", "e": "192.0.2.1:443", "k": key1, "d": "wss://edge.example.dev/a"],
                  ["c": "Frankfurt", "e": "192.0.2.2:443", "k": key2, "d": "https://not-a-websocket.example"],
                  ["c": "Paris", "e": "192.0.2.3:443", "k": key2]],
        ]
        let json = try JSONSerialization.data(withJSONObject: payload)
        let code = "kestrel1:" + json.base64EncodedString()
            .replacingOccurrences(of: "+", with: "-").replacingOccurrences(of: "/", with: "_")
            .trimmingCharacters(in: CharacterSet(charactersIn: "="))
        guard case .success(let key) = DeviceKey.decode(code) else { return XCTFail("the code did not decode") }
        XCTAssertEqual(key.x?.map(\.d), ["wss://edge.example.dev/a", nil, nil])
    }

    @MainActor
    func testAlwaysDisguiseStaysVisibleAndReachesTheEngine() throws {
        let model = TunnelModel()
        model.link = "disguised"
        // a device set up from an old code: no exit has a disguised address
        model.exits = twoExits.map { KestrelExit(c: $0.c, e: $0.e, k: $0.k) }
        let key = device(exits: model.exits)
        XCTAssertFalse(model.canDisguise)
        XCTAssertFalse(model.disguiseUsable)
        XCTAssertTrue(model.showsDisguise, "a setting that is on must stay visible so it can be turned off")
        // the engine is told even now: it connects directly until an exit
        // tells it an address, then moves onto it by itself
        XCTAssertTrue(model.config(for: key).contains(#""link":"disguised""#))
        model.exits = twoExits
        XCTAssertTrue(model.disguiseUsable)
        // pinned to an exit with no disguised address while the other has one
        model.exits = [twoExits[0], KestrelExit(c: "Frankfurt", e: "192.0.2.2:443", k: key2)]
        model.exitChoice = "Frankfurt"
        XCTAssertFalse(model.disguiseUsable)
        XCTAssertTrue(model.disguiseDetail.hasPrefix("Frankfurt has no disguised address"))
        model.exitChoice = "Chicago"
        XCTAssertTrue(model.disguiseUsable)
        model.exitChoice = nil
        model.link = nil
        model.exits = twoExits.map { KestrelExit(c: $0.c, e: $0.e, k: $0.k) }
        XCTAssertFalse(model.showsDisguise)
    }

    func testANewSetupCodeReplacesTheExitListButKeepsLearntDisguises() {
        // learnt before: Chicago's disguised address, and an exit since retired
        let known = [twoExits[0], KestrelExit(c: "Paris", e: "192.0.2.3:443", k: String(repeating: "d", count: 64))]
        // the new code lists both current exits, Frankfurt with its address, Chicago without
        let code = [KestrelExit(c: "Chicago", e: "192.0.2.1:443", k: key1), twoExits[1]]
        let next = TunnelModel.exits(fromCode: code, keeping: known)
        XCTAssertEqual(next.map(\.c), ["Chicago", "Frankfurt"], "the code's list replaces the old one")
        XCTAssertEqual(next.map(\.d), ["wss://edge.example.dev/a", "wss://edge-fra.example.dev/b"])
    }

    func testTheTunnelLooksDisguisedAddressesUpBeforeItStarts() throws {
        XCTAssertEqual(Engine.hostAndPort("wss://edge.example.dev/a")?.0, "edge.example.dev")
        XCTAssertEqual(Engine.hostAndPort("wss://edge.example.dev:8443/a")?.1, 8443)
        XCTAssertNil(Engine.hostAndPort("https://edge.example.dev/a"))
        XCTAssertEqual(Engine.hostAndPort("wss://[::1]:8443/a")?.0, "::1")
        XCTAssertEqual(Engine.lookup("localhost", port: 443).first, "127.0.0.1:443")
        XCTAssertEqual(Engine.lookup("::1", port: 443), ["[::1]:443"])
        // several at once, each with its own answer, in order
        let both = Engine.lookupAll([("localhost", 443), ("kestrel-test.invalid", 443)])
        XCTAssertEqual(both.count, 2)
        XCTAssertEqual(both[0].first, "127.0.0.1:443")
        XCTAssertEqual(both[1], [])

        let exits = [KestrelExit(c: "Chicago", e: "192.0.2.1:443", k: key1, d: "wss://localhost/a"),
                     KestrelExit(c: "Frankfurt", e: "192.0.2.2:443", k: key2)]
        let key = device(exits: exits)
        let cache = FileManager.default.temporaryDirectory.appendingPathComponent("kestrel-settings-\(UUID())")
        defer { try? FileManager.default.removeItem(at: cache) }
        let prepared = try Engine.prepare(configJSON: key.clientConfig(exits: exits, choice: nil), cacheDirectory: cache)
        let cfg = try XCTUnwrap(JSONSerialization.jsonObject(with: Data(prepared.utf8)) as? [String: Any])
        let list = try XCTUnwrap((cfg["kestrel_device"] as? [String: Any])?["exits"] as? [[String: Any]])
        XCTAssertEqual((list[0]["disguise_addrs"] as? [String])?.first, "127.0.0.1:443")
        XCTAssertNil(list[1]["disguise_addrs"], "an exit without a disguise gets nothing")
    }

    func testTunnelFollowsTheEnginesDisguisedAddresses() {
        let exits: [[String: Any]] = [["city": "Chicago", "endpoint": "192.0.2.1:443", "disguise": "wss://old.example.dev/a"],
                                      ["city": "Frankfurt", "endpoint": "192.0.2.2:443"]]
        XCTAssertEqual(Engine.disguiseURLs(exits: exits), ["Chicago": "wss://old.example.dev/a"])
        let next = Engine.exits(exits, withDisguises: ["chicago": "wss://new.example.dev/a",
                                                      "Frankfurt": "wss://fra.example.dev/b",
                                                      "Paris": "wss://par.example.dev/c"])
        XCTAssertEqual(next.count, 3)
        XCTAssertEqual(next[0]["disguise"] as? String, "wss://new.example.dev/a")
        XCTAssertEqual(next[0]["endpoint"] as? String, "192.0.2.1:443", "the rest of a known exit stays")
        XCTAssertEqual(next[1]["disguise"] as? String, "wss://fra.example.dev/b")
        XCTAssertEqual(next[2]["city"] as? String, "Paris")
        XCTAssertEqual(Engine.disguiseURLs(exits: next).count, 3)
    }

    func testANewDisguisedHostIsLookedUpAtOnce() {
        let lookedUp = ["Chicago": "wss://edge.example.dev/a", "Frankfurt": "wss://fra.example.dev/b"]
        // the same hosts (a new secret path on the same edge is no new host):
        // nothing to look up
        XCTAssertEqual(Engine.citiesToLookUpAgain(
            reply: ["disguises": ["Chicago": "wss://edge.example.dev/new", "Frankfurt": "wss://fra.example.dev/b"],
                    "errors": [String]()],
            lookedUp: lookedUp), [])
        // the engine moved Chicago to another edge and learnt Paris
        XCTAssertEqual(Engine.citiesToLookUpAgain(
            reply: ["disguises": ["chicago": "wss://other.example.dev/a", "Frankfurt": "wss://fra.example.dev/b",
                                  "Paris": "wss://par.example.dev/c"]],
            lookedUp: lookedUp), ["Paris", "chicago"])
        // a lookup refused as stale is looked up again, once per city
        XCTAssertEqual(Engine.citiesToLookUpAgain(
            reply: ["disguises": ["Chicago": "wss://other.example.dev/a"],
                    "errors": ["Chicago: looked up for another disguised address", "no exit in Rome"]],
            lookedUp: lookedUp), ["Chicago"])
        // an engine that says nothing about its disguises: nothing to do
        XCTAssertEqual(Engine.citiesToLookUpAgain(reply: [:], lookedUp: lookedUp), [])
    }
}
