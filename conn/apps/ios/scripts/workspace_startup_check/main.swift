// Exercises Conn/WorkspaceStartup.swift on its own, without DesignKit or the app target:
//
//     xcrun swiftc -swift-version 6 ../../Conn/WorkspaceStartup.swift main.swift -o workspace-startup-check
//
// test_workspace_startup.py builds and runs it; it exits non-zero when any case fails.
import Foundation

/// A stand-in for `WorkspaceRoute`: the helper only reads a route's panel ID.
enum Route: Equatable {
    case thread(String)
    case panel(String)

    var panelId: String? {
        if case let .panel(id) = self { return id }
        return nil
    }
}

nonisolated(unsafe) var failures: [String] = []
func expect<T: Equatable>(_ actual: T, _ expected: T, _ name: String) {
    if actual != expected { failures.append("\(name): got \(actual), want \(expected)") }
}

// A cold launch opens on Threads, never on the last tab.
expect(WorkspaceStartup.initialTab(arguments: []), .threads, "no arguments")
expect(WorkspaceStartup.initialTab(arguments: ["Conn", "--reset-session"]), .threads, "unrelated arguments")
expect(WorkspaceStartup.initialTab(arguments: ["--test-selected-tab=tasks"]), .tasks, "test tab tasks")
expect(WorkspaceStartup.initialTab(arguments: ["--test-selected-tab=panels"]), .panels, "test tab panels")
expect(WorkspaceStartup.initialTab(arguments: ["--test-selected-tab=pullRequests"]), .threads, "retired pull requests tab")
expect(WorkspaceStartup.initialTab(arguments: ["--test-selected-tab=bogus"]), .threads, "unknown test tab")
expect(WorkspaceStartup.initialTab(arguments: ["--test-selected-tab="]), .threads, "empty test tab")
expect(WorkspaceStartup.initialTab(arguments: ["--test-selected-tab=panels", "--test-selected-tab=tasks"]), .tasks, "last test tab wins")

// The test saved-route argument names a panel.
expect(WorkspaceStartup.testSavedPanel(arguments: ["--test-saved-route=panel:tasks-addon"]), "tasks-addon", "saved tasks panel")
expect(WorkspaceStartup.testSavedPanel(arguments: ["--test-saved-route=panel:other"]), "other", "saved other panel")
expect(WorkspaceStartup.testSavedPanel(arguments: ["--test-saved-route=panel:"]), nil, "saved empty panel")
expect(WorkspaceStartup.testSavedPanel(arguments: ["--test-saved-route=thread:x"]), nil, "saved non-panel route")
expect(WorkspaceStartup.testSavedPanel(arguments: []), nil, "no saved route")

// A saved Tasks panel route is dropped; every other route is pushed again.
expect(WorkspaceStartup.tasksPanelId, "tasks-addon", "tasks panel id")
expect(WorkspaceStartup.restoredPath(Route.panel("tasks-addon"), panelId: \.panelId), [], "tasks panel route")
expect(WorkspaceStartup.restoredPath(Route.panel("other"), panelId: \.panelId), [.panel("other")], "other panel route")
expect(WorkspaceStartup.restoredPath(Route.thread("t1"), panelId: \.panelId), [.thread("t1")], "thread route")
expect(WorkspaceStartup.restoredPath(Route?.none, panelId: \.panelId), [], "no route")

// The tab bar holds Threads, Tasks and Panels (Search is its own tab); placeholders follow the tab.
expect(WorkspaceTab.allCases, [.threads, .tasks, .panels], "tabs")
expect(WorkspaceTab.allCases.map(\.searchPlaceholder),
       ["Search threads", "Search tasks", "Search panels"], "placeholders")

if failures.isEmpty {
    print("workspace-startup-check: ok")
} else {
    failures.forEach { print($0) }
    exit(1)
}
