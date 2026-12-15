import Foundation
@testable import OrbitApp
import OrbitCore
import ServiceManagement
import Testing

// MARK: - Fixtures

private let canonical = AppBundleIdentity.canonicalPath

private func identity(
    path: String? = canonical,
    resolvedPath: String? = nil,
    bundleIdentifier: String? = AppBundleIdentity.canonicalBundleIdentifier,
    parts: [String: String?]? = nil
) -> AppBundleIdentity {
    let resolved = resolvedPath ?? path
    let base = resolved ?? "/nonexistent"
    return AppBundleIdentity(
        path: path,
        resolvedPath: resolved,
        bundleIdentifier: bundleIdentifier,
        resolvedParts: parts ?? [
            "Contents/MacOS/OrbitApp": "\(base)/Contents/MacOS/OrbitApp",
            "Contents/MacOS/orbit-agent": "\(base)/Contents/MacOS/orbit-agent",
            "Contents/Library/LaunchDaemons/dev.hardimpact.orbit-agent.plist":
                "\(base)/Contents/Library/LaunchDaemons/dev.hardimpact.orbit-agent.plist",
        ]
    )
}

private func liveStatus(enrolled: Bool = true) throws -> AgentStatus {
    let json = """
    {"enrolled":\(enrolled),"online":true,"node":"nick","version":"1","os":"macos","arch":"arm64",\
    "auto_maintain":true,"networks":[],"activity":[]}
    """
    return try JSONDecoder().decode(AgentStatus.self, from: Data(json.utf8))
}

/// Records every Service Management effect. Nothing here touches the host.
@MainActor
private final class ServiceFixture {
    var socketUp: Bool
    var socketAppearsAfterRegistration: Bool
    var external: Bool
    var bundle: AppBundleIdentity
    var serviceStatus: SMAppService.Status = .notRegistered
    var statusAfterRegister: SMAppService.Status = .enabled
    var registerError: (any Error)?
    var enrolled = true

    var probes = 0
    var bundleReads = 0
    var serviceStatusReads = 0
    var registrations = 0
    var settingsOpened = 0

    init(socketUp: Bool = false, socketAppearsAfterRegistration: Bool = true,
         external: Bool = false, bundle: AppBundleIdentity = identity()) {
        self.socketUp = socketUp
        self.socketAppearsAfterRegistration = socketAppearsAfterRegistration
        self.external = external
        self.bundle = bundle
    }

    var serviceCalls: Int { serviceStatusReads + registrations + settingsOpened }

    func effects() -> DaemonEffects {
        DaemonEffects(
            status: { @MainActor [self] in
                probes += 1
                guard socketUp else { throw AgentClientError.socketUnavailable("/var/run/orbit-agent.sock") }
                return try liveStatus(enrolled: enrolled)
            },
            externalInstalled: { MainActor.assumeIsolated { self.external } },
            bundle: { MainActor.assumeIsolated { self.bundleReads += 1; return self.bundle } },
            serviceStatus: { MainActor.assumeIsolated { self.serviceStatusReads += 1; return self.serviceStatus } },
            register: {
                try MainActor.assumeIsolated {
                    self.registrations += 1
                    if let error = self.registerError { throw error }
                    self.serviceStatus = self.statusAfterRegister
                    if self.serviceStatus == .enabled, self.socketAppearsAfterRegistration { self.socketUp = true }
                }
            },
            openSettings: { MainActor.assumeIsolated { self.settingsOpened += 1 } },
            timeout: .milliseconds(60),
            pollInterval: .milliseconds(5)
        )
    }

    /// An `OrbitState` wired to this fixture. Its client points at a socket that does not exist,
    /// so any daemon call after `readyDaemon` fails instead of reaching a real agent.
    func state() -> OrbitState {
        OrbitState(
            client: AgentClient(socketPath: "/tmp/orbit-test-\(UUID().uuidString).sock"),
            daemonEffects: effects(),
            sync: false
        )
    }
}

/// The two onboarding actions that bring up the daemon.
private enum Action: CaseIterable, CustomStringConvertible {
    case saveAndConnect, allow
    var description: String { self == .saveAndConnect ? "Save and Connect" : "Allow" }

    @MainActor
    func run(_ state: OrbitState) async throws {
        switch self {
        case .saveAndConnect:
            try await state.saveAndConnect(id: "orbit", name: "Orbit", config: "[Interface]\n")
        case .allow:
            try await state.enrollAndStartDaemon()
        }
    }
}

