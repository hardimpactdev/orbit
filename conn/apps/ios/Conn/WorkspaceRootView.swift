import DesignKit
import SwiftUI

enum WorkspaceTab: String, Hashable {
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

private enum WorkspaceSelection: Hashable {
    case section(WorkspaceTab)
    case search
}

enum WorkspaceRoute: Hashable, Codable {
    case pullRequest(PullRequestRow)
    /// A pull request opened from a thread of a linked environment (`scope`).
    case scopedPullRequest(PullRequestRow, scope: String)
    case thread(String, scope: String)
    case newThreadDraft(projectId: String?, title: String, scope: String = "", prompt: String = "")
    /// A registered Orbit panel, by registration ID.
    case panel(String)
}

struct WorkspaceRootView: View {
    @Bindable var store: CoreStore
    @Environment(\.connTheme) private var theme

    @AppStorage("workspace.selectedTab") private var selectedTab: WorkspaceTab = .threads
    @State private var navigationPath: [WorkspaceRoute] = []
    /// The next pending link was tapped inside a thread: push it instead of replacing the stack.
    @State private var pushNextLink = false
    @State private var restoredEnvironment: String?
    @Environment(\.scenePhase) private var scenePhase
    @State private var showingSettings = false
    @State private var isSearching = false
    @State private var focusOnSearchEntry = false
    @State private var searchQuery = ""
    @State private var selectedProjectFilter: String? = nil
    @State private var environmentFilter: String?
    @State private var settledExpanded = false
    @State private var pullRequests = WorkspacePullRequests()
    @State private var panels = PanelsModel()
    /// Bumped by the Tasks tab's reload button.
    @State private var tasksReload = 0
    /// Orbit's realtime notices while the Tasks, Pull requests or Panels list is on screen: pull
    /// request changes reach the Pull requests tab and a profile change reads the panels again.
    @State private var realtime: OrbitRealtimeFollower?
    @FocusState private var searchFocused: Bool

    /// Conn mobile's `WorkspacePhoneBar`: the navigation bottom toolbar holds the settings button,
    /// the tab switcher and the new-thread button, separated by flexible spacers. UIKit draws all of
    /// its glass, so the circles and the switcher share one material, size and centre line.
    @ToolbarContentBuilder
    private var workspaceToolbar: some ToolbarContent {
        ToolbarItem(placement: .bottomBar) {
            Button { showingSettings = true } label: {
                ThreadGlyph(name: "more-horizontal", size: 22).foregroundStyle(theme.primary)
            }
            .accessibilityLabel("Open settings").accessibilityIdentifier("workspace.settingsButton")
        }
        ToolbarSpacer(.flexible, placement: .bottomBar)
        // The segmented control draws its own glass track; the toolbar's shared glass behind it
        // made a second, outer pill.
        ToolbarItem(placement: .bottomBar) { workspaceSwitcher }
            .sharedBackgroundVisibility(.hidden)
        ToolbarSpacer(.flexible, placement: .bottomBar)
        ToolbarItem(placement: .bottomBar) {
            Button { navigationPath.append(.newThreadDraft(projectId: nil, title: "General")) } label: {
                ThreadGlyph(name: "add", size: 22).foregroundStyle(theme.primary)
            }
            .disabled(store.showsOffline)
            .accessibilityLabel("New chat").accessibilityIdentifier("inbox.newThreadButton")
        }
    }

    /// The root screens keep the system navigation bar, as a thread does, so a push or pop never
    /// hides or shows it: its glass and soft edge stay put and only these items cross-fade.
    @ToolbarContentBuilder
    private var rootHeader: some ToolbarContent {
        ToolbarItem(placement: .principal) {
            let header = rootTitle
            NavigationHeaderTitle(title: header.title, subtitle: header.subtitle, subtitleID: header.subtitleID)
        }
        ToolbarItem(placement: .topBarTrailing) { rootFilter }
            .sharedBackgroundVisibility(.hidden)
    }

    /// What the lists show: the search query only while searching.
    private var listQuery: String { isSearching ? searchQuery : "" }

