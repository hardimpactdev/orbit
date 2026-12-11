import AppKit
import Darwin
import OrbitCore
import SwiftUI

@main
struct OrbitMacApp: App {
    @MainActor private static var instanceLock: SingleInstanceLock?
    @State private var state: OrbitState

    init() {
        guard Self.ensureSingleInstance() else {
            Darwin.exit(0)
        }
        _state = State(initialValue: OrbitState())
    }

    @MainActor
    private static func ensureSingleInstance() -> Bool {
        let bundleID = Bundle.main.bundleIdentifier ?? SingleInstanceLock.defaultBundleIdentifier
        let selfPID = ProcessInfo.processInfo.processIdentifier
        if let existing = NSRunningApplication
            .runningApplications(withBundleIdentifier: bundleID)
            .first(where: { $0.processIdentifier != selfPID && !$0.isTerminated })
        {
            existing.activate()
            return false
        }
        do {
            guard let lock = try SingleInstanceLock.tryAcquire() else {
                NSRunningApplication
                    .runningApplications(withBundleIdentifier: bundleID)
                    .first(where: { $0.processIdentifier != selfPID && !$0.isTerminated })?
                    .activate()
                return false
            }
            Self.instanceLock = lock
            return true
        } catch {
            fputs("orbit: could not acquire single-instance lock: \(error)\n", stderr)
            return false
        }
    }

    var body: some Scene {
        MenuBarExtra {
            Group {
                if state.showFlyout {
                    FlyoutView(state: state)
                } else {
                    OnboardingView(state: state)
                }
            }
            .task {
                state.startPolling()
                await state.refresh()
            }
        } label: {
            Image(nsImage: OrbitMenuBarImage.render(badge: state.menuBarBadge))
                .accessibilityLabel("Orbit")
        }
        .menuBarExtraStyle(.window)

        Window("Orbit Setup", id: "onboarding") {
            OnboardingView(state: state)
        }
        .windowStyle(.hiddenTitleBar)
        .windowResizability(.contentSize)
    }
}
