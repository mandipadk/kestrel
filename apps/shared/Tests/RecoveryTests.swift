import NetworkExtension
import XCTest

/// Keeping the tunnel up, no exit or device needed: saying when no exit
/// answers, restarting the tunnel for new settings, Connect automatically's
/// pause and rules, the Keychain copy of the key, and plain errors.
final class RecoveryTests: XCTestCase {
    private let secret = String(repeating: "a", count: 64)
    private let exitKey = String(repeating: "b", count: 64)

    // MARK: - Whether an exit answers

    func testTheEngineSaysWhetherAnExitAnswersAndWhyNot() {
        // today's engine: a state, no reason
        XCTAssertEqual(EngineHealth(connInfo: ["state": "Connecting"]), EngineHealth(state: "Connecting"))
        XCTAssertTrue(EngineHealth(connInfo: ["state": "Connected", "sessions": [["protocol": "sosistab3"]]]).connected)
        XCTAssertFalse(EngineHealth(connInfo: nil).connected)
        XCTAssertEqual(EngineHealth(connInfo: nil).state, "unknown")
        // an engine that says why, as text or as an object
        XCTAssertEqual(EngineHealth(connInfo: ["state": "Connecting", "reason": "key revoked"]).reason, "key revoked")
        XCTAssertEqual(EngineHealth(connInfo: ["state": "Connecting", "reason": ["code": "clock", "message": "clock is 9 minutes off"]]).reason,
                       "clock is 9 minutes off")
        XCTAssertEqual(EngineHealth(connInfo: ["state": "Connecting", "refusal": "unknown device"]).reason, "unknown device")
        XCTAssertNil(EngineHealth(connInfo: ["state": "Connecting", "reason": "  "]).reason)
    }

    func testTheAppSaysNotReachingOnlyAfterAGrace() {
        let now = Date()
        let reply: [String: Any] = ["state": "Connecting", "reason": "exit down", "down_since": now.timeIntervalSince1970 - 3]
        let health = try! XCTUnwrap(TunnelHealth(reply: reply))
        XCTAssertFalse(health.connected)
        XCTAssertEqual(health.reason, "exit down")
        XCTAssertFalse(health.notReaching(now: now), "three seconds without a session is a normal gap")
        XCTAssertTrue(health.notReaching(now: now.addingTimeInterval(10)))
        XCTAssertFalse(TunnelHealth(connected: true).notReaching(now: now.addingTimeInterval(100)))
        XCTAssertNil(TunnelHealth(reply: ["logs": []]), "a reply without a state is not a health reply")
    }

    // MARK: - Plain errors

    func testErrorsBecomeOneSentenceAndAButton() {
        let revoked = PlainError.from(NSError(domain: NEVPNConnectionErrorDomain,
                                              code: NEVPNConnectionError.authenticationFailed.rawValue))
        XCTAssertEqual(revoked.action, .scanNewCode)
        XCTAssertTrue(revoked.sentence.hasSuffix("."))
        XCTAssertTrue(revoked.code.contains(NEVPNConnectionErrorDomain), "the code is kept for Connection details")

        let noNetwork = PlainError.from(NSError(domain: NEVPNConnectionErrorDomain,
                                                code: NEVPNConnectionError.noNetworkAvailable.rawValue))
        XCTAssertEqual(noNetwork.action, .tryAgain)
        XCTAssertFalse(noNetwork.sentence.contains("NEVPN"), "no codes in the sentence")

        let disabled = PlainError.from(NSError(domain: NEVPNErrorDomain, code: NEVPNError.configurationDisabled.rawValue))
        XCTAssertEqual(disabled.action, .tryAgain)
        let damaged = PlainError.from(NSError(domain: NEVPNErrorDomain, code: NEVPNError.configurationInvalid.rawValue))
        XCTAssertEqual(damaged.action, .scanNewCode)

        let ours = PlainError.from(NSError(domain: "dev.mandip.kestrel", code: 1,
                                           userInfo: [NSLocalizedDescriptionKey: "This device has no Kestrel key yet. Open Kestrel and add it."]))
        XCTAssertEqual(ours.sentence, "This device has no Kestrel key yet. Open Kestrel and add it.")
        XCTAssertEqual(ours.action, .scanNewCode)

        let other = PlainError.from(NSError(domain: "SomeDomain", code: 7, userInfo: [NSLocalizedDescriptionKey: "Odd."]))
        XCTAssertEqual(other.sentence, "Couldn't connect: Odd.")
        XCTAssertEqual(other.code, "SomeDomain 7")
    }

