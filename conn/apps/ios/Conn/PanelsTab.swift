import Observation
import SwiftUI

// MARK: - PanelsModel

/// The Orbit web panels this iPhone may open: the bound profile's enabled registrations that opt
/// in to mobile with a numeric source Project (`conn-ffi` `mobile_panels`), loaded straight from
/// their private HTTPS routes over WireGuard. iOS bundles no panel files and runs no local server.
@MainActor
@Observable
final class PanelsModel {
    enum State: Equatable {
        case loading
        case loaded
        /// No profile is bound to this device.
        case unbound
        case failed(String)
    }

    private(set) var state: State = .loading
    private(set) var profileId: Int64?
    /// Every mobile registration of the bound profile, in profile order.
    private(set) var registrations: [FfiOrbitPanel] = []
    /// The Project a panel that needs one runs for: the numeric ID of its source Orbit Project.
    var projectContext: Int64? {
        didSet { UserDefaults.standard.set(projectContext.map(NSNumber.init(value:)), forKey: Self.projectKey) }
    }

    @ObservationIgnored private var orbit: OrbitCore?
    @ObservationIgnored private var request: UInt64 = 0
    @ObservationIgnored private var loadTask: Task<Void, Never>?
    @ObservationIgnored private let loader: (@Sendable () async throws -> FfiOrbitBoundProfile?)?
    @ObservationIgnored private let sender: PanelBridgeSend?
    @ObservationIgnored private let hostActionAuthorizer: PanelHostActionAuthorize?
    private static let projectKey = "panels.projectContext"
    /// The Tasks panel's registration ID. The Tasks tab hosts it, so the Panels tab does not list it.
    static let tasksPanelId = WorkspaceStartup.tasksPanelId

    /// Tests pass a profile loader and a bridge in place of Orbit.
    init(loader: (@Sendable () async throws -> FfiOrbitBoundProfile?)? = nil, send: PanelBridgeSend? = nil,
         authorizeHostAction: PanelHostActionAuthorize? = nil) {
        self.loader = loader
        self.sender = send
        self.hostActionAuthorizer = authorizeHostAction
        projectContext = (UserDefaults.standard.object(forKey: Self.projectKey) as? NSNumber)?.int64Value
    }

    /// The panels to list for `query`: HTTPS registrations whose Project need is met.
    func visible(query: String = "") -> [FfiOrbitPanel] {
        let panels = Self.eligible(registrations, projectContext: projectContext)
        let query = query.trimmingCharacters(in: .whitespaces)
        guard !query.isEmpty else { return panels }
        return panels.filter { $0.name.localizedCaseInsensitiveContains(query) || ($0.orbitProject ?? "").localizedCaseInsensitiveContains(query) }
    }

    /// The panels the Panels tab lists for `query`: every visible one but the Tasks panel.
    func listed(query: String = "") -> [FfiOrbitPanel] {
        visible(query: query).filter { $0.id != Self.tasksPanelId }
    }

    /// A registration the phone may show: an HTTPS route (no loopback `http` dev route), and, when
    /// it needs a Project, the chosen Project is its own source Project.
    static func eligible(_ panels: [FfiOrbitPanel], projectContext: Int64?) -> [FfiOrbitPanel] {
        panels.filter { panel in
            PanelNavigationPolicy(route: panel.url) != nil && panel.orbitProjectId > 0
                && (!panel.needsProject || panel.orbitProjectId == projectContext)
        }
    }

    /// The source Projects of the registrations, for the Project context menu.
    var projects: [(id: Int64, name: String)] {
        var seen = Set<Int64>()
        return registrations.compactMap { panel in
            guard panel.orbitProjectId > 0, seen.insert(panel.orbitProjectId).inserted else { return nil }
            return (panel.orbitProjectId, panel.orbitProject ?? "Project \(panel.orbitProjectId)")
        }
    }

    /// The listed panel `id`, or `nil` once it is gone, disabled, out of context or unbound.
    func panel(id: String) -> FfiOrbitPanel? {
        visible().first { $0.id == id }
    }

