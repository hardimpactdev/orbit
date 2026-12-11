@testable import OrbitApp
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
