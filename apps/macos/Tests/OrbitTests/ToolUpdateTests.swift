import Foundation
@testable import Orbit
@testable import OrbitCore
import Testing

private func offlineClient() -> AgentClient {
    AgentClient(socketPath: "/tmp/orbit-test-\(UUID().uuidString).sock")
}

@MainActor
@Test func upgradeErrorSurvivesSnapshotsAndRefresh() async throws {
    let json = """
    {"enrolled":true,"online":true,"node":"test","version":"1","os":"macos","arch":"arm64",\
    "auto_maintain":true,"networks":[],"activity":[]}
    """
    let status = try JSONDecoder().decode(AgentStatus.self, from: Data(json.utf8))
    let client = offlineClient()
    var effects = DaemonEffects.system(client: client, plistName: OrbitState.daemonPlistName)
    effects.status = { status }
    let state = OrbitState(client: client, daemonEffects: effects, sync: false)

    state.lastError = "Network failed"
    await state.upgrade(names: ["bun:example"])
    let failure = try #require(state.upgradeError)
    #expect(state.lastError == "Network failed")

    state.apply(AgentSnapshot(status: status, tools: [], processes: [], updatesCheckedAt: nil))
    #expect(state.lastError == nil)
    #expect(state.upgradeError == failure)

    state.lastError = "Scan failed"
    await state.refresh()
    #expect(state.lastError == nil)
    #expect(state.upgradeError == failure)
}

@MainActor
@Test func unrelatedFailuresAndDismissalKeepErrorsSeparate() async throws {
    let state = OrbitState(client: offlineClient(), sync: false)
    await state.performUpgrade(names: ["bun:example"]) {
        throw AgentClientError.daemonError("Upgrade failed")
    }
    let process = ProcessItem(label: "example", name: "Example", scope: "user", status: "running", pid: 1)
    let failures: [() async -> Void] = [
        { await state.disconnectNetwork() },
        { await state.refresh() },
        { await state.scanTools() },
        { await state.controlProcess(process, action: "restart") },
    ]
    for fail in failures {
        state.lastError = nil
        await fail()
        #expect(state.lastError != nil)
        #expect(state.upgradeError == "Upgrade failed")
    }

    let unrelated = try #require(state.lastError)
    state.dismissUpgradeError()
    #expect(state.upgradeError == nil)
    #expect(state.lastError == unrelated)
}

@MainActor
@Test func retryClearsUpgradeErrorAndReportsOnlyTheNewFailure() async {
    let state = OrbitState(client: offlineClient(), sync: false)
    for message in ["First failure", "Second failure"] {
        await state.performUpgrade(names: ["bun:example"]) {
            #expect(state.upgradeError == nil)
            throw AgentClientError.daemonError(message)
        }
        #expect(state.upgradeError == message)
    }

    await state.performUpgrade(names: []) {
        #expect(state.upgradeError == nil)
    }
    #expect(state.upgradeError == nil)
    #expect(state.lastError != nil) // The follow-up scan failed, not the upgrade.
}

@MainActor
@Test func conflictsRequireTheSamePackageAndDistinctManagersAcrossAllTools() {
    func tool(_ kind: String, _ package: String?, outdated: Bool = true) -> ToolItem {
        ToolItem(name: "example", kind: kind, package: package, current: "1", latest: outdated ? "2" : "1",
                 outdated: outdated, needsQuit: false, status: nil, failedOperation: nil)
    }

    let state = OrbitState(sync: false)
    let bun = tool("bun", "example")
    let vite = tool("vp", nil)
    state.tools = [bun, vite]
    #expect(state.conflictingToolIDs == [bun.id, vite.id])

    state.tools = [bun, tool("vp", "example", outdated: false)]
    #expect(state.outdatedTools == [bun])
    #expect(state.conflictingToolIDs.contains(bun.id))

    state.tools = [bun, bun, tool("vp", "@other/example")]
    #expect(state.conflictingToolIDs.isEmpty)

    // An Orbit app offers no update and does not conflict with a package of the same name.
    let orbit = tool("orbit", "example")
    state.tools = [bun, orbit]
    #expect(state.outdatedTools == [bun])
    #expect(state.installedTools == [orbit])
    #expect(state.conflictingToolIDs.isEmpty)
}
