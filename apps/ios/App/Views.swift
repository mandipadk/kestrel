import NetworkExtension
import SwiftUI
import UIKit

// MARK: - Welcome

struct WelcomeView: View {
    @EnvironmentObject var model: TunnelModel
    @State private var scanning = false
    @State private var message: String?

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            Wordmark()
                .padding(.top, 8)
            Spacer()
            Text("Your own way out,\nthrough your own servers.")
                .font(.geist(34, .semibold))
                .tracking(-1.0)
                .lineSpacing(2)
            Text("Kestrel only lets in devices you've added. Open the Kestrel page on your Mac, add this iPhone, and scan the code it shows.")
                .font(.geist(16))
                .foregroundStyle(Ink.muted)
                .padding(.top, 16)
            Spacer()
            if let message = message ?? model.error {
                Text(message)
                    .font(.geist(14))
                    .foregroundStyle(Ink.danger)
                    .padding(.bottom, 16)
            }
            PrimaryButton(title: "Add this iPhone", systemImage: "qrcode.viewfinder") { scanning = true }
            Button {
                Task { await use(UIPasteboard.general.string ?? "") }
            } label: {
                Text("Paste a setup code instead")
                    .font(.geist(15, .medium))
                    .foregroundStyle(Ink.muted)
                    .frame(maxWidth: .infinity, minHeight: 48)
            }
            .padding(.top, 8)
        }
        .padding(.horizontal, 24)
        .padding(.bottom, 16)
        .sheet(isPresented: $scanning) {
            ScannerSheet { code in
                scanning = false
                Task { await use(code) }
            }
        }
    }

    private func use(_ code: String) async {
        let key: DeviceKey
        switch DeviceKey.decode(code) {
        case .success(let k): key = k
        case .failure(let problem):
            message = problem.message
            return
        }
        message = nil
        await model.setUp(key, raw: code)
        if let err = model.error { message = err }
    }
}

// MARK: - Home

struct HomeView: View {
    @EnvironmentObject var model: TunnelModel
    @State private var showSettings = ProcessInfo.processInfo.arguments.contains("-KestrelShowSettings")
    @State private var showBlocked = ProcessInfo.processInfo.arguments.contains("-KestrelShowBlocked")
    @State private var scanning = false

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            HStack {
                Wordmark()
                Spacer()
                Button { showSettings = true } label: {
                    Image(systemName: "slider.horizontal.3")
                        .font(.system(size: 17, weight: .regular))
                        .foregroundStyle(Ink.muted)
                        .frame(width: 44, height: 44)
                }
                .accessibilityLabel("Settings")
            }
            .padding(.top, 8)

            ScrollView(showsIndicators: false) {
                VStack(alignment: .leading, spacing: 0) {
                    HStack(spacing: 12) {
                        StatusDot(state: model.dotState)
                        Text(model.statusWord)
                            .font(.geist(40, .semibold))
                            .tracking(-1.4)
                            .contentTransition(.opacity)
                    }
                    .animation(.easeOut(duration: 0.2), value: model.statusWord)
                    Text(model.statusLine)
                        .font(.geist(16))
                        .foregroundStyle(Ink.muted)
                        .padding(.top, 8)

                    if model.notReachingExit {
                        HomeCard(title: "Kestrel keeps trying", detail: model.troubleReason, actions: troubleActions)
                            .padding(.top, 24)
                            .transition(.opacity)
                    }
                    if model.autoPaused, let until = model.pausedUntil {
                        HomeCard(title: "Automatic is paused", detail: OnDemand.pauseDetail(until: until),
                                 actions: pauseActions(until))
                            .padding(.top, 24)
                            .transition(.opacity)
                    }

                    VStack(spacing: 0) {
                        FactRow(label: "Seen as", value: model.publicIP ?? (model.isOn ? "checking…" : model.isBusy ? "nothing gets through yet" : "your own address"), mono: model.publicIP != nil)
                        FactRow(label: "Exit", value: model.exitDescription, mono: false)
                        FactRow(label: "Link", value: model.linkDescription, mono: false)
                    }
                    .padding(.top, 32)

                    ShieldPanel(shield: model.report?.shield, connected: model.isOn, waiting: model.isBusy) { paused in
                        Task { await model.setShieldPaused(paused) }
                    }
                    .padding(.top, 24)
                    .overlay(alignment: .top) { Rectangle().fill(Ink.line).frame(height: 1) }
                    .padding(.top, 8)

                    if let shield = model.report?.shield, shield.on, model.isOn {
                        Button { showBlocked = true } label: {
                            HStack {
                                Text("Just blocked").font(.geist(16, .medium))
                                Spacer()
                                if !shield.recent.isEmpty {
                                    Text(shield.recent.count.formatted()).font(.geistMono(14)).foregroundStyle(Ink.muted)
                                }
                                Image(systemName: "chevron.right").foregroundStyle(Ink.faint)
                            }
                            .foregroundStyle(Ink.ink)
                            .frame(minHeight: 52)
                            .contentShape(Rectangle())
                        }
                        .buttonStyle(.plain)
                        .overlay(alignment: .top) { Rectangle().fill(Ink.line).frame(height: 1) }
                        .padding(.top, 16)
                    }
                }
                .padding(.top, 40)
                .padding(.bottom, 24)
            }
            .refreshable { await model.refreshReport() }

