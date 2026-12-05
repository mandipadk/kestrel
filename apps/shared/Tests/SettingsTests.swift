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
    func testAlwaysDisguiseWaitsForADisguisedAddress() throws {
        let model = TunnelModel()
        model.link = "disguised"
        // a device set up from an old code: no exit has a disguised address
        model.exits = twoExits.map { KestrelExit(c: $0.c, e: $0.e, k: $0.k) }
        let key = device(exits: model.exits)
        XCTAssertFalse(model.canDisguise)
        XCTAssertTrue(model.showsDisguise, "a setting that is on must stay visible so it can be turned off")
        XCTAssertFalse(model.config(for: key).contains("\"link\""))
        // once the exits are known, the setting applies
        model.exits = twoExits
        XCTAssertTrue(model.config(for: key).contains(#""link":"disguised""#))
        model.link = nil
        model.exits = twoExits.map { KestrelExit(c: $0.c, e: $0.e, k: $0.k) }
        XCTAssertFalse(model.showsDisguise)
    }

    func testTheTunnelLooksDisguisedAddressesUpBeforeItStarts() throws {
        XCTAssertEqual(Engine.hostAndPort("wss://edge.example.dev/a")?.0, "edge.example.dev")
        XCTAssertEqual(Engine.hostAndPort("wss://edge.example.dev:8443/a")?.1, 8443)
        XCTAssertNil(Engine.hostAndPort("https://edge.example.dev/a"))
        XCTAssertEqual(Engine.lookup("localhost", port: 443).first, "127.0.0.1:443")

        let exits = [KestrelExit(c: "Chicago", e: "192.0.2.1:443", k: key1, d: "wss://localhost/a"),
                     KestrelExit(c: "Frankfurt", e: "192.0.2.2:443", k: key2)]
        let key = device(exits: exits)
        let cache = FileManager.default.temporaryDirectory.appendingPathComponent("kestrel-settings-\(UUID())")
        let prepared = try Engine.prepare(configJSON: key.clientConfig(exits: exits, choice: nil), cacheDirectory: cache)
        let cfg = try XCTUnwrap(JSONSerialization.jsonObject(with: Data(prepared.utf8)) as? [String: Any])
        let list = try XCTUnwrap((cfg["kestrel_device"] as? [String: Any])?["exits"] as? [[String: Any]])
        XCTAssertEqual((list[0]["disguise_addrs"] as? [String])?.first, "127.0.0.1:443")
        XCTAssertNil(list[1]["disguise_addrs"], "an exit without a disguise gets nothing")
    }
}
