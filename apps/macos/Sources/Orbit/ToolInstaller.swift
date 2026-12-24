import Foundation
import Observation
import OrbitCore

protocol ToolHub: Sendable {
    func searchTools(_ query: String) async throws -> ToolSearchResults
    func managedTools() async throws -> [ManagedTool]
    func toolManagers() async throws -> [ToolManager]
    func installTool(_ package: ToolPackage) async throws -> ToolOperation?
    func adoptTool(_ package: ToolPackage) async throws
    func toolOperation(_ id: UUID) async throws -> ToolOperation
    func toolPreferences(_ scope: ToolPreferenceScope) async throws -> ToolPreferences
    func setToolPreferences(_ scope: ToolPreferenceScope, priority: [String], muted: [String]) async throws
        -> ToolPreferences
    func resetToolPreferences(_ scope: ToolPreferenceScope) async throws -> ToolPreferences
}

extension AgentClient: ToolHub {}

extension ToolSearchOption {
    var pickerTitle: String {
        name == package ? "\(manager) · \(name)" : "\(manager) · \(name) · \(package)"
    }
}

/// Owned by OrbitState so a submitted operation keeps running when the menu closes.
@MainActor
@Observable
final class ToolInstaller {
    private let hub: any ToolHub
    private let sleep: (Duration) async throws -> Void

    init(hub: any ToolHub, sleep: @escaping (Duration) async throws -> Void = { try await Task.sleep(for: $0) }) {
        self.hub = hub
        self.sleep = sleep
    }

    private(set) var results: ToolSearchResults?
    private(set) var searchError: String?
    private var overrides: [ToolPackage: ToolPackage] = [:]
    private var managed: [Int: ManagedTool] = [:]
    // A local operation can finish after the current search read its tool list.
    private var outcomes: [ToolPackage: SearchAction] = [:]

    // SwiftUI cancels this task on every edit, including clearing the field.
    func search(_ text: String) async {
        guard !Task.isCancelled else { return }
        results = nil
        searchError = nil
        overrides.removeAll()
        outcomes.removeAll()
        managed.removeAll()
        let query = text.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !query.isEmpty else { return }
        do {
            try await sleep(.milliseconds(300))
            try Task.checkCancellation()
            let matches = try await hub.searchTools(query)
            try Task.checkCancellation()
            if matches.groups.contains(where: { $0.options.contains { $0.state == .managed } }) {
                let tools = try await hub.managedTools()
                try Task.checkCancellation()
                for tool in tools { managed[tool.id] = tool }
            }
            results = matches
        } catch {
            if !Task.isCancelled { searchError = message(error) }
        }
    }

    func selection(in group: ToolSearchGroup) -> ToolSearchOption? {
        guard let first = group.options.first else { return nil }
        let preferred = overrides[first.id] ?? group.recommended
        return group.options.first { $0.activeOnNode && $0.id == preferred }
            ?? group.options.first(where: \.activeOnNode) ?? first
    }

    func select(_ id: ToolPackage, in group: ToolSearchGroup) {
        guard let first = group.options.first, group.options.contains(where: { $0.id == id && $0.activeOnNode }) else {
            return
        }
        overrides[first.id] = id
    }

    enum SearchAction: String {
        case install = "Install"
        case adopt = "Adopt"
        case retry = "Retry install"
        case installed = "Installed"
        case pending = "Pending"
        case installing = "Installing…"
        case updating = "Updating…"
        case removing = "Removing…"
        case failed = "Failed"
        case unknown = "Status unknown"

        var canSubmit: Bool { self == .install || self == .adopt || self == .retry }
    }

    func action(for option: ToolSearchOption) -> SearchAction {
        if pending?.target == option.id { return .installing }
        if outcomes[option.id] == .installed { return .installed }
        switch option.state {
        case .available: return outcomes[option.id] ?? .install
        case .unmanaged: return .adopt
        case .managed:
            guard let id = option.toolID, let tool = managed[id],
                tool.manager == option.manager, tool.package == option.package
            else {
                return .unknown
            }
            switch tool.status {
            case .pending: return .pending
            case .installing:
                return !tool.owned && outcomes[option.id] == .retry ? .retry : .installing
            case .updating: return .updating
            case .removing: return .removing
            case .installed: return .installed
            case .failed: return tool.failedOperation == "install" && !tool.owned ? .retry : .failed
            }
        }
    }

    private(set) var managers: [ToolManager]?
    private(set) var managerError: String?
    var exactManager = ""
    var exactPackage = ""

    func loadManagers() async {
        guard !Task.isCancelled else { return }
        managers = nil
        managerError = nil
        do {
            let list = try await hub.toolManagers().filter(\.canInstall)
            try Task.checkCancellation()
            if !list.contains(where: { $0.manager == exactManager }) {
                exactManager = list.first?.manager ?? ""
            }
            managers = list
        } catch {
            if !Task.isCancelled { managerError = message(error) }
        }
    }