            if let err = model.error {
                HStack(alignment: .firstTextBaseline, spacing: 12) {
                    Text(err).font(.geist(14)).foregroundStyle(Ink.danger)
                        .fixedSize(horizontal: false, vertical: true)
                    if let action = model.errorAction {
                        Spacer(minLength: 0)
                        Button(action.phoneTitle) { fix(action) }
                            .font(.geist(15, .medium)).foregroundStyle(Ink.accent)
                            .frame(minHeight: 44)
                    }
                }
                .padding(.bottom, 12)
            }
            PrimaryButton(title: model.isOn || model.isBusy ? "Disconnect" : "Connect",
                          systemImage: model.isOn || model.isBusy ? "stop.fill" : "power",
                          inverted: model.isOn || model.isBusy) {
                UIImpactFeedbackGenerator(style: .medium).impactOccurred()
                Task { await model.toggle() }
            }
        }
        .padding(.horizontal, 24)
        .padding(.bottom, 16)
        .sheet(isPresented: $showSettings) { SettingsSheet().presentationDetents([.large]) }
        .sheet(isPresented: $showBlocked) { JustBlockedSheet().presentationDetents([.medium, .large]) }
        .sheet(isPresented: $scanning) {
            ScannerSheet { code in
                scanning = false
                guard let key = DeviceKey.parse(code) else {
                    model.error = DeviceKey.decode(code).failureMessage
                    model.errorAction = nil
                    return
                }
                Task { await model.setUp(key, raw: code) }
            }
        }
        .animation(.easeOut(duration: 0.2), value: model.notReachingExit)
        .animation(.easeOut(duration: 0.2), value: model.autoPaused)
    }

    private func fix(_ action: FixAction) {
        UIImpactFeedbackGenerator(style: .light).impactOccurred()
        switch action {
        case .scanNewCode: scanning = true
        case .tryAgain, .allowExtension, .restore: Task { await model.fix(action) }
        }
    }

    private var troubleActions: [HomeCard.Action] {
        var list = [HomeCard.Action("Try again") { Task { await model.retryExit() } },
                    HomeCard.Action("Disconnect") { Task { await model.disconnect() } }]
        if model.exitChoice != nil, model.exits.count > 1 {
            list.append(HomeCard.Action("Use automatic exit") { Task { await model.setExitChoice(nil) } })
        }
        list.append(HomeCard.Action("Scan new code") { scanning = true })
        return list
    }

    private func pauseActions(_ until: Date) -> [HomeCard.Action] {
        var list = [HomeCard.Action("Resume now") { Task { await model.resumeAutomatic() } }]
        if until == OnDemand.untilConnect {
            list.append(HomeCard.Action("Resume in 15 min") { Task { await model.pause(for: 15 * 60) } })
            list.append(HomeCard.Action("Resume in 1 hour") { Task { await model.pause(for: 60 * 60) } })
        }
        return list
    }
}

/// Something to act on under the status: a title, why, and text buttons in
/// the accent, two to a row, set off by a hairline like the rows below.
struct HomeCard: View {
    struct Action: Identifiable {
        let title: String
        let run: () -> Void
        var id: String { title }
        init(_ title: String, run: @escaping () -> Void) {
            self.title = title
            self.run = run
        }
    }

    let title: String
    let detail: String
    let actions: [Action]