    // MARK: - Connect automatically

    func testConnectingByHandLeavesTrustedWiFiAlone() {
        let usual = OnDemand.rules(trusted: ["Home"], connectedByHand: false)
        XCTAssertTrue(usual[0] is NEOnDemandRuleDisconnect)
        XCTAssertEqual(usual[0].ssidMatch, ["Home"])
        XCTAssertTrue(usual[1] is NEOnDemandRuleConnect)
        XCTAssertFalse(OnDemand.byHand(usual))

        let byHand = OnDemand.rules(trusted: ["Home"], connectedByHand: true)
        XCTAssertTrue(byHand[0] is NEOnDemandRuleIgnore, "a connection made by hand on trusted Wi-Fi must not be taken down")
        XCTAssertEqual(byHand[0].ssidMatch, ["Home"])
        XCTAssertTrue(byHand[1] is NEOnDemandRuleConnect)
        XCTAssertTrue(OnDemand.byHand(byHand))

        let none = OnDemand.rules(trusted: [], connectedByHand: true)
        XCTAssertEqual(none.count, 1)
        XCTAssertTrue(none[0] is NEOnDemandRuleConnect)
    }

    func testWhatTheSystemHoldsDecidesConnectAutomatically() {
        let later = Date().addingTimeInterval(900)
        // a pause turns the system's switch off: on, just paused
        XCTAssertTrue(OnDemand.state(systemEnabled: false, pausedUntil: later) == (true, later))
        XCTAssertTrue(OnDemand.state(systemEnabled: false, pausedUntil: nil) == (false, nil))
        // switched on in the system's VPN settings: the pause is over
        XCTAssertTrue(OnDemand.state(systemEnabled: true, pausedUntil: later) == (true, nil))
        // no configuration at all
        XCTAssertTrue(OnDemand.state(systemEnabled: nil, pausedUntil: later) == (false, nil))
    }

    func testTrustedWiFiIsKnownOnlyWhenTheSystemNamesIt() {
        XCTAssertEqual(OnDemand.onTrusted("Home", onWiFi: true, trusted: ["Home", "Studio"]), true)
        XCTAssertEqual(OnDemand.onTrusted("Cafe", onWiFi: true, trusted: ["Home"]), false)
        XCTAssertNil(OnDemand.onTrusted(nil, onWiFi: true, trusted: ["Home"]), "on Wi-Fi whose name is unknown")
        XCTAssertEqual(OnDemand.onTrusted(nil, onWiFi: false, trusted: ["Home"]), false, "cellular or Ethernet is never trusted")
        XCTAssertEqual(OnDemand.onTrusted(nil, onWiFi: true, trusted: []), false, "nothing is trusted")
    }

    func testATunnelWhoseEngineCantRedialIsRestartedAfterANetworkChange() {
        let changed = Date()
        var health = TunnelHealth(connected: false, downSince: changed)
        health.resetAt = changed
        health.resetAccepted = false
        XCTAssertFalse(health.needsRestartAfterReset(now: changed.addingTimeInterval(3)), "give the engine a moment")
        XCTAssertTrue(health.needsRestartAfterReset(now: changed.addingTimeInterval(10)))
        XCTAssertFalse(health.needsRestartAfterReset(now: changed.addingTimeInterval(600)), "a change long ago is not the cause")
        health.resetAccepted = true
        XCTAssertFalse(health.needsRestartAfterReset(now: changed.addingTimeInterval(10)), "the engine redials by itself")
        health.resetAccepted = false
        health.connected = true
        XCTAssertFalse(health.needsRestartAfterReset(now: changed.addingTimeInterval(10)))
        let reply: [String: Any] = ["state": "Connecting", "down_since": changed.timeIntervalSince1970,
                                    "reset_at": changed.timeIntervalSince1970, "reset_accepted": false]
        XCTAssertEqual(TunnelHealth(reply: reply)?.needsRestartAfterReset(now: changed.addingTimeInterval(10)), true)
    }