private func message(of error: any Error) -> String {
    if case AgentClientError.daemonError(let message) = error { return message }
    return "\(error)"
}

// MARK: - Eligibility decision

@Test func onlyTheCanonicalInstalledAppIsEligible() {
    #expect(RegistrationEligibility.evaluate(identity()) == .eligible)

    let refused: [(String, AppBundleIdentity)] = [
        ("workspace build", identity(path: "/srv/workspace/apps/macos/dist/Orbit.app")),
        ("SwiftPM build dir", identity(path: "/srv/workspace/apps/macos/.build/debug/OrbitApp")),
        ("user Applications", identity(path: NSHomeDirectory() + "/Applications/Orbit.app")),
        ("renamed copy", identity(path: "/Applications/Orbit 2.app")),
        ("translocated", identity(path: "/private/var/folders/x/AppTranslocation/ABC/d/Orbit.app")),
        ("alias to workspace", identity(resolvedPath: "/srv/workspace/apps/macos/dist/Orbit.app")),
        ("unresolvable path", { var b = identity(); b.resolvedPath = nil; return b }()),
        ("development bundle ID", identity(bundleIdentifier: "dev.hardimpact.orbit.dev")),
        ("no bundle ID", identity(bundleIdentifier: nil)),
        ("unknown location", identity(path: nil)),
        ("agent symlinked out", identity(parts: [
            "Contents/MacOS/orbit-agent": "/srv/workspace/target/debug/orbit-agent",
            "Contents/Library/LaunchDaemons/dev.hardimpact.orbit-agent.plist":
                "\(canonical)/Contents/Library/LaunchDaemons/dev.hardimpact.orbit-agent.plist",
        ])),
        ("missing plist", identity(parts: [
            "Contents/MacOS/orbit-agent": "\(canonical)/Contents/MacOS/orbit-agent",
            "Contents/Library/LaunchDaemons/dev.hardimpact.orbit-agent.plist": String?.none,
        ])),
        ("parts unknown", identity(parts: [:])),
    ]
    for (name, bundle) in refused {
        let result = RegistrationEligibility.evaluate(bundle)
        #expect(result != .eligible, "\(name) must be refused")
        let text = result.refusal ?? ""
        #expect(text.contains("did not register"), "\(name): \(text)")
        // The refusal must not claim to know who owns an existing service.
        for guess in ["owned by", "belongs to", "managed by"] {
            #expect(!text.contains(guess), "\(name): \(text)")
        }
    }
}

@Test func translocationIsExplained() {
    let text = RegistrationEligibility.evaluate(
        identity(path: "/private/var/folders/x/AppTranslocation/ABC/d/Orbit.app")
    ).refusal ?? ""
    #expect(text.contains("Move Orbit to the Applications folder"))
}

@Test func theRunningTestBinaryIsNotEligible() {
    // A real, uninstalled build: whatever Bundle.main is here, it is not /Applications/Orbit.app.
    #expect(RegistrationEligibility.evaluate(.current()) != .eligible)
}

// MARK: - Both onboarding actions share the policy

@MainActor
@Test(arguments: Action.allCases)
private func freshCanonicalInstallRegistersOnce(action: Action) async throws {
    let fixture = ServiceFixture()
    let state = fixture.state()
    do {
        try await action.run(state)
    } catch {
        // Save and Connect then talks to the (absent) test socket; only the daemon step matters.
        #expect(action == .saveAndConnect, "\(action): \(error)")
    }
    #expect(fixture.registrations == 1, "\(action)")
    #expect(fixture.settingsOpened == 0, "\(action)")
    #expect(fixture.bundleReads == 1, "\(action)")

    // Repeated invocation once the service is enabled and answering: no second registration.
    try? await action.run(state)
    #expect(fixture.registrations == 1, "\(action)")
}

@MainActor
@Test(arguments: Action.allCases)
private func managedInstallWithoutSocketWaitsAndNeverRegisters(action: Action) async throws {
    for bundle in [identity(), identity(path: "/srv/workspace/apps/macos/dist/Orbit.app")] {
        let fixture = ServiceFixture(external: true, bundle: bundle)
        let state = fixture.state()
        for _ in 0..<2 {
            do {
                try await action.run(state)
                Issue.record("\(action) should wait for the managed agent, then fail")
            } catch {
                #expect(message(of: error).contains("externally managed dev.hardimpact.orbit-agent"))
            }
        }
        #expect(fixture.probes > 2, "\(action) should keep probing the socket")
        #expect(fixture.serviceCalls == 0, "\(action)")
        #expect(fixture.bundleReads == 0, "\(action)")
    }
}