    /// The tab or a panel came on screen.
    func appear() {
        loadTask?.cancel()
        loadTask = Task { [weak self] in await self?.refresh() }
    }

    func disappear() {
        loadTask?.cancel()
        loadTask = nil
    }

    /// Reads the bound profile again. Only the newest read applies; a cancelled or superseded one
    /// changes nothing. A failure keeps the last list.
    func refresh() async {
        request &+= 1
        let current = request
        do {
            let bound = try await readBoundProfile()
            guard current == request, !Task.isCancelled else { return }
            if let bound {
                profileId = bound.profile.id
                registrations = bound.settings.mobilePanels
                state = .loaded
            } else {
                profileId = nil
                registrations = []
                state = .unbound
            }
        } catch {
            guard current == request, !Task.isCancelled else { return }
            if state != .loaded { state = .failed("Orbit is unavailable. Pull to try again.") }
        }
    }

    /// What a panel page's bridge sends through.
    var send: PanelBridgeSend {
        if let sender { return sender }
        let orbit = orbitCore()
        return { request in
            guard let orbit else { throw FfiPanelBridgeError.Unavailable }
            return try await orbit.panelBridgeSend(request: request)
        }
    }

    /// What authorizes a panel page's host actions (`openTaskAgent`): Rust binds each to the
    /// registration, profile, bridge grant, route and origin, as it binds a request.
    var authorizeHostAction: PanelHostActionAuthorize {
        if let hostActionAuthorizer { return hostActionAuthorizer }
        let orbit = orbitCore()
        return { request in
            guard let orbit else { throw FfiPanelBridgeError.Unavailable }
            try await orbit.panelBridgeAuthorizeHostAction(request: request)
        }
    }

    private func readBoundProfile() async throws -> FfiOrbitBoundProfile? {
        if let loader { return try await loader() }
        guard let orbit = orbitCore() else { throw FfiPanelBridgeError.Unavailable }
        return try await orbit.boundProfile()
    }

    private func orbitCore() -> OrbitCore? {
        if let orbit { return orbit }
        #if DEBUG && targetEnvironment(simulator)
        let gateway = ProcessInfo.processInfo.environment["CONN_TEST_TASK_GATEWAY"]
        #else
        let gateway: String? = nil
        #endif
        orbit = try? OrbitCore(gatewayUrl: gateway)
        return orbit
    }
}

// MARK: - PanelsTabView

struct PanelsTabView: View {
    @Bindable var model: PanelsModel
    let searchQuery: String
    @Environment(\.connTheme) private var theme

    var body: some View {
        ScrollView {
            LazyVStack(spacing: 0) { content }
                .padding(.top, 8)
        }
        .refreshable { await model.refresh() }
        .background(theme.background)
        .scrollEdgeEffectStyle(.soft, for: .top)
        .scrollEdgeEffectHidden(true, for: .bottom)
    }

    @ViewBuilder
    private var content: some View {
        switch model.state {
        case .loading:
            ProgressView().padding(.top, 40).accessibilityIdentifier("panels.loading")
        case .unbound:
            notice("No profile", "Bind this iPhone to an Orbit profile to see its panels.", id: "panels.unbound")
        case let .failed(text):
            notice("Panels unavailable", text, id: "panels.error")
        case .loaded:
            let panels = model.listed(query: searchQuery)
            if panels.isEmpty {
                notice("No panels", model.registrations.allSatisfy { $0.id == PanelsModel.tasksPanelId }
                       ? "No panel in this profile opts in to iPhone."
                       : "Choose a Project to see the panels that need one.", id: "panels.empty")
            } else {
                ForEach(panels, id: \.id) { panel in
                    NavigationLink(value: WorkspaceRoute.panel(panel.id)) { PanelRowView(panel: panel) }
                        .buttonStyle(.plain)
                }
            }
        }
    }

