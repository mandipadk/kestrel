import Foundation
import NetworkExtension
import Security

// The app's side of keeping the tunnel up: what the tunnel says about its
// exit, plain words for the system's errors, Connect automatically's rules
// and pause, the Keychain copy of the setup code, and restarting the tunnel.

// MARK: - Whether an exit answers

/// The tunnel's answer to "health": whether the engine has a session with an
/// exit, and if not, since when and why (when the engine says).
struct TunnelHealth: Equatable {
    var connected: Bool
    var reason: String?
    var downSince: Date?

    init(connected: Bool, reason: String? = nil, downSince: Date? = nil) {
        self.connected = connected
        self.reason = reason
        self.downSince = downSince
    }

    /// When the tunnel last asked the engine to dial again (after a wake or
    /// a network change), and whether the engine could.
    var resetAt: Date?
    var resetAccepted: Bool?

    init?(reply: [String: Any]) {
        guard let state = reply["state"] as? String else { return nil }
        connected = state == "Connected"
        reason = (reply["reason"] as? String).flatMap { $0.isEmpty ? nil : $0 }
        downSince = (reply["down_since"] as? NSNumber).map { Date(timeIntervalSince1970: $0.doubleValue) }
        resetAt = (reply["reset_at"] as? NSNumber).map { Date(timeIntervalSince1970: $0.doubleValue) }
        resetAccepted = reply["reset_accepted"] as? Bool
    }

    /// The tunnel asked the engine to dial again after a wake or a network
    /// change, the engine couldn't (it has no such method yet), and still no
    /// exit answers: the app restarts the tunnel instead.
    func needsRestartAfterReset(now: Date = Date()) -> Bool {
        guard !connected, resetAccepted == false, let resetAt else { return false }
        let since = now.timeIntervalSince(resetAt)
        return since >= 8 && since < 120
    }

    /// No exit has answered for long enough to say so (brief gaps while the
    /// engine moves between exits or links are normal).
    func notReaching(now: Date = Date(), after grace: TimeInterval = 8) -> Bool {
        guard !connected else { return false }
        guard let downSince else { return true }
        return now.timeIntervalSince(downSince) >= grace
    }
}

// MARK: - Plain errors

/// What a button next to an error does.
enum FixAction: Equatable {
    /// connect again (a restart of the tunnel if it is up)
    case tryAgain
    /// a new setup code (the key was refused, or the settings are damaged)
    case scanNewCode
    /// macOS: allow the network extension in System Settings
    case allowExtension
    /// put back VPN settings the owner removed in the system's settings
    case restore

    var title: String {
        switch self {
        case .tryAgain: return "Try Again"
        case .scanNewCode:
            #if os(macOS)
            return "New Setup Code…"
            #else
            return "Scan New Code"
            #endif
        case .allowExtension: return "Open System Settings"
        case .restore: return "Restore"
        }
    }
}

/// One sentence for an error the system or the tunnel gave, a button that
/// fixes it, and the exact code for Connection details.
struct PlainError: Equatable {
    let sentence: String
    let action: FixAction?
    let code: String

    static func from(_ err: NSError) -> PlainError {
        var code = "\(err.domain) \(err.code)"
        if let under = err.userInfo[NSUnderlyingErrorKey] as? NSError {
            code += " (\(under.domain) \(under.code): \(under.localizedDescription))"
        }
        let (sentence, action) = words(err)
        return PlainError(sentence: sentence, action: action, code: code)
    }