    @MainActor
    func testAPauseComesBackByItselfAndIsKeptAcrossLaunches() async throws {
        let defaults = UserDefaults.standard
        defer { defaults.removeObject(forKey: "autoPausedUntil") }
        let model = TunnelModel()
        model.keyStore = MemoryStore()
        model.onDemand = true
        XCTAssertFalse(model.autoPaused)

        // until you connect again: no end time, and kept for the next launch
        await model.pause(until: OnDemand.untilConnect)
        XCTAssertTrue(model.autoPaused)
        XCTAssertEqual(defaults.object(forKey: "autoPausedUntil") as? Double, OnDemand.untilConnect.timeIntervalSince1970)
        XCTAssertEqual(OnDemand.pauseDetail(until: OnDemand.untilConnect), "Kestrel stays off until you connect again.")

        // a timed pause ends by itself
        await model.pause(for: 0.3)
        XCTAssertTrue(model.autoPaused)
        for _ in 0..<40 where model.pausedUntil != nil {
            try await Task.sleep(nanoseconds: 50_000_000)
        }
        XCTAssertNil(model.pausedUntil, "Connect automatically should come back when the pause ends")
        XCTAssertTrue(model.onDemand)
        XCTAssertNil(defaults.object(forKey: "autoPausedUntil"))

        // one that ended while the app wasn't running ends when asked
        await model.pause(until: Date().addingTimeInterval(3600))
        XCTAssertTrue(model.autoPaused)
        await model.resumeIfPauseOver()
        XCTAssertTrue(model.autoPaused, "an hour's pause isn't over yet")
        await model.resumeAutomatic()
        XCTAssertFalse(model.autoPaused)

        // nothing to pause while Connect automatically is off
        model.onDemand = false
        await model.pause(for: 60)
        XCTAssertNil(model.pausedUntil)
    }

    // MARK: - The Keychain copy of the key

    private func code() throws -> String {
        let json = try JSONSerialization.data(withJSONObject: ["n": "mac", "s": secret, "e": "192.0.2.1:443", "k": exitKey])
        return "kestrel1:" + json.base64EncodedString()
            .replacingOccurrences(of: "+", with: "-").replacingOccurrences(of: "/", with: "_")
            .trimmingCharacters(in: CharacterSet(charactersIn: "="))
    }

    func testTheConfigurationIsRebuiltOnlyWhenItIsReallyGone() throws {
        let code = try code()
        // gone, and the Keychain has the code: rebuild with that key
        let rebuilt = KeyBackup.codeToRebuild(configurationReadable: true, hasKey: false, backup: code)
        XCTAssertEqual(rebuilt?.0.name, "mac")
        XCTAssertEqual(rebuilt?.1, code)
        // unreadable is not gone: a rebuild would make a second configuration
        XCTAssertNil(KeyBackup.codeToRebuild(configurationReadable: false, hasKey: false, backup: code))
        // still there
        XCTAssertNil(KeyBackup.codeToRebuild(configurationReadable: true, hasKey: true, backup: code))
        // nothing (or nothing readable) kept
        XCTAssertNil(KeyBackup.codeToRebuild(configurationReadable: true, hasKey: false, backup: nil))
        XCTAssertNil(KeyBackup.codeToRebuild(configurationReadable: true, hasKey: false, backup: "kestrel1:broken"))
    }

    @MainActor
    func testRemovingTheKeyAlsoRemovesItsKeychainCopy() async throws {
        let model = TunnelModel()
        let store = MemoryStore(try code())
        model.keyStore = store
        model.readSaved = { .none }
        await model.forget()
        XCTAssertNil(store.value, "after Remove, nothing is left to rebuild the key from")
    }