    private func notice(_ title: String, _ detail: String, id: String) -> some View {
        VStack(spacing: 4) {
            Text(title).font(.system(size: 16, weight: .medium)).foregroundStyle(theme.foreground)
            Text(detail).font(.system(size: 15)).foregroundStyle(theme.mutedForeground)
        }
        .multilineTextAlignment(.center)
        .frame(maxWidth: .infinity)
        .padding(.horizontal, 32)
        .padding(.vertical, 40)
        .accessibilityElement(children: .combine)
        .accessibilityIdentifier(id)
    }
}

struct PanelRowView: View {
    let panel: FfiOrbitPanel
    @Environment(\.connTheme) private var theme

    var body: some View {
        HStack(spacing: 12) {
            ThreadGlyph(name: "work-globe", size: 20).foregroundStyle(theme.mutedForeground)
            VStack(alignment: .leading, spacing: 2) {
                Text(panel.name).font(.system(size: 16, weight: .medium)).foregroundStyle(theme.foreground)
                Text([panel.orbitProject, URL(string: panel.url)?.host(), panel.previewActive ? "Preview" : nil]
                    .compactMap { $0 }.joined(separator: " · "))
                    .font(.system(size: 13)).foregroundStyle(theme.mutedForeground).lineLimit(1)
            }
            Spacer(minLength: 0)
            ThreadGlyph(name: "chevron-right", size: 16).foregroundStyle(theme.mutedForeground)
        }
        .padding(.horizontal, 20)
        .padding(.vertical, 12)
        .contentShape(Rectangle())
        .accessibilityElement(children: .combine)
        .accessibilityIdentifier("panels.row.\(panel.id)")
    }
}

/// The Project context menu: which source Project panels that need one run for.
struct PanelProjectMenu: View {
    @Bindable var model: PanelsModel

    var body: some View {
        Menu {
            Picker("Project", selection: $model.projectContext) {
                Text("No Project").tag(Int64?.none)
                ForEach(model.projects, id: \.id) { project in
                    Text(project.name).tag(Int64?.some(project.id))
                }
            }
        } label: {
            WorkspaceFilterIcon()
        }
        .accessibilityLabel("Choose a Project for panels")
        .accessibilityIdentifier("panels.projectMenu")
    }
}

// MARK: - PanelHostView

/// One registered panel, pushed from the Panels tab. When the registration disappears (disabled,
/// changed Project need, profile unbound) the web view is dismantled, which revokes its bridge.
///
/// A pull request panel may hand its code to the native review (`openPullRequestCode`). The
/// native view is pushed above this one: the web view, its document and its scroll position stay
/// as they were, so Back returns to the same place in the panel. A Tasks panel's authorized
/// `openTaskAgent` goes to `onTaskAgent`, which pushes the agent's thread the same way.
///
/// The Tasks tab embeds the Tasks panel (`embedded`): the workspace's navigation bar keeps its
/// own title and reload button (`reloadRequest`), and a registration that is missing, disabled,
/// out of context or unbound shows why the tab cannot open it.
struct PanelHostView: View {
    let panelId: String
    @Bindable var model: PanelsModel
    /// The workspace's store; a handoff opens on it or a linked environment it already holds.
    var store: CoreStore?
    /// Opens an authorized task agent's native thread above this panel; `nil` refuses them.
    var onTaskAgent: (@MainActor (TaskAgentHandoff) -> Void)?
    /// Shown as a workspace tab rather than pushed: no title or toolbar of its own.
    var embedded = false
    /// Bumped by the embedding view's reload button.
    var reloadRequest = 0
    @State private var codeHandoff: PullRequestCodeHandoff?
    @Environment(\.connTheme) private var theme
    @State private var loadState: PanelLoadState = .loading
    @State private var reloadToken = 0

