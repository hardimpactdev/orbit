import Foundation
@testable import Orbit
import OrbitCore
import Testing

private func enrolledStatus() throws -> AgentStatus {
    let json = """
    {"enrolled":true,"online":true,"node":"nick","version":"1","os":"macos","arch":"arm64",\
    "auto_maintain":true,"networks":[],"activity":[]}
    """
    return try JSONDecoder().decode(AgentStatus.self, from: Data(json.utf8))
}

/// An `OrbitState` whose client points at a socket that does not exist, so nothing reaches a real agent.
@MainActor
private func state(
    installed: Bool,
    timeout: Duration = .milliseconds(60),
    status: @escaping () async throws -> AgentStatus
) -> OrbitState {
    OrbitState(
        client: AgentClient(socketPath: "/tmp/orbit-test-\(UUID().uuidString).sock"),
        daemonEffects: DaemonEffects(
            status: status,
            agentInstalled: { installed },
            timeout: timeout,
            pollInterval: .milliseconds(5)
        ),
        sync: false
    )
}

@MainActor
@Test func enrollWaitsForASocketThatAppearsLate() async throws {
    let live = try enrolledStatus()
    var probes = 0
    let state = state(installed: false, timeout: .seconds(30)) {
        probes += 1
        if probes < 3 { throw AgentClientError.socketUnavailable("/var/run/orbit-agent.sock") }
        return live
    }
    try await state.enroll()
    #expect(probes == 3)
    #expect(state.hasBeenEnrolled && state.showingOnboardingDone)
}

@MainActor
@Test(arguments: [(true, "not responding"), (false, "not installed")])
func aSilentSocketReportsWhetherTheAgentIsInstalled(installed: Bool, expected: String) async throws {
    var probes = 0
    let state = state(installed: installed) {
        probes += 1
        throw AgentClientError.socketUnavailable("/var/run/orbit-agent.sock")
    }
    let actions: [() async throws -> Void] = [
        { try await state.enroll() },
        { try await state.saveAndConnect(id: "orbit", name: "Orbit", config: "[Interface]\n") },
    ]
    for action in actions {
        probes = 0
        do {
            try await action()
            Issue.record("expected an unavailable daemon")
        } catch AgentClientError.daemonError(let message) {
            #expect(message.contains(expected))
        }
        #expect(probes > 1)
    }
    #expect(!state.hasBeenEnrolled && !state.showingOnboardingDone)
}

@MainActor
@Test func otherDaemonErrorsAreNotRetried() async throws {
    var probes = 0
    let state = state(installed: true) {
        probes += 1
        throw AgentClientError.daemonError("refused")
    }
    await #expect(throws: AgentClientError.self) { try await state.enroll() }
    #expect(probes == 1)
}

@Test func theAgentIsDetectedUnderEitherLabel() {
    #expect(OrbitState.agentPaths == [
        "/opt/orbit-agent/current/bin/orbit-agent",
        "/Library/LaunchDaemons/dev.hardimpact.orbit.agent.plist",
        "/Library/LaunchDaemons/dev.hardimpact.orbit-agent.plist",
    ])
    #expect(!OrbitState.agentInstalled { _ in false })
    for path in OrbitState.agentPaths {
        #expect(OrbitState.agentInstalled { $0 == path })
    }
}