    func testTheKeychainKeepsTheCode() throws {
        let store = KeychainStore(service: "dev.mandip.kestrel.tests-\(UUID())", account: "setup-code")
        defer { store.delete() }
        // test bundles run unsigned; some runners have no Keychain they may write to
        try XCTSkipUnless(store.write("kestrel1:first"), "no writable Keychain here")
        XCTAssertEqual(store.read(), "kestrel1:first")
        XCTAssertTrue(store.write("kestrel1:second"), "a new code replaces the copy")
        XCTAssertEqual(store.read(), "kestrel1:second")
        store.delete()
        XCTAssertNil(store.read())
    }

    // MARK: - Restarting the tunnel

    @MainActor
    func testARestartWaitsUntilTheTunnelIsReallyOff() async {
        let c = FakeConnection(status: .connected)
        c.stopTicks = 5
        c.starts = [.connects]
        let ok = await Reconnector.restart(c, sleep: { _ in await c.tick() })
        XCTAssertTrue(ok)
        XCTAssertEqual(c.events, ["stop", "start"])
        XCTAssertEqual(c.statusAtStart, [.disconnected], "the start must come after the tunnel is off, by its own status")
        XCTAssertGreaterThanOrEqual(c.ticksBeforeStart, 5)
        XCTAssertEqual(c.status, .connected)
    }

    @MainActor
    func testAStartThatFailsAtOnceIsTriedAgain() async {
        // the first start reaches the old tunnel process, which leaves
        let c = FakeConnection(status: .connected)
        c.starts = [.failsAtOnce, .connects]
        let ok = await Reconnector.restart(c, sleep: { _ in await c.tick() })
        XCTAssertTrue(ok)
        XCTAssertEqual(c.events, ["stop", "start", "start"])
        XCTAssertEqual(c.status, .connected)
    }

    @MainActor
    func testARestartThatNeverComesUpSaysSo() async {
        let c = FakeConnection(status: .connected)
        c.starts = [.failsAtOnce, .throwsError, .failsAtOnce]
        let ok = await Reconnector.restart(c, sleep: { _ in await c.tick() })
        XCTAssertFalse(ok)
        XCTAssertEqual(c.events.filter { $0 == "start" }.count, 3)
    }

    @MainActor
    func testTurningOffDuringAStartIsNotUndone() async {
        // the owner turns Kestrel off while the first start is failing
        let c = FakeConnection(status: .disconnected)
        c.starts = [.failsAtOnce, .connects]
        var turnedOff = false
        let ok = await Reconnector.ensureUp(c, sleep: { _ in
            await c.tick()
            await MainActor.run { if c.events.count == 1 { turnedOff = true } }
        }, keepGoing: { !turnedOff })
        XCTAssertFalse(ok)
        XCTAssertEqual(c.events, ["start"], "no second start once the owner turned it off")
    }

    @MainActor
    func testEnsureUpLeavesARunningTunnelAlone() async {
        let c = FakeConnection(status: .connected)
        let ok = await Reconnector.ensureUp(c, sleep: { _ in await c.tick() })
        XCTAssertTrue(ok)
        XCTAssertEqual(c.events, [], "a tunnel that is up is neither stopped nor started")

        // one Connect automatically is already starting counts as up once it is
        let starting = FakeConnection(status: .connecting)
        starting.connectingTicks = 3
        let up = await Reconnector.ensureUp(starting, sleep: { _ in await starting.tick() })
        XCTAssertTrue(up)
        XCTAssertEqual(starting.events, [])
    }

    // MARK: - Looking the disguised addresses up again

    func testDisguisedAddressesAreLookedUpOutsideTheTunnelByCity() {
        XCTAssertEqual(ScopedLookup.resolve("localhost", port: 443, interface: 0).first, "127.0.0.1:443")
        XCTAssertEqual(ScopedLookup.resolve("kestrel-test.invalid", port: 443, interface: 0, timeout: 1), [])
        let exits: [[String: Any]] = [
            ["city": "Chicago", "endpoint": "192.0.2.1:443", "disguise": "wss://localhost:8443/a"],
            ["city": "Frankfurt", "endpoint": "192.0.2.2:443"],
            ["city": "Paris", "endpoint": "192.0.2.3:443", "disguise": "https://not-a-websocket.example/b"],
        ]
        let found = Engine.disguiseAddresses(exits: exits) { ScopedLookup.resolveAll($0, interface: 0) }
        XCTAssertEqual(Array(found.keys), ["Chicago"])
        XCTAssertEqual(found["Chicago"]?.first, "127.0.0.1:8443")
    }