    var body: some View {
        Group {
            if let panel = model.panel(id: panelId), let profileId = model.profileId {
                ZStack {
                    PanelWebView(
                        panel: panel, profileId: profileId, send: model.send, reloadToken: reloadToken &+ reloadRequest,
                        onState: { state in Task { @MainActor in loadState = state } },
                        onRegistrationInvalid: { Task { await model.refresh() } },
                        onPullRequestCode: store == nil ? nil : { @MainActor handoff in codeHandoff = handoff },
                        authorizeHostAction: model.authorizeHostAction,
                        onTaskAgent: onTaskAgent
                    )
                    // Only a pushed panel runs under the home indicator; an embedded one (the Tasks tab)
                    // keeps the bottom safe area so it never covers the tab bar or takes its touches.
                    .ignoresSafeArea(edges: embedded ? [] : .bottom)
                    overlay
                }
                .navigationTitle(embedded ? "" : panel.name)
                .toolbar {
                    if !embedded {
                        ToolbarItem(placement: .topBarTrailing) {
                            Button { reloadToken &+= 1 } label: { ThreadGlyph(name: "refresh", size: 20) }
                                .accessibilityLabel("Reload panel").accessibilityIdentifier("panel.reload")
                        }
                    }
                }
            } else if embedded {
                embeddedUnavailable
            } else {
                Text(model.state == .loading ? "Loading…" : "This panel is no longer available.")
                    .font(.system(size: 15)).foregroundStyle(theme.mutedForeground)
                    .frame(maxWidth: .infinity, maxHeight: .infinity)
                    .accessibilityIdentifier("panel.unavailable")
            }
        }
        .navigationBarTitleDisplayMode(.inline)
        .background(theme.background.ignoresSafeArea())
        .task { await model.refresh() }
        .navigationDestination(item: $codeHandoff) { handoff in
            PullRequestCodeHandoffView(store: store?.connectedStore(environmentId: handoff.environmentId), handoff: handoff)
        }
    }

    /// Why the Tasks tab shows no panel, with pull to read the profile again.
    @ViewBuilder
    private var embeddedUnavailable: some View {
        let reason = Self.unavailableReason(state: model.state, registration: model.registrations.first { $0.id == panelId })
        ScrollView {
            if let reason {
                VStack(spacing: 4) {
                    Text(reason.title).font(.system(size: 16, weight: .medium)).foregroundStyle(theme.foreground)
                    Text(reason.detail).font(.system(size: 15)).foregroundStyle(theme.mutedForeground)
                }
                .multilineTextAlignment(.center)
                .frame(maxWidth: .infinity)
                .padding(.horizontal, 32)
                .padding(.vertical, 40)
                .accessibilityElement(children: .combine)
                .accessibilityIdentifier("tasks.unavailable")
            } else {
                ProgressView().padding(.top, 40).frame(maxWidth: .infinity).accessibilityIdentifier("tasks.loading")
            }
        }
        .refreshable { await model.refresh() }
    }

    /// The title and detail the Tasks tab shows when it cannot open its panel; `nil` while the
    /// first profile read runs.
    static func unavailableReason(state: PanelsModel.State, registration: FfiOrbitPanel?) -> (title: String, detail: String)? {
        switch state {
        case .loading: return nil
        case .unbound: return ("No profile", "Bind this iPhone to an Orbit profile to see its tasks.")
        case let .failed(text): return ("Tasks unavailable", text)
        case .loaded:
            guard let registration else {
                return ("Tasks unavailable", "This profile has no Tasks panel enabled for iPhone.")
            }
            if PanelNavigationPolicy(route: registration.url) == nil || registration.orbitProjectId <= 0 {
                return ("Tasks unavailable", "This profile’s Tasks panel has no private HTTPS route for iPhone.")
            }
            return ("Tasks unavailable", "Choose the Tasks panel’s Project in the Panels tab to see its tasks.")
        }
    }

    @ViewBuilder
    private var overlay: some View {
        switch loadState {
        case .loading: ProgressView().accessibilityIdentifier("panel.loading")
        case .loaded: EmptyView()
        case let .failed(text):
            Text(text).font(.system(size: 15)).foregroundStyle(theme.mutedForeground)
                .multilineTextAlignment(.center).padding(32)
                .frame(maxWidth: .infinity, maxHeight: .infinity)
                .background(theme.background)
                .accessibilityIdentifier("panel.error")
        }
    }
}