    private var rootTitle: (title: String, subtitle: String?, subtitleID: String) {
        switch selectedTab {
        case .threads:
            let owners = InboxView.owners(store, environmentFilter: environmentFilter)
            let count = InboxView.rows(
                owners: owners, projectFilter: selectedProjectFilter, query: listQuery,
                attention: store.rolledUpAttention
            ).count
            return ("Threads", "\(count) \(count == 1 ? "thread" : "threads")", "inbox.threadCount")
        case .tasks:
            return ("Tasks", nil, "tasks.subtitle")
        case .pullRequests:
            let selected = pullRequests.selected(query: listQuery)
            let running = selected.filter { $0.status == "Checks running" }.count
            return ("Pull Requests", "\(selected.count) open · \(running) in progress", "pr.subtitle")
        case .panels:
            let count = panels.listed(query: listQuery).count
            return ("Panels", panels.state == .loaded ? "\(count) \(count == 1 ? "panel" : "panels")" : nil, "panels.subtitle")
        }
    }

    @ViewBuilder
    private var rootFilter: some View {
        switch selectedTab {
        case .threads:
            InboxFilterMenu(store: store, environmentFilter: $environmentFilter, selectedProjectFilter: $selectedProjectFilter)
        case .tasks:
            if panels.panel(id: PanelsModel.tasksPanelId) != nil {
                Button { tasksReload &+= 1 } label: {
                    ThreadGlyph(name: "refresh", size: 19)
                        .foregroundStyle(theme.foreground).frame(width: 44, height: 44)
                        .glassEffect(.regular.interactive(), in: .circle)
                }
                .buttonStyle(.plain)
                .accessibilityLabel("Reload tasks")
                .accessibilityIdentifier("tasks.reload")
            }
        case .pullRequests:
            PullRequestFilterMenu(model: pullRequests, searchQuery: listQuery)
        case .panels:
            PanelProjectMenu(model: panels)
        }
    }

    /// Mobile's switcher: 48pt tall with 4pt above and below, 64pt per item, 22pt icons; the selected
    /// item sits in a capsule of the text colour at 12% with its icon in the accent foreground.
    private var workspaceSwitcher: some View {
        // iOS 26's segmented control: its Liquid Glass thumb lifts and magnifies under the finger,
        // the tab bar's lens, while sitting in the bottom toolbar between the two circles.
        Picker("Workspace", selection: selection) {
            segmentIcon("thread", "Threads").tag(WorkspaceSelection.section(.threads))
            segmentIcon("checklist", "Tasks").tag(WorkspaceSelection.section(.tasks))
            segmentIcon("pull-request", "Pull requests").tag(WorkspaceSelection.section(.pullRequests))
            segmentIcon("work-globe", "Panels").tag(WorkspaceSelection.section(.panels))
            segmentIcon("search", "Search").tag(WorkspaceSelection.search)
        }
        .pickerStyle(.segmented)
        .controlSize(.extraLarge)
        .frame(width: 280)
        .accessibilityIdentifier("workspace.switcher")
    }

    /// A segment's icon: the lab's 24-unit glyph drawn at 22pt as a template image, as a segmented
    /// control needs a plain image.
    private func segmentIcon(_ glyph: String, _ title: String) -> some View {
        let size = CGSize(width: 22, height: 22)
        let image = UIImage(named: "thread-" + glyph).map { source in
            UIGraphicsImageRenderer(size: size).image { _ in source.draw(in: CGRect(origin: .zero, size: size)) }
                .withRenderingMode(.alwaysTemplate)
        } ?? UIImage()
        image.accessibilityLabel = title
        return Image(uiImage: image).accessibilityLabel(title)
    }

    /// Lab `.m-wsbar-circle`: a 48pt glass circle with a 20pt glyph in the primary colour.
    private func footerAction(_ glyph: String, label: String, id: String, size: CGFloat = 48, action: @escaping () -> Void) -> some View {
        Button(action: action) {
            // 26pt so the drawn ⋯ and + match the tabs' icons (about 18pt of ink at 22pt there).
            ThreadGlyph(name: glyph, size: 26)
                .foregroundStyle(theme.primary)
                .frame(width: size, height: size).contentShape(Circle())
        }.buttonStyle(.plain).glassEffect(.regular.interactive(), in: .circle)
            .accessibilityLabel(label).accessibilityIdentifier(id)
    }