    var body: some View {
        VStack(alignment: .leading, spacing: 4) {
            Text(title).font(.geist(16, .medium))
            Text(detail).font(.geist(14)).foregroundStyle(Ink.muted)
                .fixedSize(horizontal: false, vertical: true)
            VStack(alignment: .leading, spacing: 0) {
                ForEach(Array(stride(from: 0, to: actions.count, by: 2)), id: \.self) { i in
                    HStack(spacing: 24) {
                        ForEach(actions[i..<min(i + 2, actions.count)]) { action in
                            Button {
                                UIImpactFeedbackGenerator(style: .light).impactOccurred()
                                action.run()
                            } label: {
                                Text(action.title).font(.geist(15, .medium)).foregroundStyle(Ink.accent)
                                    .frame(minHeight: 44)
                            }
                            .buttonStyle(.plain)
                        }
                    }
                }
            }
            .padding(.top, 4)
        }
        .frame(maxWidth: .infinity, alignment: .leading)
        .padding(.top, 16)
        .overlay(alignment: .top) { Rectangle().fill(Ink.line).frame(height: 1) }
    }
}

extension FixAction {
    /// The iPhone app's sentence-case button titles.
    var phoneTitle: String {
        switch self {
        case .tryAgain: return "Try again"
        case .scanNewCode: return "Scan new code"
        case .allowExtension: return "Try again"
        case .restore: return "Restore"
        }
    }
}

// MARK: - Just blocked

/// What Shield just stopped for this iPhone, newest first: when an app or site
/// breaks, allow what it needed here or on every device.
struct JustBlockedSheet: View {
    @EnvironmentObject var model: TunnelModel

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 0) {
                Text("Just blocked").font(.geist(22, .semibold)).tracking(-0.6)
                Text("If something just broke, what it needed is usually near the top.")
                    .font(.geist(14)).foregroundStyle(Ink.muted).padding(.top, 4).padding(.bottom, 16)
                if recent.isEmpty {
                    Text("Nothing blocked since the exit last started.")
                        .font(.geist(15)).foregroundStyle(Ink.muted)
                        .frame(minHeight: 52, alignment: .leading)
                }
                ForEach(recent, id: \.domain) { item in
                    HStack(spacing: 12) {
                        VStack(alignment: .leading, spacing: 2) {
                            Text(item.domain).font(.geistMono(14)).lineLimit(1).truncationMode(.middle)
                            Text(detail(item)).font(.geist(13)).foregroundStyle(Ink.muted)
                        }
                        Spacer()
                        Menu {
                            Button("On this iPhone") { allow(item.domain, everywhere: false) }
                            Button("On all my devices") { allow(item.domain, everywhere: true) }
                        } label: {
                            Text("Allow").font(.geist(15, .medium)).foregroundStyle(Ink.accent)
                                .frame(minWidth: 64, minHeight: 44)
                        }
                    }
                    .frame(minHeight: 60)
                    .overlay(alignment: .top) { Rectangle().fill(Ink.line).frame(height: 1) }
                    .transition(.opacity.combined(with: .move(edge: .trailing)))
                }
                if !allowed.isEmpty {
                    Text("Allowed").font(.geist(16, .medium)).padding(.top, 32).padding(.bottom, 8)
                    ForEach(allowed, id: \.self) { entry in
                        HStack(spacing: 12) {
                            VStack(alignment: .leading, spacing: 2) {
                                Text(entry.domain).font(.geistMono(14)).lineLimit(1).truncationMode(.middle)
                                Text(entry.everywhere ? "On all devices" : "On this iPhone").font(.geist(13)).foregroundStyle(Ink.muted)
                            }
                            Spacer()
                            Button("Block again") {
                                UIImpactFeedbackGenerator(style: .light).impactOccurred()
                                Task { await model.unallow(entry.domain) }
                            }
                            .font(.geist(15, .medium)).foregroundStyle(Ink.muted)
                            .frame(minHeight: 44)
                        }
                        .frame(minHeight: 60)
                        .overlay(alignment: .top) { Rectangle().fill(Ink.line).frame(height: 1) }
                    }
                }
            }
            .padding(24)
            .animation(.easeOut(duration: 0.25), value: recent)
        }
        .refreshable { await model.refreshReport() }
        .background(Ink.raise.ignoresSafeArea())
        .foregroundStyle(Ink.ink)
        .task {
            while !Task.isCancelled {
                await model.refreshReport()
                try? await Task.sleep(nanoseconds: 5_000_000_000)
            }
        }
    }

    private struct Allowed: Hashable {
        let domain: String
        let everywhere: Bool
    }

    private var recent: [ExitReport.Blocked] { model.report?.shield.recent ?? [] }

    private var allowed: [Allowed] {
        let shield = model.report?.shield
        return (shield?.allowed ?? []).map { Allowed(domain: $0, everywhere: false) }
            + (shield?.allowedEverywhere ?? []).map { Allowed(domain: $0, everywhere: true) }
    }

    private func allow(_ domain: String, everywhere: Bool) {
        UIImpactFeedbackGenerator(style: .light).impactOccurred()
        Task { await model.allow(domain, everywhere: everywhere) }
    }

    private func detail(_ item: ExitReport.Blocked) -> String {
        let when = item.last.formatted(.relative(presentation: .named))
        return item.count > 1 ? "\(item.count) times, last \(when)" : when
    }
}