    private static func words(_ err: NSError) -> (String, FixAction?) {
        if err.domain == "dev.mandip.kestrel" {
            // the tunnel's own messages are already plain
            if err.code == 2 { return ("Kestrel was restarting its tunnel. Connect again.", .tryAgain) }
            let text = err.localizedDescription
            return (text, text.contains("no Kestrel key") ? .scanNewCode : .tryAgain)
        }
        if err.domain == NEVPNErrorDomain, let code = NEVPNError.Code(rawValue: err.code) {
            switch code {
            case .configurationInvalid:
                return ("Kestrel's VPN settings are damaged. Scan a new setup code to replace them.", .scanNewCode)
            case .configurationDisabled:
                return ("Kestrel's VPN is turned off in the system's VPN settings.", .tryAgain)
            case .connectionFailed:
                return ("The tunnel couldn't start.", .tryAgain)
            case .configurationStale:
                return ("Kestrel's VPN settings changed while they were being saved.", .tryAgain)
            case .configurationReadWriteFailed:
                return ("The system's VPN service didn't answer.", .tryAgain)
            case .configurationUnknown:
                return ("The system couldn't connect Kestrel.", .tryAgain)
            @unknown default:
                break
            }
        }
        if err.domain == NEVPNConnectionErrorDomain, let code = NEVPNConnectionError(rawValue: err.code) {
            switch code {
            case .overslept:
                return ("The connection ended while this device was asleep.", .tryAgain)
            case .noNetworkAvailable:
                return ("There's no network to connect through. Join Wi-Fi or turn on cellular data.", .tryAgain)
            case .unrecoverableNetworkChange:
                return ("The network changed and the tunnel couldn't follow.", .tryAgain)
            case .configurationFailed:
                return ("The system couldn't apply Kestrel's tunnel settings.", .tryAgain)
            case .serverAddressResolutionFailed:
                return ("The exit's address couldn't be looked up on this network.", .tryAgain)
            case .serverNotResponding, .serverDead:
                return ("The exit isn't answering.", .tryAgain)
            case .authenticationFailed:
                return ("The exit didn't accept this device's key. It may have been revoked.", .scanNewCode)
            case .pluginFailed:
                return ("Kestrel's tunnel stopped unexpectedly.", .tryAgain)
            case .configurationNotFound:
                return ("Kestrel's VPN settings are missing.", .tryAgain)
            case .pluginDisabled:
                #if os(macOS)
                return ("Kestrel's network extension is turned off.", .allowExtension)
                #else
                return ("Kestrel's tunnel is turned off in the system's VPN settings.", .tryAgain)
                #endif
            default:
                return ("The exit ended the connection.", .tryAgain)
            }
        }
        return ("Couldn't connect: \(err.localizedDescription)", .tryAgain)
    }
}

/// Why the tunnel went off, kept for Connection details.
struct Drop: Codable, Equatable {
    let at: Date
    let reason: String
}

// MARK: - Connect automatically

enum OnDemand {
    /// The rules the system follows when Connect automatically is on:
    /// connect everywhere, and off on trusted Wi-Fi. While the owner has
    /// connected by hand, trusted Wi-Fi is left alone instead (Ignore), so
    /// the system doesn't take down the connection they just asked for.
    static func rules(trusted: [String], connectedByHand: Bool) -> [NEOnDemandRule] {
        var rules: [NEOnDemandRule] = []
        if !trusted.isEmpty {
            let home: NEOnDemandRule = connectedByHand ? NEOnDemandRuleIgnore() : NEOnDemandRuleDisconnect()
            home.interfaceTypeMatch = .wiFi
            home.ssidMatch = trusted
            rules.append(home)
        }
        rules.append(NEOnDemandRuleConnect())
        return rules
    }

    /// Whether saved rules are the by-hand kind (see `rules`).
    static func byHand(_ rules: [NEOnDemandRule]?) -> Bool {
        (rules ?? []).contains { $0 is NEOnDemandRuleIgnore }
    }

    /// Connect automatically's state from what the system holds:
    /// `systemEnabled` nil when there is no configuration. On in the system
    /// (perhaps switched on in its VPN settings) ends a pause; a pause kept
    /// from before means it is on, just paused.
    static func state(systemEnabled: Bool?, pausedUntil: Date?) -> (on: Bool, pausedUntil: Date?) {
        guard let systemEnabled else { return (false, nil) }
        if systemEnabled { return (true, nil) }
        return (pausedUntil != nil, pausedUntil)
    }

    /// Whether this device is on one of the trusted Wi-Fi networks: nil when
    /// it is on Wi-Fi but the system won't name it (and some are trusted).
    /// Off Wi-Fi (cellular, Ethernet) is never trusted.
    static func onTrusted(_ current: String?, onWiFi: Bool, trusted: [String]) -> Bool? {
        guard !trusted.isEmpty else { return false }
        if let current { return trusted.contains(current) }
        return onWiFi ? nil : false
    }

    /// "until you connect again": a pause with no end time.
    static let untilConnect = Date.distantFuture

    /// A settings line's words for a pause that ends at `until`.
    static func pauseShort(until: Date, now: Date = Date()) -> String {
        if until == untilConnect { return "Paused until you connect again." }
        return "Paused until \(time(until, now: now))."
    }

    private static func time(_ date: Date, now: Date) -> String {
        date.formatted(date: Calendar.current.isDate(date, inSameDayAs: now) ? .omitted : .abbreviated, time: .shortened)
    }

