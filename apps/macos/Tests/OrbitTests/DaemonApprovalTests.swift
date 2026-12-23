@testable import Orbit
import OrbitCore
import ServiceManagement
import Testing

@MainActor
@Test func onboardingWaitsForApprovalAndResumesWithoutRegisteringAgain() throws {
    var status = SMAppService.Status.notRegistered
    var registrations = 0
    var prompts = 0
    func prepare() throws {
        try OrbitState.requireDaemonApproval(
            status: { status },
            register: {
                registrations += 1
                status = .requiresApproval
            },
            openSettings: { prompts += 1 }
        )
    }

    #expect(throws: AgentClientError.self) { try prepare() }
    #expect(registrations == 1)
    #expect(prompts == 1)

    status = .enabled
    try prepare()
    #expect(registrations == 1)
    #expect(prompts == 1)
}

@MainActor
@Test func registrationFailuresStopOnboarding() {
    struct RegistrationFailure: Error {}
    var prompts = 0
    #expect(throws: RegistrationFailure.self) {
        try OrbitState.requireDaemonApproval(
            status: { .notRegistered },
            register: { throw RegistrationFailure() },
            openSettings: { prompts += 1 }
        )
    }
    #expect(prompts == 0)
}

private func sampleStatus() throws -> AgentStatus {
    let json = """
    {"enrolled":true,"online":true,"node":"nick","version":"1","os":"macos","arch":"arm64",\
    "auto_maintain":true,"networks":[],"activity":[]}
    """
    return try JSONDecoder().decode(AgentStatus.self, from: Data(json.utf8))
}

@MainActor
@Test func liveSocketSkipsServiceManagement() async throws {
    let expected = try sampleStatus()
    var approvals = 0
    let result = try await OrbitState.readyDaemon(
        status: { expected },
        externalInstalled: { false },
        registrationEligibility: { .eligible },
        approveBundledDaemon: { approvals += 1 }
    )
    #expect(result == expected)
    #expect(approvals == 0)
}

@MainActor
@Test func externalDaemonIsWaitedOnAndNeverRegistered() async throws {
    let expected = try sampleStatus()
    var approvals = 0
    var probes = 0
    let result = try await OrbitState.readyDaemon(
        status: {
            probes += 1
            if probes < 4 { throw AgentClientError.socketUnavailable("/var/run/orbit-agent.sock") }
            return expected
        },
        externalInstalled: { true },
        registrationEligibility: { Issue.record("managed install consulted eligibility"); return .eligible },
        approveBundledDaemon: { approvals += 1 },
        timeout: .seconds(2),
        pollInterval: .milliseconds(5)
    )
    #expect(result == expected)
    #expect(approvals == 0)

    do {
        _ = try await OrbitState.readyDaemon(
            status: { throw AgentClientError.socketUnavailable("/var/run/orbit-agent.sock") },
            externalInstalled: { true },
            registrationEligibility: { Issue.record("managed install consulted eligibility"); return .eligible },
            approveBundledDaemon: { approvals += 1 },
            timeout: .milliseconds(50),
            pollInterval: .milliseconds(5)
        )
        Issue.record("expected an external daemon error")
    } catch AgentClientError.daemonError(let message) {
        #expect(message.contains("externally managed Orbit Agent (dev.hardimpact.orbit-agent)"))
    }
    #expect(approvals == 0)
}

@MainActor
@Test func freshInstallStillRunsServiceApproval() async throws {
    let expected = try sampleStatus()
    var approvals = 0
    var probes = 0
    let result = try await OrbitState.readyDaemon(
        status: {
            probes += 1
            if probes < 3 { throw AgentClientError.socketUnavailable("/var/run/orbit-agent.sock") }
            return expected
        },
        externalInstalled: { false },
        registrationEligibility: { .eligible },
        approveBundledDaemon: { approvals += 1 },
        timeout: .seconds(2),
        pollInterval: .milliseconds(5)
    )
    #expect(result == expected)
    #expect(approvals == 1)
}

@MainActor
@Test func externalInstallIsDetectedFromEitherPath() {
    #expect(OrbitState.externalDaemonInstalled(fileExists: { _ in false }) == false)
    for path in OrbitState.externalDaemonPaths {
        #expect(OrbitState.externalDaemonInstalled(fileExists: { $0 == path }))
    }
}
