import Foundation
@testable import Orbit
@testable import OrbitCore
import Testing

@MainActor
private final class StubHub: ToolHub {
    var queries: [String] = []
    var searchReply: ToolSearchResults?
    var records = [
        ManagedTool(id: 7, manager: "bun", package: "sample", status: .installed, failedOperation: nil, owned: true)
    ]
    var listRequests = 0
    var installs: [ToolPackage] = []
    var adoptions: [ToolPackage] = []
    var polls: [UUID] = []
    var scopes: [ToolPreferenceScope] = []
    var offline = false
    var operationStatus = ToolOperation.Status.succeeded
    let id = UUID()

    func searchTools(_ query: String) async throws -> ToolSearchResults {
        queries.append(query)
        if offline { throw AgentClientError.gatewayUnreachable("Check your connection.") }
        if let searchReply { return searchReply }
        let json = """
            {"groups":[{"name":"Sample","recommended":{"manager":"brew","package":"sample"},"options":[
              {"name":"Sample","manager":"brew-cask","package":"sample-app","active_on_node":true,"state":"available","warnings":[]},
              {"name":"Sample","manager":"brew","package":"sample","active_on_node":true,"state":"unmanaged","warnings":[]},
              {"name":"Sample","manager":"npm","package":"sample","active_on_node":false,"state":"available","warnings":[]},
              {"name":"Sample","manager":"bun","package":"sample","active_on_node":true,"state":"managed","tool_id":7,"warnings":[]}
            ]}],"warnings":[]}
            """
        return try JSONDecoder().decode(ToolSearchResults.self, from: Data(json.utf8))
    }

    func managedTools() async throws -> [ManagedTool] {
        listRequests += 1
        return records
    }

    func toolManagers() async throws -> [ToolManager] {
        [
            ToolManager(manager: "brew", state: "active", writes: false),
            ToolManager(manager: "brew-cask", state: "active", writes: true),
            ToolManager(manager: "npm", state: "uninstalled", writes: true),
        ]
    }

    func installTool(_ package: ToolPackage) async throws -> ToolOperation? {
        installs.append(package)
        return ToolOperation(id: id, status: .running, pollAfterSeconds: 4, errorCode: nil)
    }

    func adoptTool(_ package: ToolPackage) async throws {
        adoptions.append(package)
    }

    func toolOperation(_ id: UUID) async throws -> ToolOperation {
        polls.append(id)
        if offline { throw AgentClientError.gatewayUnreachable("Check your connection.") }
        return ToolOperation(id: id, status: operationStatus, pollAfterSeconds: nil, errorCode: "tool.node_offline")
    }

    func toolPreferences(_ scope: ToolPreferenceScope) async throws -> ToolPreferences {
        scopes.append(scope)
        return ToolPreferences(source: .fleet, priority: ["brew"], muted: [])
    }

    func setToolPreferences(
        _ scope: ToolPreferenceScope, priority: [String], muted: [String]
    ) async throws -> ToolPreferences {
        scopes.append(scope)
        return ToolPreferences(source: scope == .mac ? .node : .fleet, priority: priority, muted: muted)
    }

    func resetToolPreferences(_ scope: ToolPreferenceScope) async throws -> ToolPreferences {
        try await toolPreferences(scope)
    }
}

@MainActor
@Test func cancellingDebounceSkipsOldQueriesAndBlankInputClearsResults() async {
    let hub = StubHub()
    let (started, signal) = AsyncStream<Void>.makeStream()
    var waits: [Duration] = []
    let installer = ToolInstaller(hub: hub) { duration in
        waits.append(duration)
        if waits.count == 1 {
            signal.yield()
            signal.finish()
            let (pause, release) = AsyncStream<Void>.makeStream()
            for await _ in pause {}
            release.finish()
        }
    }
    let old = Task { await installer.search("sa") }
    for await _ in started {}
    old.cancel()
    await old.value
    await installer.search(" sample ")
    #expect(waits == [.milliseconds(300), .milliseconds(300)])
    #expect(hub.queries == ["sample"])
    #expect(installer.results?.groups.count == 1)
    await installer.search(" ")
    #expect(installer.results == nil)
    #expect(installer.searchError == nil)
    #expect(hub.queries == ["sample"])
}

