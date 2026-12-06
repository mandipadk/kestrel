import BackgroundTasks
import SwiftUI

@main
struct KestrelApp: App {
    @StateObject private var model = TunnelModel.shared
    @Environment(\.scenePhase) private var phase

    var body: some Scene {
        WindowGroup {
            RootView()
                .environmentObject(model)
                .preferredColorScheme(.dark)
                .task {
                    if let sample = TunnelModel.launchSample {
                        model.applySample(sample)
                    } else {
                        await model.loadIfNeeded()
                    }
                }
                // a kestrel1: link opened from the Kestrel page sets this iPhone up
                .onOpenURL { url in
                    let code = url.absoluteString
                    guard let key = DeviceKey.parse(code) else {
                        model.error = DeviceKey.decode(code).failureMessage
                        return
                    }
                    Task { await model.setUp(key, raw: code) }
                }
                .onChange(of: phase) { phase in
                    if phase == .active {
                        model.appBecameActive()
                        Task { await model.refreshReport() }
                    }
                }
                // a timed pause of Connect automatically ends even if the
                // app isn't open then: iOS wakes it in the background
                .onChange(of: model.pausedUntil) { until in
                    KestrelApp.scheduleResume(at: until)
                }
        }
        .backgroundTask(.appRefresh(KestrelApp.resumeTask)) {
            await KestrelApp.resumeInBackground()
        }
    }

    static let resumeTask = "dev.mandip.kestrel.resume-automatic"

    static func scheduleResume(at until: Date?) {
        BGTaskScheduler.shared.cancel(taskRequestWithIdentifier: resumeTask)
        guard let until, until != OnDemand.untilConnect else { return }
        let request = BGAppRefreshTaskRequest(identifier: resumeTask)
        request.earliestBeginDate = until
        do {
            try BGTaskScheduler.shared.submit(request)
        } catch {
            NSLog("Kestrel: couldn't arrange the end of the pause: \(error.localizedDescription)")
        }
    }

    /// iOS woke the app after a pause's end: Connect automatically comes back.
    @MainActor
    static func resumeInBackground() async {
        let model = TunnelModel.shared
        await model.loadIfNeeded()
        await model.resumeIfPauseOver()
    }
}

extension Result where Failure == SetupCodeError {
    var failureMessage: String? {
        if case .failure(let problem) = self { return problem.message }
        return nil
    }
}

struct RootView: View {
    @EnvironmentObject var model: TunnelModel

    var body: some View {
        ZStack {
            Ink.bg.ignoresSafeArea()
            if !model.loaded || (model.device == nil && model.settingsUnreadable) {
                // still loading, or iOS didn't hand back the VPN settings yet
                // (the model reads them again): not the moment to ask for a key
                VStack(spacing: 16) {
                    ProgressView().tint(Ink.muted)
                    if model.loaded, let error = model.error {
                        Text(error).font(.geist(14)).foregroundStyle(Ink.muted)
                            .multilineTextAlignment(.center).padding(.horizontal, 32)
                    }
                }
            } else if model.device == nil {
                WelcomeView()
                    .transition(.opacity)
            } else {
                HomeView()
                    .transition(.opacity)
            }
        }
        .animation(.easeOut(duration: 0.25), value: model.device?.name)
        .foregroundStyle(Ink.ink)
    }
}