    var body: some View {
        NavigationStack(path: $navigationPath) {
            // The system tab bar stays hidden; the bottom toolbar (`workspaceToolbar`) switches tabs.
            TabView(selection: selection) {
                Tab(value: WorkspaceSelection.section(.threads)) { section(.threads) } label: { EmptyView() }
                Tab(value: WorkspaceSelection.section(.tasks)) { section(.tasks) } label: { EmptyView() }
                Tab(value: WorkspaceSelection.section(.pullRequests)) { section(.pullRequests) } label: { EmptyView() }
                Tab(value: WorkspaceSelection.section(.panels)) { section(.panels) } label: { EmptyView() }
                Tab(value: WorkspaceSelection.search) { section(selectedTab, query: searchQuery) } label: { EmptyView() }
            }
            .tabViewStyle(.tabBarOnly)
            .navigationBarTitleDisplayMode(.inline)
            .toolbar { rootHeader }
            .toolbar { if !isSearching { workspaceToolbar } }
            .toolbar(isSearching ? .hidden : .visible, for: .bottomBar)
            .navigationDestination(for: WorkspaceRoute.self) { route in
                switch route {
                case let .pullRequest(row):
                    PullRequestRecord(store: store, row: row)
                case let .scopedPullRequest(row, scope):
                    if let owner = scope.isEmpty ? store : store.linked[scope] {
                        PullRequestRecord(store: owner, row: row)
                    }
                case let .thread(threadId, scope):
                    threadDestination(threadId: threadId, scope: scope)
                case let .panel(id):
                    PanelHostView(panelId: id, model: panels, store: store, onTaskAgent: { openTaskAgent($0) })
                case let .newThreadDraft(projectId, title, scope, prompt):
                    if let owner = scope.isEmpty ? store : store.linked[scope] {
                    NewThreadDraftView(
                        store: owner,
                        initialProjectId: projectId,
                        initialProjectTitle: title,
                        initialPrompt: prompt,
                        onCreated: { newThreadId in
                            navigationPath = [.thread(newThreadId, scope: scope)]
                        }
                    )
                    }
                }
            }
        }
        .sheet(isPresented: $showingSettings) {
            SettingsRootSheet(store: store)
                .presentationDetents([.large])
        }
        .onAppear {
            showPendingLink()
        }
        .task(id: scenePhase == .active && store.status == .connected ? store.environmentId : nil) {
            guard scenePhase == .active, store.status == .connected else { return }
            while !Task.isCancelled {
                await store.discoverLinked()
                do { try await Task.sleep(for: .seconds(60)) } catch { return }
            }
        }
        .task(id: store.environmentId) {
            guard let environment = store.environmentId, restoredEnvironment != environment else { return }
            let switching = restoredEnvironment != nil
            restoredEnvironment = environment
            if switching { navigationPath = [] }
            guard navigationPath.isEmpty, store.pendingLink == nil,
                  let data = UserDefaults.standard.data(forKey: "workspace.route." + environment),
                  let route = try? JSONDecoder().decode(WorkspaceRoute.self, from: data) else { return }
            if case let .thread(_, scope) = route, !scope.isEmpty && store.linked[scope] == nil { return }
            navigationPath = [route]
        }
        .onChange(of: navigationPath) { _, path in
            if isSearching && !path.isEmpty { searchFocused = false }
            let activeLinkedScope: String? = path.reversed().compactMap { route in
                if case let .thread(_, scope) = route, !scope.isEmpty { return scope }
                return nil
            }.first
            store.setViewedLinkedScope(activeLinkedScope)
            guard let environment = restoredEnvironment, environment == store.environmentId else { return }
            let key = "workspace.route." + environment
            guard let route = path.last else { UserDefaults.standard.removeObject(forKey: key); return }
            if case .newThreadDraft = route { return }
            if let data = try? JSONEncoder().encode(route) { UserDefaults.standard.set(data, forKey: key) }
        }
        .onChange(of: selectedTab != .threads && navigationPath.isEmpty && scenePhase == .active, initial: true) { _, visible in
            followRealtime(visible)
        }
        .onChange(of: selectedTab == .panels && navigationPath.isEmpty, initial: true) { _, visible in
            if visible { panels.appear() } else { panels.disappear() }
        }
        .task(id: selectedTab == .pullRequests && navigationPath.isEmpty ? (store.environmentId ?? "") : nil) {
            guard selectedTab == .pullRequests, navigationPath.isEmpty else { return }
            await pullRequests.load(store: store)
        }
        .onDisappear {
            followRealtime(false)
        }
        .onChange(of: store.pendingLink) { _, _ in showPendingLink() }
    }