@MainActor
@Test(arguments: Action.allCases)
private func ineligibleCopyUsesALiveSocket(action: Action) async throws {
    for bundle in [
        identity(path: "/srv/workspace/apps/macos/dist/Orbit.app"),
        identity(path: "/private/var/folders/x/AppTranslocation/ABC/d/Orbit.app"),
    ] {
        let fixture = ServiceFixture(socketUp: true, bundle: bundle)
        let state = fixture.state()
        do {
            try await action.run(state)
        } catch {
            #expect(action == .saveAndConnect, "\(action): \(error)")
            #expect(!message(of: error).contains("did not register"))
        }
        #expect(fixture.serviceCalls == 0, "\(action)")
        #expect(fixture.bundleReads == 0, "\(action)")
        if action == .allow { #expect(state.hasBeenEnrolled) }
    }
}

@MainActor
@Test(arguments: Action.allCases)
private func ineligibleCopyWithoutSocketRefusesRepeatedly(action: Action) async throws {
    let copies: [AppBundleIdentity] = [
        identity(path: "/srv/workspace/apps/macos/dist/Orbit.app"),
        identity(path: "/private/var/folders/x/AppTranslocation/ABC/d/Orbit.app"),
        identity(resolvedPath: "/Volumes/Orbit/Orbit.app"),
        identity(bundleIdentifier: "dev.hardimpact.orbit.dev"),
        identity(path: nil),
    ]
    for bundle in copies {
        let fixture = ServiceFixture(bundle: bundle)
        let state = fixture.state()
        for _ in 0..<3 {
            do {
                try await action.run(state)
                Issue.record("\(action) must refuse \(bundle)")
            } catch {
                #expect(message(of: error).contains("did not register"), "\(action): \(error)")
            }
        }
        #expect(fixture.registrations == 0, "\(action)")
        #expect(fixture.settingsOpened == 0, "\(action)")
        #expect(fixture.serviceStatusReads == 0, "\(action)")
        #expect(!state.hasBeenEnrolled && !state.showingOnboardingDone, "\(action)")
    }
}

@MainActor
@Test(arguments: Action.allCases)
private func ineligibleCopyStillPicksUpASocketThatAppearsLate(action: Action) async throws {
    let fixture = ServiceFixture(bundle: identity(path: "/srv/workspace/apps/macos/dist/Orbit.app"))
    var probes = 0
    var effects = fixture.effects()
    let live = try liveStatus()
    effects.status = {
        probes += 1
        if probes < 3 { throw AgentClientError.socketUnavailable("/var/run/orbit-agent.sock") }
        return live
    }
    let state = OrbitState(client: AgentClient(socketPath: "/tmp/orbit-test-\(UUID().uuidString).sock"),
                           daemonEffects: effects, sync: false)
    do {
        try await action.run(state)
    } catch {
        #expect(action == .saveAndConnect, "\(action): \(error)")
        #expect(!message(of: error).contains("did not register"))
    }
    #expect(fixture.serviceCalls == 0, "\(action)")
}

@MainActor
@Test(arguments: Action.allCases)
private func canonicalInstallKeepsTheApprovalFlow(action: Action) async throws {
    let fixture = ServiceFixture()
    fixture.statusAfterRegister = .requiresApproval
    let state = fixture.state()
    do {
        try await action.run(state)
        Issue.record("\(action) should ask for approval")
    } catch {
        #expect(message(of: error) == "Allow Orbit in Login Items, then try again.")
    }
    #expect(fixture.registrations == 1)
    #expect(fixture.settingsOpened == 1)

    // Approved in System Settings: resume without registering again.
    fixture.serviceStatus = .enabled
    fixture.socketUp = true
    do { try await action.run(state) } catch { #expect(action == .saveAndConnect, "\(action): \(error)") }
    #expect(fixture.registrations == 1)
    #expect(fixture.settingsOpened == 1)
}

@MainActor
@Test(arguments: Action.allCases)
private func canonicalRegistrationFailureStopsOnboarding(action: Action) async throws {
    struct RegistrationFailure: Error {}
    let fixture = ServiceFixture()
    fixture.registerError = RegistrationFailure()
    let state = fixture.state()
    await #expect(throws: RegistrationFailure.self) { try await action.run(state) }
    #expect(fixture.registrations == 1)
    #expect(fixture.settingsOpened == 0)
    #expect(!state.hasBeenEnrolled && !state.showingOnboardingDone)
}
