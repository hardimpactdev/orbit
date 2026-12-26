import SwiftUI

#if DEBUG && targetEnvironment(simulator)
// ConnTests runs inside Conn.app. Let XCTest connect without waiting for the
// primary Rust session, keychain reads or workspace restoration. Tests create
// their own scoped stores. The app launched by ConnUITests still runs ConnPhoneApp.
@main
enum SimulatorMain {
    static let isUnitTestHost = hostsConnTests(bundlePath: ProcessInfo.processInfo.environment["XCTestBundlePath"])

    static func hostsConnTests(bundlePath: String?) -> Bool {
        guard let bundlePath else { return false }
        return URL(fileURLWithPath: bundlePath).lastPathComponent == "ConnTests.xctest"
    }

    @MainActor
    static func main() {
        if isUnitTestHost {
            UnitTestHost.main()
        } else {
            ConnPhoneApp.main()
        }
    }

    private struct UnitTestHost: App {
        var body: some Scene {
            WindowGroup { Color.clear }
        }
    }
}
#endif

#if !DEBUG || !targetEnvironment(simulator)
@main
#endif
struct ConnPhoneApp: App {
    @State private var store: CoreStore
    @Environment(\.scenePhase) private var scenePhase

    init() {
        Self.anchorPerfLog()
        ConnSymbols.install()
        perfMark(stage: "swift.symbols_installed")
        // Mobile's `HEADER_TITLE_STYLE`: every native header title is 18pt, weight 500.
        UINavigationBar.appearance().titleTextAttributes = [
            .font: UIFont.systemFont(ofSize: 18, weight: .medium),
        ]
        // Lab `.m-wsbar-tab`: idle tab icons in the muted foreground.
        UITabBar.appearance().unselectedItemTintColor = UIColor { traits in
            UIColor(ConnTheme.resolve(for: traits.userInterfaceStyle == .dark ? .dark : .light).mutedForeground)
        }
        let store = CoreStore()
        perfMark(stage: "swift.store_ready")
        _store = State(initialValue: store)
    }

    /// Gives the Rust perf log (`CONN_PERF_LOG_FILE`) the process start, which its `sync.*`
    /// lines count from.
    private static func anchorPerfLog() {
        guard ProcessInfo.processInfo.environment["CONN_PERF_LOG_FILE"] != nil else { return }
        var info = kinfo_proc()
        var size = MemoryLayout<kinfo_proc>.stride
        var mib: [Int32] = [CTL_KERN, KERN_PROC, KERN_PROC_PID, getpid()]
        guard sysctl(&mib, 4, &info, &size, nil, 0) == 0 else { return }
        let start = info.kp_proc.p_un.__p_starttime
        perfSetProcessStart(epochMs: Double(start.tv_sec) * 1000 + Double(start.tv_usec) / 1000)
        perfMark(stage: "swift.app_init")
    }

    /// Debug builds: `-inboxBranchFixture` shows fixture inbox rows instead of the app.
    private static var showsBranchFixture: Bool {
        #if DEBUG
        ProcessInfo.processInfo.arguments.contains("-inboxBranchFixture")
        #else
        false
        #endif
    }

    var body: some Scene {
        WindowGroup {
            ConnThemeProvider {
                Group {
                    // Rust's state decides: the full Orbit connect screen only until this
                    // scope has connected; after that a reconnect shows inline in the workspace.
                    if Self.showsBranchFixture {
                        #if DEBUG
                        InboxBranchFixture()
                        #endif
                    } else if store.showsWorkspace {
                        WorkspaceRootView(store: store)
                            .alert("Couldn’t reconnect to Orbit", isPresented: Binding(
                                get: { store.showsSavedConnectionAlert },
                                set: { _ in }
                            )) {
                                Button("Use offline") { store.useSavedWorkspaceOffline() }
                                Button("Try again") { store.retrySavedConnection() }
                            } message: {
                                Text(store.savedConnectionFailure)
                            }
                    } else if let orbitConnect = store.orbitConnect {
                        OrbitConnectView(store: store, state: orbitConnect)
                    } else {
                        OrbitConnectView(store: store, state: .connecting("Checking connection"))
                    }
                }
            }
            .kitAppearance()
            #if DEBUG && targetEnvironment(simulator)
            .preferredColorScheme(ProcessInfo.processInfo.environment["CONN_TEST_APPEARANCE"].flatMap {
                switch $0 { case "dark": .dark; case "light": .light; default: nil }
            })
            .overlay(alignment: .topLeading) { KeyboardProbeView() }
            #endif
            .onChange(of: scenePhase) { _, newPhase in
                store.handleScenePhase(newPhase)
            }
            .onOpenURL { url in
                if let link = ThreadLink(url: url) {
                    store.open(link)
                }
            }
        }
    }
}
