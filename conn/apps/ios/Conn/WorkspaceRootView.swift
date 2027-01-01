import SwiftUI

enum WorkspaceTab: String, Hashable {
    case threads
    case tasks
    case pullRequests

    var searchPlaceholder: String {
        switch self {
        case .threads: "Search threads"
        case .tasks: "Search tasks"
        case .pullRequests: "Search pull requests"
        }
    }
}

private enum WorkspaceSelection: Hashable {
    case section(WorkspaceTab)
    case search
}

enum WorkspaceRoute: Hashable, Codable {
    case task(Int64)
    case pullRequest(PullRequestRow)
    /// A pull request opened from a thread of a linked environment (`scope`).
    case scopedPullRequest(PullRequestRow, scope: String)
    case thread(String, scope: String)
    case newThreadDraft(projectId: String?, title: String, scope: String = "", prompt: String = "")
}

struct WorkspaceRootView: View {
    @Bindable var store: CoreStore
    @Environment(\.connTheme) private var theme

    @AppStorage("workspace.selectedTab") private var selectedTab: WorkspaceTab = .threads
    @State private var navigationPath: [WorkspaceRoute] = []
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
    @State private var tasks: TasksModel
    @FocusState private var searchFocused: Bool

    init(store: CoreStore) {
        self.store = store
        _tasks = State(initialValue: TasksModel(hub: { try store.hubClient() }, realtime: store.realtime))
    }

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
            .disabled(!store.canStartGeneralThread)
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
            return ("Tasks", tasks.isLoaded ? tasks.view(query: listQuery).subtitle : nil, "tasks.subtitle")
        case .pullRequests:
            let selected = pullRequests.selected(query: listQuery)
            let running = selected.filter { $0.status == "Checks running" }.count
            return ("Pull Requests", "\(selected.count) open · \(running) in progress", "pr.subtitle")
        }
    }

    @ViewBuilder
    private var rootFilter: some View {
        switch selectedTab {
        case .threads:
            InboxFilterMenu(store: store, environmentFilter: $environmentFilter, selectedProjectFilter: $selectedProjectFilter)
        case .tasks:
            Menu {
                TaskLaneMenuItems(lanes: tasks.view(query: listQuery).lanes) { tasks.lane = $0 }
            } label: {
                WorkspaceFilterIcon()
            }
            .accessibilityLabel("Filter tasks")
            .accessibilityIdentifier("tasks.laneMenu")
        case .pullRequests:
            PullRequestFilterMenu(model: pullRequests, searchQuery: listQuery)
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
            segmentIcon("search", "Search").tag(WorkspaceSelection.search)
        }
        .pickerStyle(.segmented)
        .controlSize(.extraLarge)
        .frame(width: 256)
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
                Tab(value: WorkspaceSelection.search) { section(selectedTab, query: searchQuery) } label: { EmptyView() }
            }
            .tabViewStyle(.tabBarOnly)
            .navigationBarTitleDisplayMode(.inline)
            .toolbar { rootHeader }
            .toolbar { if !isSearching { workspaceToolbar } }
            .toolbar(isSearching ? .hidden : .visible, for: .bottomBar)
            // The peek sits above the task and never enters the restorable path.
            .navigationDestination(isPresented: store.agentPeek.isPresented) {
                if let peek = store.agentPeek.destination {
                    threadDestination(owner: peek.owner, threadId: peek.threadId, scope: nil)
                } else if let saved = store.agentPeek.saved {
                    SavedConversationView(saved: saved)
                }
            }
            .navigationDestination(for: WorkspaceRoute.self) { route in
                switch route {
                case let .task(id):
                    TaskRecordView(id: id, model: tasks, store: store)
                case let .pullRequest(row):
                    PullRequestRecord(store: store, row: row)
                case let .scopedPullRequest(row, scope):
                    if let owner = scope.isEmpty ? store : store.linked[scope] {
                        PullRequestRecord(store: owner, row: row)
                    }
                case let .thread(threadId, scope):
                    if let owner = store.owner(forScope: scope) {
                        threadDestination(owner: owner, threadId: threadId, scope: scope)
                    }
                case let .newThreadDraft(projectId, title, scope, prompt):
                    if let owner = scope.isEmpty ? store : store.linked[scope] {
                    NewThreadDraftView(
                        store: owner,
                        initialProjectId: projectId,
                        initialProjectTitle: title,
                        initialPrompt: prompt,
                        // A template on a linked machine still offers the fleet's machines.
                        fleet: store,
                        // The thread opens in the store that launched it, which may be
                        // another machine's than the one this draft opened in.
                        onCreated: { newThreadId, ownerScope in
                            navigationPath = [.thread(newThreadId, scope: ownerScope)]
                        }
                    )
                    }
                }
            }
        }
        .background {
            ForEach(store.allOwners + [store.agentPeek.destination?.owner].compactMap(\.self), id: \.identity) { owner in
                ProjectIdentityReader(store: owner, active: scenePhase == .active)
            }
        }
        .sheet(isPresented: $showingSettings) {
            SettingsRootSheet(store: store)
                .presentationDetents([.large])
        }
        .onAppear {
            showPendingLink()
        }
        .onChange(of: scenePhase == .active, initial: true) { _, active in
            if active { store.followHub() }
        }
        // Read again when the primary connects; a saved primary that is down still reads the
        // fleet, so the machine chip can offer a Node that is up.
        .task(id: scenePhase == .active ? feedSignature(store.environmentId, store.status == .connected) : nil) {
            guard scenePhase == .active, store.environmentId != nil else { return }
            if store.hasConnected && store.status == .connecting { return }
            await store.discoverLinked()
        }
        // A manual or demand-driven refresh can also discover an offline Node.
        .task(id: scenePhase == .active && store.hasDeferredNodes) {
            guard scenePhase == .active else { return }
            while store.hasDeferredNodes && !Task.isCancelled {
                do { try await Task.sleep(for: .seconds(Int.random(in: 240...300))) } catch { return }
                await store.discoverLinked()
            }
        }
        .task(id: store.environmentId) {
            guard let environment = store.environmentId, restoredEnvironment != environment else { return }
            let switching = restoredEnvironment != nil
            restoredEnvironment = environment
            if switching { navigationPath = [] }
            guard navigationPath.isEmpty, store.pendingLink == nil, store.resolvingLink == nil,
                  let data = UserDefaults.standard.data(forKey: "workspace.route." + environment),
                  let route = try? JSONDecoder().decode(WorkspaceRoute.self, from: data) else { return }
            if case let .thread(_, scope) = route, !scope.isEmpty && store.linked[scope] == nil { return }
            navigationPath = [route]
        }
        .onChange(of: navigationPath) { _, path in
            // Popping the task also cancels a resolver still waiting for Hub.
            store.agentPeek.cancel()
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
        .onChange(of: selectedTab == .tasks && navigationPath.isEmpty, initial: true) { _, visible in
            if visible { tasks.appear() } else { tasks.disappear() }
        }
        .task(id: selectedTab == .pullRequests && navigationPath.isEmpty ? (store.environmentId ?? "") : nil) {
            guard selectedTab == .pullRequests, navigationPath.isEmpty else { return }
            // Reads the list and hears Hub's notices until the page leaves the screen.
            await pullRequests.show(following: store.realtime) { [store] cursor in
                try await store.hubPullRequestPage(cursor: cursor)
            }
        }
        .onDisappear {
            store.agentPeek.cancel()
            tasks.disappear()
        }
        .onChange(of: store.pendingLink) { _, _ in showPendingLink() }
        .onChange(of: store.agentLinkNotice) { _, notice in showAgentLinkNotice(notice) }
        .alert(
            store.agentLinkNotice?.title ?? "",
            isPresented: Binding(
                get: { store.agentLinkNotice != nil },
                set: { shown in if !shown, let notice = store.agentLinkNotice { store.dismissAgentLinkNotice(notice) } }
            ),
            presenting: store.agentLinkNotice
        ) { notice in
            if notice.retry != nil {
                Button("Try again") { store.retryAgentLink(notice) }
                    .accessibilityIdentifier("agentLink.retry")
                Button("Cancel", role: .cancel) { store.dismissAgentLinkNotice(notice) }
            } else {
                Button("OK", role: .cancel) { store.dismissAgentLinkNotice(notice) }
                    .accessibilityIdentifier("agentLink.dismiss")
            }
        } message: { notice in
            Text(notice.message).accessibilityIdentifier("agentLink.message")
        }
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
            case .tasks: TasksTabView(model: tasks, searchQuery: query ?? "")
            case .pullRequests: PullRequestsTabView(store: store, searchQuery: query ?? "", model: pullRequests)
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

    /// One native thread and subscription for both saved scopes and a task's temporary session.
    func threadDestination(owner: CoreStore, threadId: String, scope: String?) -> ThreadView {
        let summary = owner.shell?.threads.first(where: { $0.id == threadId })
        let projectTitle = summary.flatMap { s in
            owner.shell?.projects.first(where: { $0.id == s.projectId })?.title
        }
        return ThreadView(
            store: owner,
            threadId: threadId,
            initialTitle: summary?.title ?? "Thread",
            initialSettled: summary?.settled ?? false,
            onOpenThread: { childId, environment in
                guard let scope else {
                    store.open(ThreadLink(environmentId: environment ?? owner.scope, threadId: childId), push: true)
                    return
                }
                if let environment, environment != owner.environmentId {
                    // Opened from a thread: push it, so Back returns to that thread.
                    store.open(ThreadLink(environmentId: environment, threadId: childId), push: true)
                } else {
                    navigationPath.append(.thread(childId, scope: scope))
                }
            },
            onOpenLink: { link in
                if let scope, link.taskId == nil, link.environmentId == owner.environmentId {
                    navigationPath.append(.thread(link.threadId, scope: scope))
                } else {
                    // A task agent's link asks Hub first; pushed, so Back returns to this
                    // thread.
                    store.open(link, push: true)
                }
            },
            onTemplate: { prompt in
                guard let scope else {
                    owner.lastError = "Open a linked workspace to start a new thread from this template."
                    return
                }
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
                if let scope {
                    openPullRequest(pr, projectTitle: projectTitle, scope: scope)
                } else if let url = URL(string: pr.url) {
                    UIApplication.shared.open(url)
                }
            }
        )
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

    private func showPendingLink() {
        guard let pending = store.consumePendingLink() else { return }
        let link = pending.link
        showingSettings = false
        isSearching = false
        searchQuery = ""
        if !pending.push { selectedTab = .threads }
        // An environment opened from a link is keyed by its id before it knows it.
        let scope = store.linked[link.environmentId] != nil
            ? link.environmentId
            : store.linked.first { $0.value.environmentId == link.environmentId }?.key ?? ""
        let route = WorkspaceRoute.thread(link.threadId, scope: scope)
        if pending.push && !navigationPath.isEmpty {
            navigationPath.append(route)
        } else {
            navigationPath = [route]
        }
    }

    /// A task agent's history opens that task's record in the Tasks tab; the notice says why.
    /// Nothing connects or wakes for it.
    private func showAgentLinkNotice(_ notice: AgentLinkNotice?) {
        guard let notice, case .history = notice.kind, let taskId = notice.taskId else { return }
        showingSettings = false
        isSearching = false
        searchQuery = ""
        if notice.push && !navigationPath.isEmpty {
            navigationPath.append(.task(taskId))
        } else {
            selectedTab = .tasks
            navigationPath = [.task(taskId)]
        }
    }
}

/// Reads a machine's Orbit Project names and icons whenever it connects or the app comes back.
private struct ProjectIdentityReader: View {
    let store: CoreStore
    let active: Bool

    var body: some View {
        Color.clear.task(id: active ? store.liveConnection : nil) {
            if active { await store.refreshProjectIdentity() }
        }
    }
}

private extension CoreStore {
    var identity: ObjectIdentifier { ObjectIdentifier(self) }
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