// MARK: - Settings

struct SettingsSheet: View {
    @EnvironmentObject var model: TunnelModel
    @Environment(\.dismiss) var dismiss
    @State private var confirmForget = false
    @State private var report = ""
    @State private var showReport = false
    @State private var newNetwork = ""

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 0) {
                Text("Settings").font(.geist(22, .semibold)).tracking(-0.6).padding(.bottom, 24)

                Toggle(isOn: Binding(get: { model.onDemand }, set: { v in Task { await model.setOnDemand(v) } })) {
                    VStack(alignment: .leading, spacing: 4) {
                        Text("Connect automatically").font(.geist(16, .medium))
                        Text(model.autoPaused ? OnDemand.pauseShort(until: model.pausedUntil ?? OnDemand.untilConnect)
                                              : "Kestrel comes on by itself on any network, except Wi-Fi you trust.")
                            .font(.geist(14)).foregroundStyle(Ink.muted)
                    }
                }
                .tint(Ink.accent)
                .padding(.vertical, 12)

                TrustedNetworks()
                    .padding(.bottom, 8)

                if model.exits.count > 1 {
                    ExitChoice()
                        .padding(.bottom, 8)
                }

                if model.showsDisguise {
                    Divider().overlay(Ink.line)
                    Toggle(isOn: Binding(get: { model.link == "disguised" },
                                         set: { v in Task { await model.setLink(v ? "disguised" : nil) } })) {
                        VStack(alignment: .leading, spacing: 4) {
                            Text("Always disguise").font(.geist(16, .medium))
                            Text(model.disguiseDetail)
                                .font(.geist(14)).foregroundStyle(Ink.muted)
                        }
                    }
                    .tint(Ink.accent)
                    .padding(.vertical, 12)
                }

                Divider().overlay(Ink.line)
                SettingsRow(icon: "waveform.path.ecg", title: "Connection details") {
                    Task {
                        report = await model.engineReport()
                        showReport = true
                    }
                }
                Divider().overlay(Ink.line)
                HStack {
                    Image(systemName: "iphone")
                    Text("This device").font(.geist(16, .medium))
                    Spacer()
                    Text(model.device?.name ?? "").font(.geistMono(14)).foregroundStyle(Ink.muted)
                }
                .frame(minHeight: 52)
                Divider().overlay(Ink.line)
                Button(role: .destructive) { confirmForget = true } label: {
                    HStack {
                        Image(systemName: "key.slash")
                        Text("Remove the key from this iPhone").font(.geist(16, .medium))
                        Spacer()
                    }
                    .foregroundStyle(Ink.danger)
                    .frame(minHeight: 52)
                }
                Text("Also removes its copy in the Keychain. To shut this iPhone out completely, revoke it on the Kestrel page too.")
                    .font(.geist(14)).foregroundStyle(Ink.muted)
            }
            .padding(24)
        }
        .background(Ink.raise.ignoresSafeArea())
        .sheet(isPresented: $showReport) { ReportSheet(report: report) }
        .confirmationDialog("Remove the key?", isPresented: $confirmForget, titleVisibility: .visible) {
            Button("Remove", role: .destructive) { Task { await model.forget(); dismiss() } }
        } message: {
            Text("You'll need a new setup code to connect again.")
        }
    }
}

