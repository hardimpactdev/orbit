// Where a cold launch opens the workspace. Pure Swift with no DesignKit or SwiftUI, so
// scripts/test_workspace_startup.py builds and runs it on its own (workspace_startup_check/).

/// A root section of the workspace's tab bar.
enum WorkspaceTab: String, Hashable, CaseIterable {
    case threads
    case tasks
    case pullRequests
    case panels

    var searchPlaceholder: String {
        switch self {
        case .threads: "Search threads"
        case .tasks: "Search tasks"
        case .pullRequests: "Search pull requests"
        case .panels: "Search panels"
        }
    }
}

/// The cold-launch rules: the workspace always opens on its tab shell with the tab bar visible.
///
/// - A launch opens on Threads. The last tab is not restored, so a launch never reopens on the
///   hosted Tasks panel the user may have been stuck in.
/// - A saved route is pushed again on launch, except the Tasks panel (`tasks-addon`): it is a
///   tab, and pushed full-screen it would cover the tab bar.
/// - UI tests can name the launch tab (`--test-selected-tab=<tab>`) and a saved route
///   (`--test-saved-route=panel:<id>`) to drive both rules.
enum WorkspaceStartup {
    /// The registration ID of the hosted Tasks panel (`PanelsModel.tasksPanelId`).
    static let tasksPanelId = "tasks-addon"
    static let selectedTabArgument = "--test-selected-tab="
    static let savedRouteArgument = "--test-saved-route="

    /// The tab a cold launch shows: Threads, or a known tab a test argument names.
    static func initialTab(arguments: [String]) -> WorkspaceTab {
        value(of: selectedTabArgument, in: arguments).flatMap(WorkspaceTab.init(rawValue:)) ?? .threads
    }

    /// The panel ID of a `--test-saved-route=panel:<id>` argument, or nil.
    static func testSavedPanel(arguments: [String]) -> String? {
        guard let route = value(of: savedRouteArgument, in: arguments), route.hasPrefix("panel:") else { return nil }
        let id = String(route.dropFirst("panel:".count))
        return id.isEmpty ? nil : id
    }

    /// Whether a saved route naming `panelId` (nil for a route that is not a panel) is pushed
    /// again on launch.
    static func restores(panelId: String?) -> Bool {
        panelId != tasksPanelId
    }

    /// The navigation path a launch starts with for a saved route: the route, or empty when there
    /// is none or it must not be pushed (`panelId` reads a route's panel registration ID).
    static func restoredPath<Route>(_ route: Route?, panelId: (Route) -> String?) -> [Route] {
        guard let route, restores(panelId: panelId(route)) else { return [] }
        return [route]
    }

    private static func value(of prefix: String, in arguments: [String]) -> String? {
        arguments.last { $0.hasPrefix(prefix) }.map { String($0.dropFirst(prefix.count)) }
    }
}