@MainActor
@Test func managerOverrideUsesItsOwnPackageAndBlocksInactiveOrManagedOptions() async throws {
    let hub = StubHub()
    var waits: [Duration] = []
    let installer = ToolInstaller(hub: hub) { waits.append($0) }
    await installer.search("sample")
    let group = try #require(installer.results?.groups.first)
    let preferred = try #require(installer.selection(in: group))
    #expect(preferred.manager == "brew")
    await installer.submit(preferred)
    #expect(hub.adoptions == [preferred.id])
    #expect(hub.polls.isEmpty)
    #expect(installer.action(for: preferred) == .installed)
    installer.select(group.options[2].id, in: group)
    #expect(installer.selection(in: group)?.id == preferred.id)
    await installer.submit(group.options[2])
    #expect(installer.action(for: group.options[3]) == .installed)
    await installer.submit(group.options[3])
    #expect(hub.installs.isEmpty)

    installer.select(group.options[0].id, in: group)
    let override = try #require(installer.selection(in: group))
    await installer.submit(override)
    await installer.submit(override)
    #expect(hub.installs == [ToolPackage(manager: "brew-cask", package: "sample-app")])
    #expect(hub.polls == [hub.id])
    #expect(waits.last == .seconds(4))
    #expect(installer.action(for: override) == .installed)
    #expect(installer.progress == nil)
    #expect(hub.scopes.isEmpty)
}

@MainActor
@Test func exactPackageRequiresWritableManagerAndResumesWithoutResubmitting() async {
    let hub = StubHub()
    let installer = ToolInstaller(hub: hub) { _ in }
    await installer.loadManagers()
    #expect(installer.managers?.map(\.manager) == ["brew-cask"])
    installer.exactPackage = " vendor/tap/sample "
    installer.exactManager = "npm"
    await installer.installExact()
    #expect(hub.installs.isEmpty)
    installer.exactManager = "brew-cask"
    hub.offline = true
    await installer.installExact()
    #expect(installer.canResume)
    #expect(installer.actionError?.contains("reach the Hub") == true)
    await installer.installExact()
    await installer.resume()
    #expect(installer.canResume)
    hub.offline = false
    await installer.resume()
    #expect(hub.installs == [ToolPackage(manager: "brew-cask", package: "vendor/tap/sample")])
    #expect(hub.polls == [hub.id, hub.id, hub.id])
    #expect(!installer.busy)
    #expect(installer.actionError == nil)
    #expect(installer.confirmation != nil)
}

@MainActor
@Test func failedOperationAndOfflineSearchRemainRetryable() async throws {
    let hub = StubHub()
    let installer = ToolInstaller(hub: hub) { _ in }
    hub.offline = true
    await installer.search("sample")
    #expect(installer.results == nil)
    #expect(installer.searchError?.contains("reach the Hub") == true)
    hub.offline = false
    await installer.search("sample")
    #expect(installer.searchError == nil)
    let option = try #require(installer.results?.groups.first?.options.first)
    hub.operationStatus = .failed
    await installer.submit(option)
    #expect(installer.actionError?.contains("offline") == true)
    #expect(installer.action(for: option) == .retry)
    #expect(!installer.busy)

    // The failed first install retains its Hub ID, even after the installer is reopened.
    let retained = ToolSearchOption(
        manager: option.manager, package: option.package, name: option.name, version: nil,
        activeOnNode: true, state: .managed, toolID: 42, warnings: [])
    hub.searchReply = ToolSearchResults(
        groups: [ToolSearchGroup(name: option.name, recommended: retained.id, options: [retained])], warnings: [])
    hub.records.append(
        ManagedTool(
            id: 42, manager: option.manager, package: option.package, status: .failed, failedOperation: "install",
            owned: false))
    let reopened = ToolInstaller(hub: hub) { _ in }
    await reopened.search("sample")
    let group = try #require(reopened.results?.groups.first)
    let retry = try #require(reopened.selection(in: group))
    #expect(retry.toolID == 42)
    #expect(reopened.action(for: retry) == .retry)
    hub.operationStatus = .succeeded
    await reopened.submit(retry)
    #expect(hub.installs == [option.id, option.id])
    #expect(hub.adoptions.isEmpty)
    #expect(reopened.action(for: retry) == .installed)
}