    var exactTarget: ToolPackage? {
        let name = exactPackage.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !name.isEmpty, managers?.contains(where: { $0.manager == exactManager }) == true else { return nil }
        return ToolPackage(manager: exactManager, package: name)
    }

    private(set) var progress: String?
    private(set) var actionError: String?
    private(set) var confirmation: String?
    private var pending: (target: ToolPackage, id: UUID)?
    var canResume: Bool { pending != nil && progress == nil }
    var busy: Bool { progress != nil || pending != nil }

    func submit(_ option: ToolSearchOption) async {
        let action = action(for: option)
        guard option.activeOnNode, action.canSubmit, !busy else { return }
        await perform(option.id, adopt: action == .adopt)
    }

    func installExact() async {
        guard let target = exactTarget, !busy else { return }
        await perform(target, adopt: false)
        if confirmation != nil, exactTarget == target { exactPackage = "" }
    }

    private func perform(_ target: ToolPackage, adopt: Bool) async {
        clearFeedback()
        progress = adopt ? "Adopting…" : "Requesting installation…"
        defer { progress = nil }
        do {
            if adopt {
                try await hub.adoptTool(target)
                outcomes[target] = .installed
                confirmation = "Adopted. Orbit now manages this package."
            } else if let operation = try await hub.installTool(target) {
                try await follow(operation, target: target)
            } else {
                confirmation = "App enrolled for delivery."
            }
        } catch {
            actionError = message(error)
        }
    }

    func resume() async {
        guard let pending, progress == nil else { return }
        clearFeedback()
        progress = "Checking installation…"
        defer { progress = nil }
        do {
            try await follow(hub.toolOperation(pending.id), target: pending.target)
            if exactTarget == pending.target { exactPackage = "" }
        } catch {
            actionError = message(error)
        }
    }

    private func follow(_ initial: ToolOperation, target: ToolPackage) async throws {
        var operation = initial
        while operation.status == .queued || operation.status == .running {
            pending = (target, operation.id)
            progress = operation.status == .queued ? "Installation queued…" : "Installing…"
            try await sleep(.seconds(max(1, operation.pollAfterSeconds ?? 2)))
            operation = try await hub.toolOperation(operation.id)
        }
        pending = nil
        if let failure = operation.failure {
            if operation.status == .failed { outcomes[target] = .retry }
            throw failure
        }
        // Only the existing agent snapshot stream populates OrbitState.tools.
        outcomes[target] = .installed
        confirmation = "Installed. Orbit Agent will refresh the Tools list."
    }

    func dismissFeedback() {
        if canResume { pending = nil }
        clearFeedback()
    }

    private func clearFeedback() {
        actionError = nil
        confirmation = nil
    }

    private(set) var scope: ToolPreferenceScope = .mac
    private(set) var preferences: ToolPreferences?
    private(set) var priority: [String] = []
    private(set) var muted: Set<String> = []
    private(set) var preferenceError: String?
    private(set) var saving = false

    func loadPreferences(_ scope: ToolPreferenceScope) async {
        guard !saving, !Task.isCancelled else { return }
        self.scope = scope
        preferences = nil
        preferenceError = nil
        do {
            let settings = try await hub.toolPreferences(scope)
            guard !Task.isCancelled, self.scope == scope else { return }
            apply(settings)
        } catch {
            if !Task.isCancelled, self.scope == scope { preferenceError = message(error) }
        }
    }

    private func apply(_ settings: ToolPreferences) {
        preferences = settings
        priority = settings.rankedManagers
        muted = Set(settings.muted)
    }

    func move(_ manager: String, by offset: Int) {
        guard !saving, let index = priority.firstIndex(of: manager), priority.indices.contains(index + offset) else {
            return
        }
        priority.swapAt(index, index + offset)
    }

    func toggleMute(_ manager: String) {
        guard !saving, priority.contains(manager) else { return }
        if !muted.insert(manager).inserted { muted.remove(manager) }
    }

    var edited: Bool {
        guard let preferences else { return false }
        return priority != preferences.rankedManagers || muted != Set(preferences.muted)
    }

    func savePreferences(reset: Bool = false) async {
        guard !saving, preferences != nil else { return }
        saving = true
        preferenceError = nil
        defer { saving = false }
        do {
            if reset {
                apply(try await hub.resetToolPreferences(scope))
            } else {
                apply(
                    try await hub.setToolPreferences(scope, priority: priority, muted: priority.filter(muted.contains)))
            }
        } catch {
            preferenceError = message(error)
        }
    }

    private func message(_ error: Error) -> String {
        (error as? AgentClientError)?.errorDescription ?? "The Hub request failed. Please try again."
    }
}