    private var selection: Binding<WorkspaceSelection> {
        Binding(get: { isSearching ? .search : .section(selectedTab) }, set: { newValue in
            switch newValue {
            case .search:
                guard !isSearching else { return }
                focusOnSearchEntry = true
                isSearching = true
            case let .section(tab):
                searchFocused = false
                selectedTab = tab
                isSearching = false
                searchQuery = ""
            }
        })
    }

    private func section(_ tab: WorkspaceTab, query: String? = nil) -> some View {
        Group {
            switch tab {
            case .threads:
                InboxView(store: store, searchQuery: query ?? "", selectedProjectFilter: $selectedProjectFilter,
                          environmentFilter: $environmentFilter, settledExpanded: $settledExpanded) { threadId, scope in
                    if scope.isEmpty { store.openThread(threadId) }
                    else { store.linked[scope]?.openThread(threadId) }
                    navigationPath.append(.thread(threadId, scope: scope))
                }
            case .tasks:
                if query == nil {
                    PanelHostView(panelId: PanelsModel.tasksPanelId, model: panels, store: store,
                                  onTaskAgent: { openTaskAgent($0) }, embedded: true, reloadRequest: tasksReload)
                } else {
                    // One Tasks page only: search the board inside the panel.
                    Text("Search tasks in the Tasks panel.")
                        .font(.system(size: 15)).foregroundStyle(theme.mutedForeground)
                        .frame(maxWidth: .infinity).padding(.vertical, 40)
                        .accessibilityIdentifier("tasks.searchUnavailable")
                }
            case .pullRequests: PullRequestsTabView(store: store, searchQuery: query ?? "", model: pullRequests)
            case .panels: PanelsTabView(model: panels, searchQuery: query ?? "")
            }
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        .background(theme.background.ignoresSafeArea())
        .tint(theme.primary)
        .toolbar(.hidden, for: .tabBar)
        .safeAreaInset(edge: .bottom, spacing: 0) {
            VStack(spacing: 8) {
                if store.showsOffline && !store.showsSavedConnectionAlert { OfflinePill(store: store) }
                if query != nil {
                    HStack(spacing: 8) {
                        // Lab `.ios-search-field`: 44pt capsule, 12 inset, 18pt glyph 6 from the text.
                        HStack(spacing: 6) {
                            ThreadGlyph(name: "search", size: 18).foregroundStyle(theme.mutedForeground)
                            TextField(tab.searchPlaceholder, text: $searchQuery)
                                .focused($searchFocused).submitLabel(.search)
                                .foregroundStyle(theme.foreground)
                                .accessibilityIdentifier("workspace.searchField")
                        }
                        .padding(.horizontal, 12).frame(height: 44)
                        .overlay(Capsule().strokeBorder(theme.border, lineWidth: 1))
                        .glassEffect(.regular, in: .capsule)
                        .onAppear {
                            guard focusOnSearchEntry else { return }
                            focusOnSearchEntry = false
                            searchFocused = true
                        }
                        footerAction("close", label: "Cancel search", id: "workspace.cancelSearch") {
                            selection.wrappedValue = .section(selectedTab)
                        }
                    }.padding(.horizontal, 24)
                }
            }.padding(.bottom, query == nil ? 8 : 0)
        }
    }

    /// Shows a thread from a `conn://thread/...` URL.
    /// A thread of the main store (`scope` empty) or of a linked one.
    @ViewBuilder
    private func threadDestination(threadId: String, scope: String) -> some View {
        if let owner = scope.isEmpty ? store : store.linked[scope] {
            let summary = owner.shell?.threads.first(where: { $0.id == threadId })
            let projectTitle = summary.flatMap { s in
                ProjectIdentity.thread(s, project: owner.shell?.projects.first(where: { $0.id == s.projectId })).label
            }
            ThreadView(
                store: owner,
                threadId: threadId,
                initialTitle: summary?.title ?? "Thread",
                initialProjectTitle: projectTitle,
                initialBranch: summary?.branch,
                initialSettled: summary?.settled ?? false,
                onOpenThread: { childId, environment in
                    if let environment, environment != owner.environmentId {
                        // Opened from a thread: push it, so Back returns to that thread.
                        pushNextLink = true
                        store.open(ThreadLink(environmentId: environment, threadId: childId))
                    } else {
                        navigationPath.append(.thread(childId, scope: scope))
                    }
                },
                onTemplate: { prompt in
                    let opened = owner.openThread
                    let openedProject = opened?.threadId == threadId ? opened?.projectId : nil
                    guard let projectId = openedProject ?? summary?.projectId else {
                        owner.lastError = "Could not find this thread’s project."
                        return
                    }
                    let title = owner.shell?.projects.first(where: { $0.id == projectId })?.title
                    navigationPath.append(.newThreadDraft(projectId: projectId, title: title ?? projectId, scope: scope, prompt: prompt))
                },
                onOpenPullRequest: { pr in
                    openPullRequest(pr, projectTitle: projectTitle, scope: scope)
                }
            )
        }
    }

    /// Opens a pull request from a thread's details, as the Pull requests tab does; one the
    /// server has not linked yet (no host) opens in the browser.
    private func openPullRequest(_ pr: FfiThreadPullRequest, projectTitle: String?, scope: String) {
        guard let host = pr.host else {
            if let url = URL(string: pr.url) { UIApplication.shared.open(url) }
            return
        }
        let author: PullRequestRow.Actor? = pr.author.map { PullRequestRow.Actor(login: $0) }
        let row = PullRequestRow(
            projectId: pr.projectId, projectTitle: projectTitle ?? "", host: host,
            repository: pr.repository, title: pr.title, url: pr.url,
            headBranch: pr.headBranch, baseBranch: pr.baseBranch, projectSlug: nil,
            number: Int(pr.number), isDraft: pr.state == .draft, additions: nil, deletions: nil,
            author: author, labels: nil, checksState: nil, updatedAt: pr.updatedAt
        )
        navigationPath.append(.scopedPullRequest(row, scope: scope))
    }

    /// Opens the native thread an authorized Tasks panel `openTaskAgent` names, pushed above the
    /// panel so Back returns to it with its document intact. An environment this app already
    /// holds opens at once on its own store (`scope`), never on another environment's. One it
    /// does not hold yet takes the same path as a tapped thread link: the user's tap connects it.
    /// Nothing here runs on a read or refresh, so a passive live-or-history check never wakes a
    /// sleeping Instance; the panel opens retained history itself and sends no action for it.
    private func openTaskAgent(_ handoff: TaskAgentHandoff) {
        let held = WorkspaceRootView.linkScope(
            for: handoff.environmentId,
            primary: (store.environmentId, store.fleetID),
            linked: store.linked.mapValues { (environmentId: $0.environmentId, fleetID: $0.fleetID) }
        )
        if let scope = held {
            navigationPath = Self.pushing(.thread(handoff.threadId, scope: scope), onto: navigationPath)
            return
        }
        pushNextLink = true
        store.open(ThreadLink(environmentId: handoff.environmentId, threadId: handoff.threadId))
    }

    /// The scope of the store that already holds `environmentId`: `""` for the primary store, a
    /// linked store's key, or `nil` when no store holds it.
    static func linkScope(
        for environmentId: String, primary: (environmentId: String?, fleetID: String?),
        linked: [String: (environmentId: String?, fleetID: String?)]
    ) -> String? {
        if primary.environmentId == environmentId || primary.fleetID == environmentId { return "" }
        if linked[environmentId] != nil { return environmentId }
        return linked.filter { $0.value.environmentId == environmentId || $0.value.fleetID == environmentId }
            .keys.sorted().first
    }

    /// `path` with `route` pushed on top: what is beneath, such as the panel, stays for Back.
    static func pushing(_ route: WorkspaceRoute, onto path: [WorkspaceRoute]) -> [WorkspaceRoute] {
        path.last == route ? path : path + [route]
    }

    /// Starts or stops following Orbit's realtime notices. Nothing here reads the task board.
    private func followRealtime(_ visible: Bool) {
        if visible {
            if realtime == nil {
                realtime = OrbitRealtimeFollower { [panels] in Task { await panels.refresh() } }
            }
            realtime?.start()
        } else {
            realtime?.stop()
        }
    }

    private func showPendingLink() {
        guard let link = store.consumePendingLink() else { return }
        showingSettings = false
        isSearching = false
        searchQuery = ""
        // A link pushed above an open screen or the Tasks tab keeps the root tab beneath it, so
        // Back all the way returns where the user came from (a panel or the Tasks tab, for a
        // task agent).
        if !pushNextLink { selectedTab = .threads }
        // An environment opened from a link is keyed by its id before it knows it.
        let scope = store.linked[link.environmentId] != nil
            ? link.environmentId
            : store.linked.first { $0.value.environmentId == link.environmentId }?.key ?? ""
        let route = WorkspaceRoute.thread(link.threadId, scope: scope)
        if pushNextLink {
            navigationPath = Self.pushing(route, onto: navigationPath)
        } else {
            navigationPath = [route]
        }
        pushNextLink = false
    }
}

/// A navigation bar title as the lab's `.m-header-title`: 17/22 semibold, and a 12/16 muted
/// subtitle under it, centred.
struct NavigationHeaderTitle: View {
    let title: String
    let subtitle: String?
    var subtitleID = ""
    @Environment(\.connTheme) private var theme