    /// What a `NetworkChange` did, in order, with an engine and lookups made up here.
    private final class ChangeLog {
        private let lock = NSLock()
        private var told: [(reason: String, addrs: [String: [String]], urls: [String: String], at: Date)] = []
        private var asked: [[String]] = []
        func tell(_ reason: String, _ addrs: [String: [String]], _ urls: [String: String]) {
            lock.withLock { told.append((reason, addrs, urls, Date())) }
        }
        func ask(_ exits: [[String: Any]]) -> Int {
            lock.withLock { asked.append(exits.compactMap { $0["city"] as? String }); return asked.count }
        }
        var tells: [(reason: String, addrs: [String: [String]], urls: [String: String], at: Date)] { lock.withLock { told } }
        var lookups: [[String]] { lock.withLock { asked } }
    }

    private let twoExits: [[String: Any]] = [
        ["city": "Chicago", "endpoint": "192.0.2.1:443", "disguise": "wss://edge-c.example/a"],
        ["city": "Frankfurt", "endpoint": "192.0.2.2:443", "disguise": "wss://edge-f.example/b"],
    ]

    func testANetworkChangeRedialsBeforeTheLookupsAnswer() {
        let log = ChangeLog(), queue = DispatchQueue(label: "change")
        let change = NetworkChange(exits: twoExits, queue: queue, tell: { log.tell($0, $1, $2); return [:] }, lookUp: { exits, interface in
            XCTAssertEqual(interface, 7)
            _ = log.ask(exits)
            Thread.sleep(forTimeInterval: 1)
            return ["Chicago": ["192.0.2.9:443"]]
        })
        let start = Date()
        XCTAssertTrue(queue.sync { change.happened("network-change", interface: 7) })
        XCTAssertLessThan(Date().timeIntervalSince(start), 0.5, "the redial waited for the lookups")
        XCTAssertEqual(log.tells.map(\.reason), ["network-change"])
        XCTAssertEqual(log.tells[0].addrs, [:])
        // and the queue stays free for health checks meanwhile
        let asked = Date()
        queue.sync {}
        XCTAssertLessThan(Date().timeIntervalSince(asked), 0.5)
        Thread.sleep(forTimeInterval: 1.5)
        XCTAssertEqual(log.tells.map(\.reason), ["network-change", Engine.addressesReason])
        XCTAssertEqual(log.tells[1].addrs, ["Chicago": ["192.0.2.9:443"]])
        XCTAssertEqual(log.tells[1].urls, ["Chicago": "wss://edge-c.example/a"], "only what was found")
    }

    func testAddressesFromTheLastNetworkAreDropped() {
        let log = ChangeLog(), queue = DispatchQueue(label: "change")
        let change = NetworkChange(exits: twoExits, queue: queue, tell: { log.tell($0, $1, $2); return [:] }, lookUp: { exits, interface in
            _ = log.ask(exits)
            Thread.sleep(forTimeInterval: interface == 1 ? 0.8 : 0.1)
            return ["Chicago": ["192.0.2.\(interface):443"]]
        })
        queue.sync { _ = change.happened("network-change", interface: 1) }
        queue.sync { _ = change.happened("network-change", interface: 2) }
        Thread.sleep(forTimeInterval: 1.5)
        XCTAssertEqual(log.lookups.count, 2)
        XCTAssertEqual(log.tells.filter { $0.reason == Engine.addressesReason }.map(\.addrs), [["Chicago": ["192.0.2.2:443"]]])
    }