    /// The panel's words for a pause that ends at `until`.
    static func pauseDetail(until: Date, now: Date = Date()) -> String {
        if until == untilConnect { return "Kestrel stays off until you connect again." }
        #if os(iOS)
        // iOS wakes the app for it when it sees fit, not to the minute
        return "Connect automatically comes back after \(time(until, now: now)), or when you open Kestrel."
        #else
        return "Connect automatically comes back at \(time(until, now: now))."
        #endif
    }
}

// MARK: - The Keychain copy of the setup code

/// Where the setup code's copy lives. The app uses the Keychain; the tests
/// use memory.
protocol SecretStore {
    func read() -> String?
    @discardableResult func write(_ value: String) -> Bool
    func delete()
}

/// The setup code in the Keychain: this device only, readable after its
/// first unlock (so the tunnel's configuration can be rebuilt after a
/// restart), never synced to other devices.
struct KeychainStore: SecretStore {
    var service = "dev.mandip.kestrel.setup-code"
    var account = "setup-code"

    private func query(dataProtection: Bool) -> [String: Any] {
        var q: [String: Any] = [
            kSecClass as String: kSecClassGenericPassword,
            kSecAttrService as String: service,
            kSecAttrAccount as String: account,
        ]
        #if os(macOS)
        // the iOS-style keychain, which honours "this device only"; builds
        // without the entitlement for it fall back to the login keychain
        if dataProtection { q[kSecUseDataProtectionKeychain as String] = true }
        #endif
        return q
    }

    private var stores: [Bool] {
        #if os(macOS)
        return [true, false]
        #else
        return [true]
        #endif
    }

    func read() -> String? {
        for dp in stores {
            var q = query(dataProtection: dp)
            q[kSecReturnData as String] = true
            q[kSecMatchLimit as String] = kSecMatchLimitOne
            var out: CFTypeRef?
            if SecItemCopyMatching(q as CFDictionary, &out) == errSecSuccess, let data = out as? Data {
                return String(data: data, encoding: .utf8)
            }
        }
        return nil
    }

    @discardableResult
    func write(_ value: String) -> Bool {
        let data = Data(value.utf8)
        for dp in stores {
            let q = query(dataProtection: dp)
            var status = SecItemUpdate(q as CFDictionary, [kSecValueData as String: data] as CFDictionary)
            if status == errSecItemNotFound {
                var add = q
                add[kSecValueData as String] = data
                add[kSecAttrAccessible as String] = kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly
                status = SecItemAdd(add as CFDictionary, nil)
            }
            if status == errSecSuccess { return true }
            if status != errSecMissingEntitlement { NSLog("Kestrel: Keychain save failed (\(status))") }
        }
        return false
    }

    func delete() {
        for dp in stores { SecItemDelete(query(dataProtection: dp) as CFDictionary) }
    }
}

/// An in-memory store (tests, and sample screens).
final class MemoryStore: SecretStore {
    var value: String?
    init(_ value: String? = nil) { self.value = value }
    func read() -> String? { value }
    func write(_ value: String) -> Bool {
        self.value = value
        return true
    }
    func delete() { value = nil }
}

enum KeyBackup {
    /// Whether a configuration found after a Remove the system couldn't
    /// finish is the one to remove: unless it holds the key this device was
    /// set up with again since.
    static func isLeftover(configurationKey: String?, current: DeviceKey?) -> Bool {
        guard let current, let configurationKey, let key = DeviceKey.parse(configurationKey) else { return true }
        return key != current
    }

    /// Whether to put back a missing configuration from the Keychain copy
    /// (which asks the system, and the system asks the owner). `ownerAsked`:
    /// Restore, Try Again or Connect. Otherwise only at launch, never for a
    /// removal seen while the app runs (that was the owner's doing), and
    /// not again after the system's prompt was declined.
    static func shouldRebuild(ownerAsked: Bool, atLaunch: Bool, declinedBefore: Bool) -> Bool {
        if ownerAsked { return true }
        return atLaunch && !declinedBefore
    }

    /// The key to rebuild the VPN configuration from: only when the system
    /// answered and has no Kestrel configuration with a key (an unreadable
    /// one is most likely still there; rebuilding would make a second one),
    /// and the Keychain holds a code that still reads.
    static func codeToRebuild(configurationReadable: Bool, hasKey: Bool, backup: String?) -> (DeviceKey, String)? {
        guard configurationReadable, !hasKey, let backup, let key = DeviceKey.parse(backup) else { return nil }
        return (key, backup)
    }
}

