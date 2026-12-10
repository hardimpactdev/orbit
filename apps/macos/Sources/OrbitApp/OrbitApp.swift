import SwiftUI

@main
struct OrbitMacApp: App {
    @State private var state = OrbitState()

    var body: some Scene {
        MenuBarExtra {
            Group {
                if state.isEnrolled {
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