    func testALookupWithoutAnAnswerIsTriedOnceMore() {
        for answersSecondTime in [true, false] {
            let log = ChangeLog(), queue = DispatchQueue(label: "change")
            let change = NetworkChange(exits: twoExits, queue: queue, retryAfter: 0.1, tell: { log.tell($0, $1, $2); return [:] }, lookUp: { exits, _ in
                log.ask(exits) == 2 && answersSecondTime ? ["Chicago": ["192.0.2.9:443"]] : [:]
            })
            queue.sync { _ = change.happened("network-change", interface: 1) }
            Thread.sleep(forTimeInterval: 0.8)
            XCTAssertEqual(log.lookups.count, 2)
            XCTAssertEqual(log.tells.map(\.reason), ["network-change"] + (answersSecondTime ? [Engine.addressesReason] : []))
        }
    }

    func testADisguiseThatMovedIsLookedUpOnceMoreAndNeverLoops() {
        let log = ChangeLog(), queue = DispatchQueue(label: "change")
        var n = 0
        // an engine that names yet another host for Chicago every time
        let change = NetworkChange(exits: twoExits, queue: queue, retryAfter: 0.1, tell: {
            log.tell($0, $1, $2)
            n += 1
            return ["disguises": ["Chicago": "wss://edge-\(n).example/a", "Frankfurt": "wss://edge-f.example/b"]]
        }, lookUp: { exits, _ in
            _ = log.ask(exits)
            return Engine.disguiseAddresses(exits: exits) { $0.map { _ in ["192.0.2.9:443"] } }
        })
        queue.sync { _ = change.happened("wake", interface: 1) }
        Thread.sleep(forTimeInterval: 0.8)
        XCTAssertEqual(log.lookups, [["Chicago", "Frankfurt"], ["Chicago"]])
        XCTAssertEqual(log.tells.map(\.reason), ["wake", Engine.addressesReason, Engine.addressesReason])
        XCTAssertEqual(log.tells[1].urls["Chicago"], "wss://edge-1.example/a", "the engine's own list is what gets looked up")
    }

    func testAnEngineThatCantRedialIsNotSentAddresses() {
        let log = ChangeLog(), queue = DispatchQueue(label: "change")
        let change = NetworkChange(exits: twoExits, queue: queue, tell: { log.tell($0, $1, $2); return nil }, lookUp: { exits, _ in _ = log.ask(exits); return [:] })
        XCTAssertFalse(queue.sync { change.happened("wake", interface: 1) })
        Thread.sleep(forTimeInterval: 0.3)
        XCTAssertEqual(log.lookups, [])
        XCTAssertEqual(log.tells.count, 1)
    }

    func testTheEngineConfigHasNoTaskLimit() throws {
        // the engine's pool closes the oldest flow first and every DNS lookup
        // is a flow: a cap would close long-lived connections while browsing
        let key = DeviceKey(n: "phone", s: secret, e: "192.0.2.1:443", k: exitKey)
        let cache = FileManager.default.temporaryDirectory.appendingPathComponent("kestrel-cap-\(UUID())")
        defer { try? FileManager.default.removeItem(at: cache) }
        let prepared = try Engine.prepare(configJSON: key.clientConfig, cacheDirectory: cache)
        let cfg = try XCTUnwrap(JSONSerialization.jsonObject(with: Data(prepared.utf8)) as? [String: Any])
        XCTAssertTrue(cfg["task_limit"] == nil || cfg["task_limit"] is NSNull)
        XCTAssertLessThanOrEqual(Engine.rpcBufferStart, 64 << 10, "the tunnel should not hold a megabyte per engine call")
    }

    func testARemovedConfigurationIsOnlyRebuiltAtLaunchOrWhenAsked() {
        // the owner's Restore, Try Again or Connect: always
        XCTAssertTrue(KeyBackup.shouldRebuild(ownerAsked: true, atLaunch: false, declinedBefore: true))
        // at launch (a reset or restored device): yes, unless the prompt was declined
        XCTAssertTrue(KeyBackup.shouldRebuild(ownerAsked: false, atLaunch: true, declinedBefore: false))
        XCTAssertFalse(KeyBackup.shouldRebuild(ownerAsked: false, atLaunch: true, declinedBefore: true))
        // removed while the app runs (on a wake or a return to the app): the owner's choice
        XCTAssertFalse(KeyBackup.shouldRebuild(ownerAsked: false, atLaunch: false, declinedBefore: false))
    }