@MainActor
@Test func managedResultsRequireConfirmedStatusAndBlockPendingWrites() async throws {
    let hub = StubHub()
    let installer = ToolInstaller(hub: hub) { _ in }
    let states: [(ManagedTool.Status, ToolInstaller.SearchAction)] = [
        (.pending, .pending), (.installing, .installing), (.updating, .updating),
        (.removing, .removing), (.failed, .failed), (.installed, .installed),
    ]
    for (status, action) in states {
        hub.records = [
            ManagedTool(
                id: 7, manager: "bun", package: "sample", status: status,
                failedOperation: status == .failed ? "update" : nil, owned: status == .installed || status == .failed)
        ]
        await installer.search("sample")
        let option = try #require(installer.results?.groups.first?.options.last)
        #expect(installer.action(for: option) == action)
        await installer.submit(option)
    }
    hub.records = []
    await installer.search("sample")
    let missing = try #require(installer.results?.groups.first?.options.last)
    #expect(installer.action(for: missing) == .unknown)
    await installer.submit(missing)
    #expect(hub.installs.isEmpty)
    #expect(hub.adoptions.isEmpty)
}

@MainActor
@Test func sellerGroupOverrideDisplaysAndSubmitsTheSelectedApp() async throws {
    let hub = StubHub()
    let installer = ToolInstaller(hub: hub) { _ in }
    let first = ToolSearchOption(
        manager: "mas", package: "10001", name: "Sample Notes", version: "1",
        activeOnNode: true, state: .available, toolID: nil, warnings: [])
    let second = ToolSearchOption(
        manager: "mas", package: "10002", name: "Sample Calendar", version: "2",
        activeOnNode: true, state: .available, toolID: nil, warnings: [])
    hub.searchReply = ToolSearchResults(
        groups: [ToolSearchGroup(name: first.name, recommended: first.id, options: [first, second])], warnings: [])
    await installer.search("sample")
    #expect(hub.listRequests == 0)
    let group = try #require(installer.results?.groups.first)
    #expect(installer.selection(in: group)?.name == "Sample Notes")
    #expect(group.options.map(\.pickerTitle) == ["mas · Sample Notes · 10001", "mas · Sample Calendar · 10002"])
    installer.select(second.id, in: group)
    let selected = try #require(installer.selection(in: group))
    #expect(selected.name == "Sample Calendar")
    #expect(selected.version == "2")
    await installer.submit(selected)
    #expect(hub.installs == [ToolPackage(manager: "mas", package: "10002")])
}

@MainActor
@Test func preferenceEditorKeepsFleetAndMacScopesSeparate() async {
    let hub = StubHub()
    let installer = ToolInstaller(hub: hub)
    await installer.loadPreferences(.fleet)
    #expect(installer.priority.prefix(3) == ["brew", "orbit", "brew-cask"])
    installer.move("brew", by: 1)
    installer.toggleMute("npm")
    await installer.savePreferences()
    #expect(installer.preferences?.source == .fleet)
    #expect(installer.preferences?.muted == ["npm"])
    #expect(installer.preferences?.priority.first == "orbit")
    await installer.loadPreferences(.mac)
    #expect(!installer.edited)
    #expect(installer.muted.isEmpty)
    installer.toggleMute("brew")
    await installer.savePreferences()
    #expect(installer.preferences?.source == .node)
    await installer.savePreferences(reset: true)
    #expect(installer.preferences?.source == .fleet)
    #expect(hub.scopes == [.fleet, .fleet, .mac, .mac, .mac])
}