/// The Wi-Fi networks where Kestrel stays off when connecting automatically.
struct TrustedNetworks: View {
    @EnvironmentObject var model: TunnelModel
    @State private var adding = false
    @State private var name = ""
    @FocusState private var focused: Bool

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            Text("Trusted Wi-Fi").font(.geist(13, .medium)).foregroundStyle(Ink.muted).padding(.top, 8)
            ForEach(model.trustedNetworks, id: \.self) { network in
                HStack {
                    Image(systemName: "wifi").foregroundStyle(Ink.muted)
                    Text(network).font(.geist(16))
                    Spacer()
                    Button {
                        Task { await model.setTrusted(model.trustedNetworks.filter { $0 != network }) }
                    } label: {
                        Image(systemName: "minus.circle").foregroundStyle(Ink.muted).frame(width: 44, height: 44)
                    }
                    .accessibilityLabel("Stop trusting \(network)")
                }
                .frame(minHeight: 48)
                .transition(.opacity)
            }
            if adding {
                HStack {
                    TextField("Network name", text: $name)
                        .font(.geist(16))
                        .textInputAutocapitalization(.never)
                        .autocorrectionDisabled()
                        .focused($focused)
                        .onSubmit(save)
                    Button("Add", action: save).font(.geist(15, .semibold)).foregroundStyle(Ink.accent)
                        .frame(minHeight: 44)
                }
                .frame(minHeight: 48)
            } else {
                Button {
                    Task {
                        name = await model.currentNetwork() ?? ""
                        adding = true
                        focused = true
                    }
                } label: {
                    HStack {
                        Image(systemName: "plus")
                        Text("Trust a Wi-Fi network").font(.geist(16, .medium))
                        Spacer()
                    }
                    .foregroundStyle(Ink.ink)
                    .frame(minHeight: 48)
                    .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
            }
        }
        .animation(.easeOut(duration: 0.2), value: model.trustedNetworks)
    }

    private func save() {
        let n = name
        adding = false
        name = ""
        Task { await model.setTrusted(model.trustedNetworks + [n]) }
    }
}

struct SettingsRow: View {
    let icon: String
    let title: String
    let action: () -> Void

    var body: some View {
        Button(action: action) {
            HStack {
                Image(systemName: icon)
                Text(title).font(.geist(16, .medium))
                Spacer()
                Image(systemName: "chevron.right").foregroundStyle(Ink.faint)
            }
            .foregroundStyle(Ink.ink)
            .frame(minHeight: 52)
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
    }
}

struct ReportSheet: View {
    let report: String

    var body: some View {
        VStack(alignment: .leading, spacing: 16) {
            HStack {
                Text("Connection details").font(.geist(22, .semibold)).tracking(-0.6)
                Spacer()
                Button {
                    UIPasteboard.general.string = report
                } label: {
                    Image(systemName: "doc.on.doc").frame(width: 44, height: 44)
                }
                .accessibilityLabel("Copy")
            }
            ScrollView {
                Text(report)
                    .font(.geistMono(12))
                    .foregroundStyle(Ink.muted)
                    .textSelection(.enabled)
                    .frame(maxWidth: .infinity, alignment: .leading)
            }
        }
        .padding(24)
        .background(Ink.raise.ignoresSafeArea())
        .foregroundStyle(Ink.ink)
    }
}

// MARK: - Exit choice

/// Automatic (the fastest exit, and the other if it stops answering), or one exit.
struct ExitChoice: View {
    @EnvironmentObject var model: TunnelModel

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            Divider().overlay(Ink.line)
            Text("Exit").font(.geist(16, .medium)).padding(.top, 16)
            Text("Automatic uses the fastest exit when Kestrel connects, and moves to the other if it stops answering.")
                .font(.geist(14)).foregroundStyle(Ink.muted).padding(.top, 4).padding(.bottom, 8)
            row(title: "Automatic", detail: nil, city: nil)
            ForEach(model.exits, id: \.self) { exit in
                row(title: exit.city, detail: exit.city == model.report?.exitCity && model.isOn ? "In use" : nil, city: exit.city)
            }
        }
    }

    private func row(title: String, detail: String?, city: String?) -> some View {
        Button {
            UISelectionFeedbackGenerator().selectionChanged()
            Task { await model.setExitChoice(city) }
        } label: {
            HStack {
                Text(title).font(.geist(16)).foregroundStyle(Ink.ink)
                if let detail { Text(detail).font(.geist(14)).foregroundStyle(Ink.muted) }
                Spacer()
                if model.exitChoice == city {
                    Image(systemName: "checkmark").font(.system(size: 15, weight: .semibold)).foregroundStyle(Ink.accent)
                }
            }
            .frame(minHeight: 48)
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .accessibilityAddTraits(model.exitChoice == city ? .isSelected : [])
    }
}