    @MainActor
    func testRemoveWhileTheSettingsAreUnreadableLeavesTheAppSetUpAnew() async throws {
        defer { UserDefaults.standard.removeObject(forKey: "removalPending") }
        let model = TunnelModel()
        model.keyStore = MemoryStore(try code())
        // never the real VPN settings: the system can't read them right now
        model.readSaved = { .unreadable("test") }
        model.settingsUnreadable = true
        await model.forget()
        XCTAssertFalse(model.settingsUnreadable, "the app must not keep waiting on settings it just removed")
        XCTAssertNil(model.device)
        XCTAssertTrue(model.removalPending, "the configuration that couldn't be removed is removed at the next read")
        XCTAssertNotNil(model.error)
    }

    func testAPendingRemovalNeverDeletesANewSetup() throws {
        let old = try XCTUnwrap(DeviceKey.parse(try code()))
        let fresh = DeviceKey(n: "mac", s: String(repeating: "c", count: 64), e: "192.0.2.1:443", k: exitKey)
        // nothing set up since: whatever is left is removed
        XCTAssertTrue(KeyBackup.isLeftover(configurationKey: try code(), current: nil))
        // a configuration still holding the removed key while a new one is set up: remove it
        XCTAssertTrue(KeyBackup.isLeftover(configurationKey: try code(), current: fresh))
        // set up again since, and that setup saved into the configuration: keep it
        XCTAssertFalse(KeyBackup.isLeftover(configurationKey: try code(), current: old))
    }

    @MainActor
    func testTheMacReconnectsAtLaunchOnlyAfterAnUpdate() {
        let model = TunnelModel()
        let defaults = UserDefaults.standard
        defer { defaults.removeObject(forKey: "upBeforeRelaunch") }
        // an ordinary launch: nothing remembered, nothing to bring back
        defaults.removeObject(forKey: "upBeforeRelaunch")
        XCTAssertFalse(model.takeUpBeforeRelaunch())
        // up just before an update relaunched the app: once
        defaults.set(Date().timeIntervalSince1970, forKey: "upBeforeRelaunch")
        XCTAssertTrue(model.takeUpBeforeRelaunch())
        XCTAssertFalse(model.takeUpBeforeRelaunch(), "asking clears it")
        // remembered long ago: not this launch's business
        defaults.set(Date().timeIntervalSince1970 - 3600, forKey: "upBeforeRelaunch")
        XCTAssertFalse(model.takeUpBeforeRelaunch())
    }
}

/// A connection that changes status as a real one does, one tick at a time.
@MainActor
final class FakeConnection: TunnelConnection {
    enum Start { case connects, failsAtOnce, throwsError }

    var status: NEVPNStatus
    var stopTicks = 2
    var connectingTicks = 2
    var starts: [Start] = []
    private(set) var events: [String] = []
    private(set) var statusAtStart: [NEVPNStatus] = []
    private(set) var ticksBeforeStart = 0
    private var ticks = 0
    private var pending: [(at: Int, status: NEVPNStatus)] = []

    init(status: NEVPNStatus) {
        self.status = status
    }

    func tick() async {
        ticks += 1
        if status == .connecting, pending.isEmpty { pending = [(ticks + connectingTicks, .connected)] }
        while let next = pending.first, next.at <= ticks {
            status = next.status
            pending.removeFirst()
        }
    }

    func stopTunnel() {
        events.append("stop")
        status = .disconnecting
        pending = [(ticks + stopTicks, .disconnected)]
    }

    func startTunnel() throws {
        events.append("start")
        statusAtStart.append(status)
        if ticksBeforeStart == 0 { ticksBeforeStart = ticks }
        let next = starts.isEmpty ? .connects : starts.removeFirst()
        switch next {
        case .throwsError:
            throw NSError(domain: NEVPNErrorDomain, code: NEVPNError.configurationInvalid.rawValue)
        case .connects:
            status = .connecting
            pending = [(ticks + connectingTicks, .connected)]
        case .failsAtOnce:
            status = .connecting
            pending = [(ticks + 1, .disconnected)]
        }
    }
}