    var body: some View {
        VStack(spacing: 0) {
            Text(title).font(.system(size: 17, weight: .semibold)).lineHeight(.exact(points: 22))
                .accessibilityAddTraits(.isHeader)
            if let subtitle {
                Text(subtitle).font(.system(size: 12)).lineHeight(.exact(points: 16))
                    .foregroundStyle(theme.mutedForeground)
                    .accessibilityIdentifier(subtitleID)
            }
        }
        .lineLimit(1)
        .truncationMode(.tail)
        .foregroundStyle(theme.foreground)
    }
}

struct OfflinePill: View {
    /// The store whose session the pill reports; tapping shows its last state changes.
    var store: CoreStore?
    @State private var showsDetails = false

    var body: some View {
        Button { if store != nil { showsDetails = true } } label: {
            // Lab `OfflinePill`: a 14pt bolt 6 from 13pt medium text.
            HStack(spacing: 6) {
                ThreadGlyph(name: "bolt", size: 14)
                Text("Not connected")
            }
                .font(.system(size: 13, weight: .medium))
                .frame(height: 16)
                .foregroundStyle(Color(red: 0.16, green: 0.14, blue: 0.055))
                .padding(.horizontal, 12)
                .padding(.vertical, 6)
                .background(Color(red: 1, green: 0.83, blue: 0.30), in: Capsule())
        }
        .buttonStyle(.plain)
        .accessibilityHint(store == nil ? "" : "Shows the connection details")
        .sheet(isPresented: $showsDetails) {
            if let store { ConnectionDetailsSheet(store: store) }
        }
    }
}

/// Why the app shows "Not connected": the session's last state changes, to copy and send.
struct ConnectionDetailsSheet: View {
    let store: CoreStore
    @Environment(\.dismiss) private var dismiss

    private var text: String { store.sessionHistory.reversed().joined(separator: "\n\n") }

    var body: some View {
        NavigationStack {
            ScrollView {
                Text(text.isEmpty ? "No state changes recorded yet." : text)
                    .font(.system(size: 12, design: .monospaced))
                    .textSelection(.enabled)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .padding(16)
            }
            .navigationTitle("Connection details")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .topBarLeading) {
                    Button("Copy") { UIPasteboard.general.string = text }
                }
                ToolbarItem(placement: .topBarTrailing) { Button(role: .close) { dismiss() } }
            }
        }
        .presentationDetents([.medium, .large])
    }
}
