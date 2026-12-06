import Foundation
import Network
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
    /// The app's one model (the iPhone app also reaches it when iOS wakes
    /// it in the background).
    static let shared = TunnelModel()

    @Published var loaded = false
    @Published var device: DeviceKey?
    @Published var status: NEVPNStatus = .invalid
    @Published var connectedSince: Date?
    @Published var publicIP: String?
    /// Connect automatically, as the owner set it: still on while paused.
    @Published var onDemand = false
    /// Connect automatically is paused until then (`OnDemand.untilConnect`:
    /// until the owner connects again), and comes back by itself.
    @Published var pausedUntil: Date?
    @Published var trustedNetworks: [String] = []
    @Published var report: ExitReport?
    @Published var error: String?
    /// The button that fixes `error`, when there is one.
    @Published var errorAction: FixAction?
    /// Whether an exit answers, while the tunnel is up (from the tunnel).
    @Published private(set) var health: TunnelHealth?
    /// The tunnel is up but no exit has answered for a while.
    @Published private(set) var notReachingExit = false
    /// The owner connected by hand while Connect automatically is on, so
    /// trusted Wi-Fi leaves the tunnel alone until it next goes off.
    @Published private(set) var connectedByHand = false
    /// Bumped each time a setup code is saved (the setup window closes).
    @Published private(set) var setupsSaved = 0
    /// Why the tunnel went off, newest last.
    @Published private(set) var drops: [Drop] = []
    /// All of the owner's exits this device knows (from its setup code, or
    /// learned from an exit's report), and the one to stay on (nil: automatic).
    @Published var exits: [KestrelExit] = []
    @Published var exitChoice: String?
    /// nil: automatic (direct, disguised when direct doesn't answer); "disguised": always.
    @Published var link: String?

    private var manager: NETunnelProviderManager?
    private var observer: NSObjectProtocol?
    private var wakeObserver: NSObjectProtocol?
    private var reportTask: Task<Void, Never>?
    private var healthTask: Task<Void, Never>?
    private var pauseTask: Task<Void, Never>?
    private let defaults = UserDefaults.standard
    /// The Keychain copy of the setup code.
    var keyStore: SecretStore = KeychainStore()
    /// What the exit last said went wrong (a fallback reason).
    private var lastExitError: (text: String, at: Date)?
    /// The owner turned the tunnel off: its going off is not a drop to report.
    private var stopping = false
    /// The app is restarting the tunnel (new settings, a new key, Try Again),
    /// or starting it with retries: its going off meanwhile is expected.
    private(set) var restarting = false
    /// A save is under way that a restart follows (saving can drop the tunnel).
    private var savingForRestart = false
    private var expectingDrop: Bool { restarting || savingForRestart }
    /// `error` came from a drop, and goes once the tunnel is back up.
    private var errorFromDrop = false
    private var checkingAddress = false

    var isOn: Bool { status == .connected }
    var isBusy: Bool { [.connecting, .disconnecting, .reasserting].contains(status) }

    /// Whether the tunnel is up or on its way, by the connection itself (the
    /// published `status` arrives a moment after a change).
    var tunnelActive: Bool { manager?.connection.status.isActive ?? false }

    /// Connect automatically is on but paused.
    var autoPaused: Bool { onDemand && pausedUntil != nil }

    init() {
        #if os(macOS)
        // a pause that ended while the Mac slept, and dead sessions after sleep
        wakeObserver = NSWorkspace.shared.notificationCenter.addObserver(
            forName: NSWorkspace.didWakeNotification, object: nil, queue: .main) { [weak self] _ in
            Task { @MainActor in self?.appBecameActive() }
        }
        #endif
        // leaving trusted Wi-Fi after connecting by hand there
        pathMonitor.pathUpdateHandler = { [weak self] _ in
            Task { @MainActor in self?.pathChanged() }
        }
        pathMonitor.start(queue: .main)
        wifiMonitor.pathUpdateHandler = { [weak self] _ in
            Task { @MainActor in self?.pathChanged() }
        }
        wifiMonitor.start(queue: .main)
    }

    private let pathMonitor = NWPathMonitor()
    /// Satisfied while a Wi-Fi network is usable.
    private let wifiMonitor = NWPathMonitor(requiredInterfaceType: .wifi)
    private var pathTask: Task<Void, Never>?

    /// Whether this device is on trusted Wi-Fi (nil: on Wi-Fi whose name the
    /// system won't give).
    private func onTrustedWiFi() async -> Bool? {
        guard !trustedNetworks.isEmpty else { return false }
        return OnDemand.onTrusted(await currentNetwork(), onWiFi: wifiMonitor.currentPath.status == .satisfied,
                                  trusted: trustedNetworks)
    }

    private func pathChanged() {
        guard connectedByHand, !isSample else { return }
        pathTask?.cancel()
        pathTask = Task { [weak self] in
            // the Wi-Fi name settles a moment after the path does
            try? await Task.sleep(nanoseconds: 2_000_000_000)
            guard !Task.isCancelled else { return }
            await self?.networkMayHaveChanged()
        }
    }

    func load() async {
        trustedNetworks = defaults.stringArray(forKey: "trustedNetworks") ?? []
        exits = (defaults.data(forKey: "exits")).flatMap { try? JSONDecoder().decode([KestrelExit].self, from: $0) } ?? []
        exitChoice = defaults.string(forKey: "exitChoice")
        link = defaults.string(forKey: "link")
        pausedUntil = (defaults.object(forKey: "autoPausedUntil") as? Double).map { Date(timeIntervalSince1970: $0) }
        drops = (defaults.data(forKey: "drops")).flatMap { try? JSONDecoder().decode([Drop].self, from: $0) } ?? []
        var readable = true
        switch await readSaved() {
        case .manager(let m):
            settingsUnreadable = false
            if removalPending {
                // a Remove the system couldn't finish: finish it, never take
                // the key back from it (a failure is tried again below)
                _ = await finishPendingRemoval(m)
                manager = nil
            } else {
                manager = m
            }
        case .none:
            manager = nil
            settingsUnreadable = false
            clearPendingRemoval()
        case .unreadable(let why):
            // Not "no key yet": the key is most likely still saved. Don't open
            // setup (a second setup would make a second VPN configuration);
            // say so and read again shortly.
            readable = false
            settingsUnreadable = true
            error = "The system didn't hand back Kestrel's VPN settings (\(why)). Kestrel will try again in a moment."
            scheduleReload()
        }
        // an unreadable configuration tells nothing: keep the pause and the
        // rest as they were until a read works
        if readable { adopt(manager) }
        observe()
        // Settings saved by an older build are brought up to date (stealth
        // link, packet size, the exit list) here, once the tunnel is off:
        // saving while connected can drop the connection.
        refreshStatus()
        // The configuration is gone (removed in the system's VPN settings,
        // a restored or reset device) but the Keychain has the code: put it
        // back without asking for the key again.
        if readable { await rebuildIfMissing(atLaunch: true) }
        if removalPending { scheduleReload() }
        // a pause kept from before: arrange its end (now, if it is over)
        if let until = pausedUntil { setPause(until) }
        loaded = true
    }

    /// Takes the key and Connect automatically's state from a configuration
    /// the system handed back.
    private func adopt(_ m: NETunnelProviderManager?) {
        if let raw = (m?.protocolConfiguration as? NETunnelProviderProtocol)?.providerConfiguration?["key"] as? String {
            device = DeviceKey.parse(raw)
            if exits.isEmpty, let x = device?.x { exits = x }
            if device != nil {
                backUp(raw)
                // set up on this install: a later removal is the owner's to undo
                defaults.set(true, forKey: "configured")
            }
        }
        let state = OnDemand.state(systemEnabled: m?.isOnDemandEnabled, pausedUntil: pausedUntil)
        if state.pausedUntil != pausedUntil { setPause(state.pausedUntil) }
        onDemand = state.on
        connectedByHand = OnDemand.byHand(m?.onDemandRules)
        if m != nil { defaults.set(onDemand, forKey: "onDemandWanted") }
    }

    /// Keeps the Keychain copy of the setup code current.
    private func backUp(_ raw: String) {
        if keyStore.read() != raw { keyStore.write(raw) }
    }

    /// Puts back a missing configuration from the Keychain copy: at launch
    /// (unless the system's prompt was declined before), or when the owner
    /// asks (Restore, Try Again, Connect). A removal seen while the app runs
    /// is the owner's choice and only offers Restore (`configurationRemoved`).
    private func rebuildIfMissing(ownerAsked: Bool = false, atLaunch: Bool = false) async {
        guard !forgetting, !removalPending else { return }
        let hasKey = (manager?.protocolConfiguration as? NETunnelProviderProtocol)?.providerConfiguration?["key"] != nil
        guard let (key, raw) = KeyBackup.codeToRebuild(configurationReadable: !settingsUnreadable, hasKey: hasKey,
                                                       backup: keyStore.read()) else { return }
        // the key is still here: never show "not set up" meanwhile
        device = key
        let declined = defaults.bool(forKey: "rebuildDeclined")
        // set up on this install before: the configuration was removed (in
        // the system's settings, perhaps while the app wasn't running), and
        // putting it back is the owner's call
        let removedHere = defaults.bool(forKey: "configured")
        guard KeyBackup.shouldRebuild(ownerAsked: ownerAsked, atLaunch: atLaunch && !removedHere,
                                      declinedBefore: declined) else {
            offerRestore()
            return
        }
        NSLog("Kestrel: the VPN configuration is missing; rebuilding it from the Keychain copy of the setup code")
        // Connect automatically as it was
        onDemand = defaults.bool(forKey: "onDemandWanted")
        lastSaveError = nil
        if await install(key, raw: raw) {
            logDrop("VPN configuration was missing; rebuilt from the Keychain copy")
        } else {
            // the system refused (most likely its prompt was declined): don't
            // ask again by itself; Restore asks once more
            if lastSaveError != nil { defaults.set(true, forKey: "rebuildDeclined") }
            offerRestore()
        }
    }

    /// The configuration is gone but the key is kept: say so, with Restore.
    private func offerRestore() {
        error = "Kestrel's VPN settings were removed."
        errorAction = .restore
        errorFromDrop = false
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
                guard !Task.isCancelled, let self, self.settingsUnreadable || self.removalPending else { break }
                // the app's own save under way: read once it is done
                if self.installing { continue }
                let generationBefore = self.generation
                let savesBefore = self.saves
                let read = await self.readSaved()
                // cancelled or removed while it read: what it read is gone
                guard !Task.isCancelled, self.generation == generationBefore, !self.forgetting else { break }
                // a save overlapped the read: what it read is out of date
                if self.saves != savesBefore || self.installing { continue }
                switch read {
                case .unreadable:
                    continue
                case .none:
                    // read fine, and there is truly nothing: not set up (or
                    // set up, and the configuration is gone: rebuild it, as
                    // at launch, which this read completes)
                    self.clearPendingRemoval()
                    self.settingsUnreadable = false
                    self.error = nil
                    await self.rebuildIfMissing(atLaunch: true)
                case .manager(let m):
                    if self.removalPending {
                        // a Remove the system couldn't finish: finish it
                        if await self.finishPendingRemoval(m) { break }
                        continue
                    }
                    self.manager = m
                    self.settingsUnreadable = false
                    self.error = nil
                    self.adopt(m)
                    self.refreshStatus()
                    await self.rebuildIfMissing(atLaunch: true)
                }
                break
            }
            if !Task.isCancelled { self?.reloadTask = nil }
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
        // the configuration changed outside this app (removed in the
        // system's VPN settings, or Connect On Demand switched there)
        configObserver = NotificationCenter.default.addObserver(forName: .NEVPNConfigurationChange, object: nil, queue: .main) { [weak self] _ in
            Task { @MainActor in self?.configurationChanged() }
        }
    }

    private var configObserver: NSObjectProtocol?
    private var configTask: Task<Void, Never>?

    /// Reads the configuration again after a change: picks up what the
    /// system says, and rebuilds a configuration that was removed.
    private func configurationChanged() {
        guard !isSample else { return }
        configTask?.cancel()
        configTask = Task { [weak self] in
            // changes come in bursts, and this app's own saves announce one too
            try? await Task.sleep(nanoseconds: 1_000_000_000)
            guard let self, !Task.isCancelled, !self.installing, !self.forgetting, self.loaded else { return }
            let savesBefore = self.saves
            let generationBefore = self.generation
            let read = await self.readSaved()
            // a save or a removal during the read makes what it read out of date
            guard !Task.isCancelled, self.saves == savesBefore, self.generation == generationBefore,
                  !self.installing, !self.forgetting else { return }
            switch read {
            case .unreadable:
                return
            case .none:
                self.clearPendingRemoval()
                guard self.device != nil, self.manager != nil else { return }
                NSLog("Kestrel: the VPN configuration was removed")
                self.manager = nil
                self.adopt(nil)
                // removed while the app runs: the owner's choice. Keep the
                // key and offer Restore; with no copy, it is not set up.
                if self.keyStore.read() == nil {
                    self.device = nil
                } else {
                    self.offerRestore()
                }
                self.refreshStatus()
            case .manager(let m):
                if self.removalPending {
                    _ = await self.finishPendingRemoval(m)
                    return
                }
                self.manager = m
                self.adopt(m)
                if self.errorAction == .restore {
                    self.error = nil
                    self.errorAction = nil
                }
                self.refreshStatus()
            }
        }
    }

    // MARK: - A Remove the system couldn't finish

    /// Remove ran but the system couldn't read or delete the configuration:
    /// the next read removes it instead of taking the key back from it.
    private(set) var removalPending: Bool {
        get { defaults.bool(forKey: "removalPending") }
        set {
            if newValue { defaults.set(true, forKey: "removalPending") } else { defaults.removeObject(forKey: "removalPending") }
        }
    }

    private func clearPendingRemoval() {
        if removalPending { removalPending = false }
    }

    /// Reads this app's VPN configuration (a stand-in in the tests, which
    /// must never touch the real one).
    var readSaved: () async -> SavedConfiguration = { await TunnelModel.savedManager() }

    /// Removes a configuration a Remove left behind. True when it is gone,
    /// or there was nothing to finish (false: `m` is a live configuration
    /// to adopt, or the removal failed again).
    private func finishPendingRemoval(_ m: NETunnelProviderManager) async -> Bool {
        // never while a setup saves (it may be saving into this very configuration)
        guard removalPending, !installing else { return false }
        let key = (m.protocolConfiguration as? NETunnelProviderProtocol)?.providerConfiguration?["key"] as? String
        guard KeyBackup.isLeftover(configurationKey: key, current: device) else {
            // set up again since (the new key went into the old configuration): keep it
            removalPending = false
            return false
        }
        // holds off saves meanwhile, as a save does
        installing = true
        defer { installing = false }
        m.connection.stopVPNTunnel()
        do {
            try await m.removeFromPreferences()
            removalPending = false
            if error?.hasPrefix("Kestrel couldn't remove") == true { error = nil }
            NSLog("Kestrel: finished removing the VPN configuration")
            return true
        } catch {
            NSLog("Kestrel: still couldn't remove the VPN configuration: \(error.localizedDescription)")
            return false
        }
    }

    /// The error of the last save the system refused (not one that never
    /// reached it).
    private var lastSaveError: NSError?

    /// Counts the app's own saves (each start and end), so a read that a
    /// save overlapped is not taken for the truth.
    private var saves = 0

    private var loadTask: Task<Void, Never>?

    /// Loads once, however many callers ask (the app's view, and iOS waking
    /// the app in the background).
    func loadIfNeeded() async {
        if loaded { return }
        if let loadTask { return await loadTask.value }
        let task = Task { await self.load() }
        loadTask = task
        await task.value
    }

    /// A start the owner asked for is under way (its failure is shown).
    private var attempting = false

    private func refreshStatus() {
        let conn = manager?.connection
        let previous = status
        status = conn?.status ?? .invalid
        if status == .connected {
            attempting = false
            // the tunnel is back: an error from the drop is over
            if errorFromDrop {
                error = nil
                errorAction = nil
                errorFromDrop = false
            }
        }
        // Every drop keeps its reason; one the owner didn't ask for is shown.
        if status == .disconnected, previous != .disconnected, previous != .invalid, let conn {
            wentOff(conn)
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
        }
        if status == .connected || status == .reasserting {
            startHealthChecks()
        } else {
            healthTask?.cancel()
            healthTask = nil
            health = nil
            notReachingExit = false
        }
        if status == .disconnected {
            Task { await applyConfigIfIdle() }
            // a connection made by hand is over: trusted Wi-Fi turns
            // Kestrel off again
            if connectedByHand, !expectingDrop {
                connectedByHand = false
                if onDemand, pausedUntil == nil {
                    Task { await saveChange("put Connect automatically back") { self.applyOnDemand($0) } }
                }
            }
        }
    }

    private func wentOff(_ conn: NEVPNConnection) {
        let byOwner = stopping || expectingDrop
        let wasAttempt = attempting
        stopping = false
        attempting = false
        conn.fetchLastDisconnectError { [weak self] err in
            let err = err as NSError?
            Task { @MainActor in self?.recordDrop(err, byOwner: byOwner, wasAttempt: wasAttempt) }
        }
    }

    private func recordDrop(_ err: NSError?, byOwner: Bool, wasAttempt: Bool) {
        guard let err else {
            logDrop(byOwner ? "Turned off" : "Stopped by the system (Connect automatically, or another VPN)")
            return
        }
        let plain = PlainError.from(err)
        logDrop("\(plain.sentence) [\(plain.code)]")
        // a restart's own stop and retries are its business; anything else is shown
        guard !byOwner || wasAttempt else { return }
        error = plain.sentence
        errorAction = plain.action
        errorFromDrop = true
    }

    private func logDrop(_ reason: String) {
        drops = Array((drops + [Drop(at: Date(), reason: reason)]).suffix(12))
        defaults.set(try? JSONEncoder().encode(drops), forKey: "drops")
    }

    /// Asks Cloudflare which address we appear from: the exit's, if all is well.
    func checkAddress() async {
        guard !checkingAddress, let url = URL(string: "https://1.1.1.1/cdn-cgi/trace") else { return }
        checkingAddress = true
        defer { checkingAddress = false }
        for _ in 0..<3 {
            if let (data, _) = try? await URLSession.shared.data(from: url),
               let text = String(data: data, encoding: .utf8),
               let line = text.split(separator: "\n").first(where: { $0.hasPrefix("ip=") }) {
                guard isOn else { return }
                publicIP = String(line.dropFirst(3))
                return
            }
            try? await Task.sleep(nanoseconds: 1_500_000_000)
        }
    }

    // MARK: - Whether an exit answers

    /// While the tunnel is up, asks it every few seconds whether the engine
    /// has a session with an exit.
    private func startHealthChecks() {
        guard healthTask == nil else { return }
        healthTask = Task { [weak self] in
            while !Task.isCancelled {
                await self?.pollHealth()
                try? await Task.sleep(nanoseconds: 3_000_000_000)
            }
        }
    }

    private func pollHealth() async {
        guard let reply = await message("health"), var now = TunnelHealth(reply: reply) else { return }
        // a tunnel from an older build says no "since": count from when it was first seen down
        if !now.connected, now.downSince == nil { now.downSince = health?.downSince ?? Date() }
        if now != health { health = now }
        let stuck = (status == .connected || status == .reasserting) && now.notReaching()
        if stuck != notReachingExit { notReachingExit = stuck }
        // the address check failed while no exit answered: look again
        if now.connected, isOn, publicIP == nil { Task { await checkAddress() } }
        // after a wake or a network change an engine that can't dial again
        // by itself gets a fresh tunnel instead (once per change)
        if now.needsRestartAfterReset(), let at = now.resetAt, at != restartedForReset {
            restartedForReset = at
            NSLog("Kestrel: no exit since the network changed and the engine can't redial; restarting the tunnel")
            // its own task: the restart's stop ends the health checks
            Task { await self.restartTunnel() }
        }
    }

    private var restartedForReset: Date?

    /// Why no exit answers: the engine's reason when it gives one.
    var troubleReason: String {
        if let reason = health?.reason { return reason }
        if let last = lastExitError, Date().timeIntervalSince(last.at) < 120 { return last.text }
        let which = exitChoice.map { "\($0) doesn't answer" }
            ?? (exits.count > 1 ? "Neither exit answers" : "The exit doesn't answer")
        return "\(which). The exit may be down, this network may block it, or this device's key may have been revoked."
    }

    /// Try Again while no exit answers: the engine dials again at once (an
    /// engine without that restarts with the tunnel).
    func retryExit() async {
        guard let reply = await message("reset") else {
            await restartTunnel()
            return
        }
        if reply["reset_accepted"] as? Bool == true {
            try? await Task.sleep(nanoseconds: 2_000_000_000)
            await pollHealth()
        } else {
            await restartTunnel()
        }
    }

    /// The fix behind an error's button.
    func fix(_ action: FixAction) async {
        switch action {
        case .restore:
            await rebuildIfMissing(ownerAsked: true)
        case .tryAgain:
            if manager == nil { await rebuildIfMissing(ownerAsked: true) }
            if tunnelActive { await restartTunnel() } else { await connect() }
        case .scanNewCode, .allowExtension:
            // the views open the scanner or System Settings
            break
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
        guard isOn, let reply = await message("exit:\(request)") else { return }
        if let json = reply["exit"] as? [String: Any], let report = ExitReport(json: json) {
            self.report = report
            lastExitError = nil
            await learnExits(report.exits)
        } else if request == "status", let err = reply["error"] as? String {
            lastExitError = (err, Date())
        }
    }

    // MARK: - Exits

    /// The engine config for this device with its exits and choice.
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
            guard !installing, !expectingDrop else { return }
        }
        let connection = manager?.connection.status ?? .invalid
        guard !forgetting, connection == .disconnected || connection == .invalid, let key = device,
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
        // by the connection's own status: the published one can lag a change
        let wasOn = tunnelActive
        savingForRestart = wasOn
        defer { savingForRestart = false }
        // a failed save leaves the tunnel as it is (its error stays shown):
        // reconnecting would only restart the old settings
        guard await install(key, raw: raw) else { return }
        if wasOn { await restartTunnel() }
    }

    /// Stops the tunnel and starts it again, so new settings or a new key
    /// take effect. Waits for the old tunnel to be really off first, and
    /// tries the start again if it fails at once.
    func restartTunnel() async {
        guard let m = manager, !restarting else { return }
        restarting = true
        defer { restarting = false }
        if errorFromDrop || errorAction == .tryAgain {
            error = nil
            errorAction = nil
        }
        let began = Date()
        if await Reconnector.restart(SystemConnection(m.connection), keepGoing: { [weak self] in
            !(self?.ownerStopped(since: began) ?? true)
        }) { return }
        // turned off meanwhile: that is no failure
        if ownerStopped(since: began) { return }
        let err = await lastDisconnectError(m.connection)
        let plain = err.map(PlainError.from)
        error = plain?.sentence ?? "Kestrel couldn't connect again."
        errorAction = plain?.action ?? .tryAgain
        errorFromDrop = true
    }

    /// Starts the tunnel if it is off (an update replaced the tunnel's
    /// extension, which takes its connection down). Answers whether it is up.
    @discardableResult
    func ensureUp() async -> Bool {
        guard let m = manager else { return false }
        let began = Date()
        return await Reconnector.ensureUp(SystemConnection(m.connection), keepGoing: { [weak self] in
            !(self?.ownerStopped(since: began) ?? true)
        })
    }

    private func lastDisconnectError(_ conn: NEVPNConnection) async -> NSError? {
        await withCheckedContinuation { cont in
            conn.fetchLastDisconnectError { cont.resume(returning: $0 as NSError?) }
        }
    }

    /// The exit in use, as the exit says, or the only one there is.
    var exitName: String {
        if let city = report?.exitCity, !city.isEmpty { return city }
        if let choice = exitChoice { return choice }
        return exits.count > 1 ? "Automatic" : "Frankfurt"
    }

    private func message(_ text: String) async -> [String: Any]? {
        guard let session = manager?.connection as? NETunnelProviderSession,
              status == .connected || status == .reasserting else { return nil }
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

    /// The engine's own view (state and recent log lines), from the running
    /// tunnel, and why the tunnel last went off.
    func engineReport() async -> String {
        var text: String
        if status == .connected || status == .reasserting, let obj = await message("report") {
            let logs = (obj["logs"] as? [String] ?? []).joined(separator: "\n")
            text = "Engine: \(obj["state"] ?? "?")"
            if notReachingExit { text += "\nNot reaching any exit: \(troubleReason)" }
            if let reset = obj["last_reset"] as? String { text += "\nLast reset: \(reset)" }
            text += "\n\n\(logs)"
        } else {
            text = error ?? "Not connected. Last status: \(status.rawValue)."
        }
        if !drops.isEmpty {
            text += "\n\nWhy it went off (newest first):\n" + drops.reversed().map {
                "\($0.at.formatted(date: .abbreviated, time: .standard))  \($0.reason)"
            }.joined(separator: "\n")
        }
        return text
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
    /// address learnt for an exit the code doesn't give one for. A new code
    /// scanned while connected reconnects, so its key is the one in use.
    func setUp(_ key: DeviceKey, raw: String) async {
        if let x = key.x {
            exits = Self.exits(fromCode: x, keeping: exits)
            defaults.set(try? JSONEncoder().encode(exits), forKey: "exits")
        }
        let wasOn = tunnelActive
        let before = (manager?.protocolConfiguration as? NETunnelProviderProtocol)?.providerConfiguration
        savingForRestart = wasOn
        defer { savingForRestart = false }
        guard await install(key, raw: raw) else { return }
        setupsSaved += 1
        let changed = before?["key"] as? String != raw
            || !DeviceKey.sameConfig(before?["config"] as? String, config(for: key))
        if wasOn && changed { await restartTunnel() }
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
        if exits.isEmpty, let x = key.x { exits = x }
        let saved = await persist("save Kestrel's VPN settings", create: true) { m in
            let proto = NETunnelProviderProtocol()
            proto.providerBundleIdentifier = "dev.mandip.kestrel.tunnel"
            proto.serverAddress = key.endpoint
            proto.providerConfiguration = ["config": self.config(for: key), "key": raw]
            proto.disconnectOnSleep = false
            m.protocolConfiguration = proto
            m.localizedDescription = "Kestrel"
            m.isEnabled = true
            // a configuration made anew (a rebuild) gets Connect automatically back
            if self.onDemand, (m.onDemandRules ?? []).isEmpty { self.applyOnDemand(m) }
        }
        guard saved else { return false }
        // a Remove the system couldn't finish is superseded by this setup
        removalPending = false
        defaults.set(true, forKey: "configured")
        defaults.removeObject(forKey: "rebuildDeclined")
        if !settingsUnreadable {
            reloadTask?.cancel()
            reloadTask = nil
        }
        device = key
        error = nil
        errorAction = nil
        settingsUnreadable = false
        backUp(raw)
        refreshStatus()
        return true
    }

    /// Saves a change to the existing configuration (see `persist`).
    @discardableResult
    private func saveChange(_ what: String, _ apply: @escaping (NETunnelProviderManager) -> Void) async -> Bool {
        guard manager != nil else {
            // nothing set up: nothing to change
            if device == nil { return true }
            error = "Couldn't \(what): Kestrel's VPN settings couldn't be read. Try again in a moment."
            errorAction = nil
            return false
        }
        return await persist(what, create: false, apply)
    }

    /// Saves the VPN configuration with `apply`'s changes, one save at a time.
    /// The first try uses the configuration this app last read. macOS refuses
    /// that copy if anything else saved since ("configuration is stale"):
    /// read it again and try once more. A configuration that can't be read is
    /// never replaced by a new one, which would leave two Kestrel VPNs behind;
    /// `create` makes one only when the system says there is none. A failure
    /// is reported in `error`, starting with "Couldn't <what>".
    private func persist(_ what: String, create: Bool, _ apply: @escaping (NETunnelProviderManager) -> Void) async -> Bool {
        let started = generation
        guard await waitForInstall() else {
            error = "Kestrel is still saving its VPN settings. Try again in a moment."
            errorAction = nil
            return false
        }
        // removed while this waited: don't bring it back
        guard started == generation else { return false }
        installing = true
        saves += 1
        defer {
            installing = false
            saves += 1
        }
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
                    guard create else {
                        error = "Couldn't \(what): Kestrel's VPN settings are missing."
                        errorAction = .tryAgain
                        return false
                    }
                    m = NETunnelProviderManager()
                    saved = false
                case .unreadable(let why):
                    lastFailedSave = Date()
                    error = "Couldn't \(what): the system couldn't read Kestrel's VPN settings (\(why))."
                    errorAction = nil
                    return false
                }
            }
            apply(m)
            do {
                try await m.saveToPreferences()
                try await m.loadFromPreferences()
                // removed while this saved: the removal (waiting for this
                // save) takes the configuration away; don't show it as set up
                guard started == generation else { return false }
                manager = m
                lastFailedSave = nil
                observe()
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
                let plain = PlainError.from(error as NSError)
                self.error = "Couldn't \(what): \(plain.sentence)"
                lastSaveError = error as NSError
                errorAction = nil
                NSLog("Kestrel: couldn't \(what): \(plain.code)")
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

    /// Connects, or turns Kestrel off (pausing Connect automatically).
    func toggle() async {
        if manager == nil, device != nil { await rebuildIfMissing(ownerAsked: true) }
        guard let m = manager else { return }
        let now = m.connection.status
        if now.isActive || now == .disconnecting {
            await disconnect()
        } else {
            await connect()
        }
    }

    /// Connects by hand. Ends a pause of Connect automatically, and keeps
    /// trusted Wi-Fi from taking the connection down while it lasts.
    func connect() async {
        guard manager != nil else { return }
        // turning off during any of the waits below wins
        let began = Date()
        error = nil
        errorAction = nil
        errorFromDrop = false
        stopping = false
        // a new exit list or choice waiting for the tunnel to be off; the
        // save may replace the manager (a stale copy is read again). If it
        // fails, the tunnel still starts, on the saved settings, and the
        // error says the change didn't take.
        await applyConfigIfIdle(userAsked: true)
        guard let current = manager else { return }
        if pausedUntil != nil { setPause(nil) }
        // on trusted Wi-Fi the system would take a connection made by hand down
        let trustedHere = onDemand ? await onTrustedWiFi() : false
        let byHand = onDemand && trustedHere != false
        let rulesWrong = onDemand && (!current.isOnDemandEnabled || OnDemand.byHand(current.onDemandRules) != byHand)
        if !current.isEnabled || rulesWrong {
            connectedByHand = byHand
            let saved = await saveChange("connect") { m in
                m.isEnabled = true
                if self.onDemand { self.applyOnDemand(m) }
            }
            if !saved, manager?.isEnabled != true { return }
        }
        guard let m = manager else { return }
        // turning Connect automatically back on may have started it already
        if m.connection.status.isActive { return }
        // a start that reaches the previous tunnel as it leaves (off and on
        // again quickly) fails at once: try again rather than give up
        if ownerStopped(since: began) { return }
        restarting = true
        let up = await Reconnector.ensureUp(SystemConnection(m.connection), keepGoing: { [weak self] in
            !(self?.ownerStopped(since: began) ?? true)
        })
        restarting = false
        guard !up, !ownerStopped(since: began) else { return }
        let plain = await lastDisconnectError(m.connection).map(PlainError.from)
        error = plain?.sentence ?? "Kestrel couldn't connect."
        errorAction = plain?.action ?? .tryAgain
        errorFromDrop = true
    }

    /// Turns Kestrel off. With Connect automatically on, that pauses it until
    /// the owner connects again (the system would reconnect at once otherwise).
    func disconnect() async {
        guard let m = manager else { return }
        // first, so a start or restart under way stops trying at once
        ownerStoppedAt = Date()
        if onDemand, pausedUntil == nil {
            if await onTrustedWiFi() == true {
                // on trusted Wi-Fi the usual rules keep it off here, and
                // bring it back once the owner is somewhere else
                connectedByHand = false
                await saveChange("turn Kestrel off") { self.applyOnDemand($0) }
            } else {
                await pause(until: OnDemand.untilConnect)
            }
        }
        stopping = true
        m.connection.stopVPNTunnel()
    }

    /// When the owner last turned Kestrel off.
    private(set) var ownerStoppedAt: Date?

    /// The owner turned Kestrel off (or removed it) after `date`: a start
    /// or restart under way stops trying.
    func ownerStopped(since date: Date) -> Bool {
        (ownerStoppedAt ?? .distantPast) >= date
    }

    // MARK: - Connect automatically, except on trusted Wi-Fi

    /// The rules for this device's trusted Wi-Fi (see `OnDemand.rules`).
    static func onDemandRules(trusted: [String]) -> [NEOnDemandRule] {
        OnDemand.rules(trusted: trusted, connectedByHand: false)
    }

    /// Writes Connect automatically's state into a configuration about to be saved.
    private func applyOnDemand(_ m: NETunnelProviderManager) {
        m.onDemandRules = onDemand ? OnDemand.rules(trusted: trustedNetworks, connectedByHand: connectedByHand) : []
        m.isOnDemandEnabled = onDemand && pausedUntil == nil
    }

    func setOnDemand(_ on: Bool) async {
        guard manager != nil else { return }
        let was = (onDemand, pausedUntil, connectedByHand)
        let trustedHere = on && tunnelActive ? await onTrustedWiFi() : false
        onDemand = on
        setPause(nil)
        // turned on while connected: leave trusted Wi-Fi alone until it next goes off
        connectedByHand = on && tunnelActive && trustedHere != false
        if await saveChange("change Connect automatically", { self.applyOnDemand($0) }) {
            defaults.set(on, forKey: "onDemandWanted")
        } else {
            (onDemand, pausedUntil, connectedByHand) = was
            setPause(was.1)
        }
    }

    /// Pauses Connect automatically until `until` (`OnDemand.untilConnect`:
    /// until the owner connects again). It comes back by itself.
    func pause(until: Date) async {
        guard onDemand else { return }
        setPause(until)
        // the system's own switch is what keeps it off meanwhile
        if manager?.isOnDemandEnabled == true {
            await saveChange("pause Connect automatically") { $0.isOnDemandEnabled = false }
        }
    }

    /// Pauses for a while from now (the panel's 15 minutes or an hour).
    func pause(for seconds: TimeInterval) async {
        await pause(until: Date().addingTimeInterval(seconds))
    }

    /// Ends a pause: Connect automatically is on again.
    func resumeAutomatic() async {
        guard pausedUntil != nil else { return }
        setPause(nil)
        guard onDemand else { return }
        connectedByHand = connectedByHand && tunnelActive
        await saveChange("turn Connect automatically back on") { self.applyOnDemand($0) }
    }

    /// Sets the pause, keeps it across launches, and arranges its end.
    private func setPause(_ until: Date?) {
        pausedUntil = until
        if let until {
            defaults.set(until.timeIntervalSince1970, forKey: "autoPausedUntil")
        } else {
            defaults.removeObject(forKey: "autoPausedUntil")
        }
        pauseTask?.cancel()
        pauseTask = nil
        guard let until, until != OnDemand.untilConnect else { return }
        pauseTask = Task { [weak self] in
            // the continuous clock counts the time the device sleeps
            let wait = max(0, until.timeIntervalSinceNow)
            try? await Task.sleep(until: .now + .milliseconds(Int(wait * 1000)), clock: .continuous)
            guard !Task.isCancelled, let self, self.pausedUntil == until else { return }
            await self.resumeAutomatic()
        }
    }

    /// A timed pause that is over comes to an end (after sleep, or when the
    /// iPhone app comes back: it may not have run when the time came).
    func checkPause() {
        Task { await resumeIfPauseOver() }
    }

    func resumeIfPauseOver() async {
        guard let until = pausedUntil, until != OnDemand.untilConnect, until <= Date() else { return }
        await resumeAutomatic()
    }

    /// The app came to the front (iPhone) or the Mac woke.
    func appBecameActive() {
        guard !isSample else { return }
        checkPause()
        if status == .connected || status == .reasserting { Task { await pollHealth() } }
        Task { await networkMayHaveChanged() }
        if loaded { configurationChanged() }
    }

    /// Off trusted Wi-Fi, a connection made by hand needs no shelter from
    /// the trusted-Wi-Fi rule any more: put the usual rules back, so coming
    /// home turns Kestrel off as it should.
    func networkMayHaveChanged() async {
        guard connectedByHand, onDemand, pausedUntil == nil,
              await onTrustedWiFi() == false else { return }
        connectedByHand = false
        await saveChange("put Connect automatically back") { self.applyOnDemand($0) }
    }

    func setTrusted(_ networks: [String]) async {
        var seen = Set<String>()
        trustedNetworks = networks
            .map { $0.trimmingCharacters(in: .whitespaces) }
            .filter { !$0.isEmpty && seen.insert($0).inserted }
        defaults.set(trustedNetworks, forKey: "trustedNetworks")
        if trustedNetworks.isEmpty { connectedByHand = false }
        if onDemand { await saveChange("save your trusted Wi-Fi") { self.applyOnDemand($0) } }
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

    // MARK: - Updates (Mac)

    /// Before the app quits to update: whether the tunnel was up, so the new
    /// build can bring it back if the update takes it down.
    func rememberStateForRelaunch() {
        if tunnelActive {
            defaults.set(Date().timeIntervalSince1970, forKey: "upBeforeRelaunch")
        } else {
            defaults.removeObject(forKey: "upBeforeRelaunch")
        }
    }

    /// Whether the tunnel was up just before an update relaunched the app
    /// (within the last 10 minutes); asking clears it.
    func takeUpBeforeRelaunch() -> Bool {
        defer { defaults.removeObject(forKey: "upBeforeRelaunch") }
        guard let at = defaults.object(forKey: "upBeforeRelaunch") as? Double else { return false }
        return Date().timeIntervalSince1970 - at < 600
    }

    enum SampleState: String { case welcome, off, connected, notReaching, paused }

    /// Fills the model with labelled sample data instead of the real VPN
    /// (screenshots and previews only; the app does this when launched with
    /// -KestrelSample <state>).
    /// Showing sample data: nothing reads or changes the real VPN.
    private(set) var isSample = false

    func applySample(_ state: SampleState) {
        isSample = true
        loaded = true
        keyStore = MemoryStore()
        device = state == .welcome ? nil : Sample.device
        trustedNetworks = ["Home 5G", "Studio"]
        onDemand = true
        switch state {
        case .connected:
            status = .connected
            connectedSince = Calendar.current.date(bySettingHour: 9, minute: 41, second: 0, of: Date())
            publicIP = "203.0.113.7"
            report = Sample.report
            exits = Sample.exits
        case .notReaching:
            status = .reasserting
            exits = Sample.exits
            exitChoice = "Frankfurt"
            health = TunnelHealth(connected: false, downSince: Date().addingTimeInterval(-40))
            notReachingExit = true
        case .paused:
            status = .disconnected
            pausedUntil = Calendar.current.date(bySettingHour: 10, minute: 42, second: 0, of: Date())
        case .welcome, .off:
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

    /// Removes the key: the VPN configuration and the Keychain copy.
    func forget() async {
        // Before the first await: a save, a rebuild or a re-read under way
        // must find no device to save and no copy to rebuild it from, and a
        // start under way stops trying.
        forgetting = true
        defer { forgetting = false }
        generation += 1
        device = nil
        keyStore.delete()
        configTask?.cancel()
        reloadTask?.cancel()
        reloadTask = nil
        // the app no longer waits on the old settings: it is not set up
        settingsUnreadable = false
        ownerStoppedAt = Date()
        // a save in flight finishes first, so the removal comes after it
        _ = await waitForInstall()
        // a rebuild that saved meanwhile left its configuration unadopted: find it
        var m = manager
        var removed = true
        if m == nil {
            switch await readSaved() {
            case .manager(let found): m = found
            case .none: break
            case .unreadable: removed = false
            }
        }
        if let m {
            stopping = true
            m.connection.stopVPNTunnel()
            do {
                try await m.removeFromPreferences()
            } catch {
                removed = false
            }
        }
        keyStore.delete()
        device = nil
        manager = nil
        report = nil
        onDemand = false
        setPause(nil)
        connectedByHand = false
        exits = []
        exitChoice = nil
        link = nil
        settingsUnreadable = false
        defaults.removeObject(forKey: "rebuildDeclined")
        defaults.removeObject(forKey: "configured")
        // the configuration (holding the key) is still in the system: say
        // so, and remove it at the next read instead of taking the key back
        removalPending = !removed
        error = removed ? nil : "Kestrel couldn't remove its VPN settings yet. It tries again by itself, or remove Kestrel in the system's VPN settings."
        errorAction = nil
        if !removed { scheduleReload() }
        defaults.removeObject(forKey: "exits")
        defaults.removeObject(forKey: "exitChoice")
        defaults.removeObject(forKey: "link")
        defaults.removeObject(forKey: "onDemandWanted")
        refreshStatus()
    }
}