// MARK: - Restarting the tunnel

/// The part of NEVPNConnection that restarting uses (a fake in the tests).
@MainActor
protocol TunnelConnection: AnyObject {
    var status: NEVPNStatus { get }
    func startTunnel() throws
    func stopTunnel()
}

extension NEVPNStatus {
    /// Up, or on its way up.
    var isActive: Bool { [.connected, .connecting, .reasserting].contains(self) }
}

/// Restarts the tunnel so it picks up new settings, going by the
/// connection's own status (the app's copy of it arrives a moment later).
/// The tunnel's process leaves half a second after it stops (its engine
/// starts once per process); a start that reaches it first fails at once,
/// and is tried again.
@MainActor
enum Reconnector {
    struct Timing {
        var poll: TimeInterval = 0.1
        var stopTimeout: TimeInterval = 8
        /// after the stop: the old tunnel process leaves in 0.5 s
        var settle: TimeInterval = 1
        /// for a start to show up as connecting
        var startNotice: TimeInterval = 2
        /// for a start to finish (the tunnel waits up to 10 s for an exit)
        var startTimeout: TimeInterval = 15
        var attempts = 3
    }

    typealias Sleep = @Sendable (TimeInterval) async -> Void
    /// Waits even in a cancelled task: a restart cut short would start the
    /// tunnel before the old one is gone.
    nonisolated static let realSleep: Sleep = { seconds in
        await withCheckedContinuation { (cont: CheckedContinuation<Void, Never>) in
            DispatchQueue.global().asyncAfter(deadline: .now() + seconds) { cont.resume() }
        }
    }

    /// Asked before every start: false once the owner has turned Kestrel off.
    typealias KeepGoing = @MainActor () -> Bool

    /// Stops the tunnel, waits until it is really off, and starts it again.
    @discardableResult
    static func restart(_ c: TunnelConnection, timing: Timing = Timing(), sleep: Sleep = realSleep,
                        keepGoing: KeepGoing = { true }) async -> Bool {
        if c.status != .disconnected && c.status != .invalid { c.stopTunnel() }
        var waited: TimeInterval = 0
        while c.status != .disconnected && c.status != .invalid && waited < timing.stopTimeout {
            await sleep(timing.poll)
            waited += timing.poll
        }
        await sleep(timing.settle)
        return await ensureUp(c, timing: timing, sleep: sleep, keepGoing: keepGoing)
    }

    /// Starts the tunnel unless it is up or on its way (Connect automatically
    /// may have started it already), trying again when a start fails at once.
    @discardableResult
    static func ensureUp(_ c: TunnelConnection, timing: Timing = Timing(), sleep: Sleep = realSleep,
                         keepGoing: KeepGoing = { true }) async -> Bool {
        for attempt in 0..<timing.attempts {
            guard keepGoing() else { return c.status.isActive }
            if c.status.isActive {
                if await settled(c, timing: timing, sleep: sleep) { return true }
            } else {
                do {
                    try c.startTunnel()
                } catch {
                    if attempt + 1 < timing.attempts { await sleep(timing.settle) }
                    continue
                }
                // the start shows up as connecting within a moment
                var waited: TimeInterval = 0
                while !c.status.isActive && waited < timing.startNotice {
                    await sleep(timing.poll)
                    waited += timing.poll
                }
                if c.status.isActive, await settled(c, timing: timing, sleep: sleep) { return true }
            }
            if attempt + 1 < timing.attempts { await sleep(timing.settle) }
        }
        return c.status.isActive
    }

    /// Waits while the tunnel is connecting: true if it ends up (connected,
    /// or reasserting while it looks for an exit), false if it falls off.
    private static func settled(_ c: TunnelConnection, timing: Timing, sleep: Sleep) async -> Bool {
        var waited: TimeInterval = 0
        while c.status == .connecting && waited < timing.startTimeout {
            await sleep(timing.poll)
            waited += timing.poll
        }
        return c.status == .connected || c.status == .reasserting || c.status == .connecting
    }
}

/// The real connection.
@MainActor
final class SystemConnection: TunnelConnection {
    let connection: NEVPNConnection
    init(_ connection: NEVPNConnection) { self.connection = connection }
    var status: NEVPNStatus { connection.status }
    func startTunnel() throws { try connection.startVPNTunnel() }
    func stopTunnel() { connection.stopVPNTunnel() }
}
