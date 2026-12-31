import Foundation
import Network
import Observation
import OSLog
import SwiftUI
import UIKit

/// The launch path through Orbit, shown while no connection is up.
enum OrbitConnectState: Equatable {
    case connecting(String)
    case failed(message: String, detail: String?)
}

/// All machines that finish in one display frame commit together. A slow machine joins a later frame.
@MainActor
final class InboxPublications {
    private var pending: [String: () -> Void] = [:]
    /// Runs after each committed batch.
    var onCommit: (() -> Void)?

    func submit(scope: String, publish: @escaping () -> Void) {
        let schedule = pending.isEmpty
        pending[scope] = publish
        guard schedule else { return }
        Task {
            try? await Task.sleep(for: .milliseconds(16))
            let batch = pending
            pending.removeAll(keepingCapacity: true)
            for commit in batch.values { commit() }
            onCommit?()
        }
    }

    /// Commits a batch with nothing to publish, for what `onCommit` reads from outside the shells.
    func invalidate() {
        submit(scope: "\u{0}invalidate") {}
    }
}

/// How a fleet Node stands as a machine for a new thread.
enum MachineAvailability: Equatable {
    case ready, connecting, notConnected, offline, failed, turnedOff, unusable

    /// A Node with no session yet, or one still connecting, can be picked; it must be connected
    /// by the time the thread is sent.
    var selectable: Bool {
        switch self {
        case .ready, .connecting, .notConnected: true
        case .offline, .failed, .turnedOff, .unusable: false
        }
    }

    var detail: String? {
        switch self {
        case .ready: nil
        case .connecting: "Connecting"
        case .notConnected: "Connects when chosen"
        case .offline: "Offline"
        case .failed: "Unavailable"
        case .turnedOff: "Turned off in Settings"
        case .unusable: "Not available in Orbit"
        }
    }
}

/// One environment's store: the main one (`scope` empty) or a linked one. It renders its
/// `ConnSession`'s state. Rust owns the connection: which attempt counts, its status, what Retry
/// repeats, when to re-pair, and the offline cache.
@MainActor
@Observable
final class CoreStore {
    private(set) var state: FfiSessionState?
    private(set) var shell: FfiShellSnapshot?
    private(set) var linkDirectoryVersion: Int = 0
    @ObservationIgnored private var linkTitles: [String: String] = [:]

    /// A thread's project title as the thread list shows it, or nil when this store doesn't list it.
    func linkProjectTitle(threadId: String) -> String? {
        linkTitles[threadId]
    }

    private func setShell(_ snapshot: FfiShellSnapshot?) {
        guard shell != snapshot else { return }
        shell = snapshot
        updateLinkDirectory(from: snapshot)
    }

    private func updateLinkDirectory(from snapshot: FfiShellSnapshot?) {
        guard let snapshot else {
            if !linkTitles.isEmpty {
                linkTitles.removeAll(keepingCapacity: true)
                linkDirectoryVersion &+= 1
            }
            return
        }
        let projects = Dictionary(uniqueKeysWithValues: snapshot.projects.map { ($0.id, $0.title) })
        var next: [String: String] = Dictionary(minimumCapacity: snapshot.threads.count)
        for thread in snapshot.threads {
            if let title = thread.orbitProjectSlug ?? projects[thread.projectId] {
                next[thread.id] = title
            }
        }
        if next != linkTitles {
            linkTitles = next
            linkDirectoryVersion &+= 1
        }
    }
    private let publications: InboxPublications
    /// The open thread as the core last published it, with the text appended since. Reading it
    /// observes everything but appended text, which goes to its one row (`handleThreadAppend`).
    private(set) var openThread: FfiThreadSnapshot? {
        get {
            access(keyPath: \.openThread)
            return publishedThread
        }
        set {
            withMutation(keyPath: \.openThread) { publishedThread = newValue }
        }
    }
    @ObservationIgnored private var publishedThread: FfiThreadSnapshot?
    /// The rows on screen that take appended text themselves.
    @ObservationIgnored weak var streamingRows: StreamingRows?
    /// The full thread was asked for after an append that did not fit, and has not come yet.
    @ObservationIgnored private var resyncing = false
    private(set) var feedScroll: FeedScrollRequest?
    @ObservationIgnored private var position: FeedPosition?
    @ObservationIgnored private var historyConnection: UInt64?
    @ObservationIgnored private var pendingSeek: FeedScrollRequest?
    @ObservationIgnored private var lastHistory: HistoryAction?

    private enum HistoryAction {
        case page(newer: Bool)
        case seek(FeedScrollTarget)
    }

    private struct Bookmark: Codable {
        let environment: String
        let thread: String
        let position: FeedPosition
    }

    private static let bookmarkKey = "workspace.feedPositions"

    private var bookmarks: [Bookmark] {
        guard !isPeek else { return [] }
        guard let data = UserDefaults.standard.data(forKey: Self.bookmarkKey) else { return [] }
        return (try? JSONDecoder().decode([Bookmark].self, from: data)) ?? []
    }

    /// Keep only lightweight reading positions across eviction and launches. Absence follows live.
    private func persist(_ position: FeedPosition?, for thread: String) {
        guard !isPeek else { return }
        let environment = attachmentEnvironment
        guard !environment.isEmpty else { return }
        var saved = bookmarks
        if position == nil && !saved.contains(where: { $0.environment == environment && $0.thread == thread }) { return }
        saved.removeAll { $0.environment == environment && $0.thread == thread }
        if let position {
            saved.insert(Bookmark(environment: environment, thread: thread, position: position), at: 0)
        }
        if let data = try? JSONEncoder().encode(Array(saved.prefix(96))) {
            UserDefaults.standard.set(data, forKey: Self.bookmarkKey)
        }
    }

    /// The last snapshot of the thread another one replaced, so a thread covered by one opened
    /// from it keeps drawing its feed (and its place) while the new one pushes over it.
    private(set) var coveredThread: FfiThreadSnapshot?
    /// The last session state lines (`logState`), newest last, for the offline pill's details.
    private(set) var sessionHistory: [String] = []
    private(set) var openThreadId: String?
    private(set) var offlineReader: OfflineReader?
    @ObservationIgnored let imageThumbnails = AttachmentThumbnails()
    @ObservationIgnored let uploads = ComposerUploads()
    private var readerConnection: UInt64?
    var lastError: String?
    /// A thread to show, set once a link may open (`open(_:push:)`); the workspace consumes it.
    var pendingLink: ThreadLink? { pendingThreadLink?.link }
    private(set) var pendingThreadLink: PendingThreadLink?
    /// A task agent's link that opened no conversation (history, a refusal or an error).
    private(set) var agentLinkNotice: AgentLinkNotice?
    /// The task agent's link Hub is being asked about. A newer link, a sign-out or an account or
    /// primary environment change supersedes it.
    private(set) var resolvingLink: ThreadLink?
    @ObservationIgnored private var linkResolution: Task<Void, Never>?
    /// Bumped by every link and by anything that supersedes one; a resolution applies only under
    /// the generation it started with.
    @ObservationIgnored private var linkGeneration: UInt64 = 0
    /// The Hub client that resolves task agents' links, made on first use.
    @ObservationIgnored private var linkOrbit: OrbitCore?
    /// Asks Hub where a task agent's link stands (`OrbitCore.resolveAgentLink`). Tests replace it.
    @ObservationIgnored var resolveAgentLink: (@MainActor (FfiAgentLinkTarget) async throws -> FfiAgentLinkDisposition)?
    /// Bumped whenever the server's provider list changes; model pickers re-read on it.
    private(set) var providersRevision = 0
    // Project defaults can change without changing any visible inbox fields.
    private(set) var draftScopeRevision = 0
    @ObservationIgnored private var drafts: [ComposerDraftKey: ComposerDraft] = [:]
    /// The files of replies still uploading, by their pending attachment id (`pending:<key>:<n>`),
    /// so the pending row shows them and their copies live until the upload has read them.
    @ObservationIgnored private(set) var pendingUploads: [String: ComposerFile] = [:]

    func composerDraft(_ key: ComposerDraftKey, initialText: String = "") -> ComposerDraft {
        if let existing = drafts[key] { return existing }
        let projectId: String? = if case let .new(id, _) = key { id } else { nil }
        let draft = ComposerDraft(text: initialText, projectId: projectId)
        // A General draft on the main store waits for the fleet before it uploads anywhere.
        let waitsForFleet = if case .new = key { resolution(of: draft) == .unresolved } else { false }
        if !waitsForFleet { draft.uploads = uploads }
        drafts[key] = draft
        return draft
    }

    private func discardComposerDrafts() {
        for draft in drafts.values { draft.discard() }
        drafts.removeAll()
    }

    var composerLimits: FfiComposerLimits {
        _ = providersRevision
        return core?.composerLimits() ?? FfiComposerLimits(images: false, maxFileBytes: nil)
    }

    let agentPeek = TaskAgentPeek()
    @ObservationIgnored private var peekEvent: ((TaskAgentPeek.Event) -> Void)?
    var isPeek: Bool { peekEvent != nil }
    @ObservationIgnored private var session: ConnSession?
    private var core: ConnCore? { session?.core() }

    // MARK: Pull requests, from Hub only

    /// Hub projects of pull requests opened without one (a thread's linked pull request), by URL.
    @ObservationIgnored private var pullRequestProjects: [String: String] = [:]

    /// One page of Hub's open pull requests (`GET /api/v1/pull-requests`).
    func hubPullRequestPage(cursor: String?) async throws -> HubPullRequestPage {
        let raw = try await hubClient().listPullRequestsJson(
            state: "open", project: nil, query: nil, limit: 50, cursor: cursor)
        return try HubPullRequestPage.decode(raw)
    }

    /// Asks Hub to sync its pull requests now. The caller reads the list afterwards either way.
    func hubRefreshPullRequests() async throws {
        _ = try await hubClient().refreshPullRequestsJson(project: nil)
    }

    /// Asks Hub to sync the row's project, which also drops Hub's cached views of it, so the next
    /// detail and diff reads are fresh.
    func hubRefreshPullRequests(of row: PullRequestRow) async throws {
        let orbit = try hubClient()
        let project = try await hubProject(row)
        _ = try await orbit.refreshPullRequestsJson(project: project)
    }

    /// One view (`detail`, `activity` or `diff`) of a pull request from Hub, unwrapped from `data`.
    func hubPullRequestView<T: Decodable>(_ row: PullRequestRow, view: String, cursor: String? = nil,
                                          as: T.Type) async throws -> T {
        let orbit = try hubClient()
        let project = try await hubProject(row)
        let raw = try await orbit.showPullRequestViewJson(
            project: project, number: Int64(row.number), view: view, commit: nil, cursor: cursor,
            oldPath: nil, newPath: nil, changeType: nil)
        return try HubPullRequestView<T>.decode(raw)
    }

    /// Submits a review (verdict, line comments and the commit they were written against) through Hub.
    func hubSubmitReview(_ row: PullRequestRow, _ review: HubReviewBody) async throws {
        let orbit = try hubClient()
        let project = try await hubProject(row)
        _ = try await orbit.postPullRequestWriteJson(
            project: project, number: Int64(row.number), endpoint: "review", payloadJson: review.json())
    }

    /// The row's Hub project, asking Hub for it when the row came without one.
    private func hubProject(_ row: PullRequestRow) async throws -> String {
        try await HubPullRequestProject.resolve(row, known: pullRequestProjects[row.id]) {
            let raw = try await self.hubClient().lookupPullRequestJson(
                repository: row.repository, number: Int64(row.number), host: row.host)
            let project = try HubPullRequestProject.decodeLookup(raw)
            self.pullRequestProjects[row.id] = project
            return project
        }
    }

    @ObservationIgnored private var pullRequestFollower: PullRequestChangeFollower?

    /// Hub's pull request notices while the Pull requests page is on screen.
    var pullRequestChanges: PullRequestChangeFollower {
        if let pullRequestFollower { return pullRequestFollower }
        let created = PullRequestChangeFollower(
            listen: { [weak self] changed in
                guard let orbit = try? self?.hubClient() else { return }
                orbit.startRealtime(listener: PullRequestsListener(changed))
            },
            stop: { [weak self] in self?.linkOrbit?.stopRealtime() })
        pullRequestFollower = created
        return created
    }

    /// The Hub client shared by task agents' links and the Pull requests page, made on first use.
    private func hubClient() throws -> OrbitCore {
        if let linkOrbit { return linkOrbit }
        let created = try OrbitCore(hubUrl: Self.taskHub)
        linkOrbit = created
        return created
    }

    private(set) var fleetID: String?
    private(set) var fleetLabel: String?
    private(set) var orbitNodeName: String?
    /// True when this store serves an Orbit dev Instance rather than a host Node.
    var isOrbitInstance = false
    /// An Instance connected dynamically for active subagent work or a quick look never lists
    /// rows in the inbox (matching Desktop's `apply_unlisted_environments`).
    var isUnlistedInstance: Bool { isOrbitInstance }
    private(set) var discoveryError: String?
    private(set) var discovering = false
    private(set) var discoveredPrimary: String?
    private(set) var hasDeferredNodes = false
    private var lastFleetAttempt: Date?
    @ObservationIgnored private var networkMonitor: NWPathMonitor?
    @ObservationIgnored private var receivedInitialPath = false
    @ObservationIgnored private var inBackground = false

    private func pathChanged(available: Bool) {
        defer { receivedInitialPath = true }
        guard receivedInitialPath, available, !inBackground else { return }
        for store in [self] + Array(linked.values) {
            store.core?.probe(rebindQuic: true)
        }
        Task { await discoverLinked() }
    }

    deinit { networkMonitor?.cancel() }
    @ObservationIgnored private var viewedLinkedScope: String?
    @ObservationIgnored private var lastWorkDemand: Set<String> = []
    @ObservationIgnored private var demandRefreshTask: Task<Void, Never>?
    @ObservationIgnored var onThreadActivity: (() -> Void)?
    private(set) var loadingOlder = false
    private(set) var olderError: String?
    var showsOffline: Bool { state?.showsOffline == true }
    private var coldLaunchSession: FfiSavedSession?
    private var choseOffline = false
    var showsSavedConnectionAlert: Bool {
        scope.isEmpty && coldLaunchSession != nil && !choseOffline && !hasConnected && showsOffline && showsWorkspace
    }

    /// Why the saved session could not reconnect, in the session's own words: the Hub's TLS
    /// error, its HTTP status, a hold or a refusal, not only "unreachable".
    var savedConnectionFailure: String {
        let fallback = "Check that https://hub.orbit is available, then try again."
        var reported: [String?] = []
        switch state?.phase {
        case let .failed(message, detail, _)?: reported = [message, detail]
        case let .idle(message)?: reported = [message]
        case let .live(.failed(message))?: reported = [message]
        default: break
        }
        let parts = reported
            .compactMap { $0?.trimmingCharacters(in: .whitespacesAndNewlines) }
            .filter { !$0.isEmpty }
        guard let first = parts.first else { return fallback }
        let rest = parts.dropFirst().filter { $0 != first }
        return ([first] + rest).joined(separator: "\n\n")
    }

    func useSavedWorkspaceOffline() { choseOffline = true }

    func retrySavedConnection() {
        guard let saved = coldLaunchSession else { return }
        if case .idle = state?.phase {
            perfMark(stage: "swift.store_launch")
            session?.launch(saved: saved)
        } else {
            session?.retry()
        }
        if let latest = session?.state() { handleState(latest) }
    }

    var displayName: String { fleetLabel ?? serverURL.flatMap { URL(string: $0)?.host } ?? fleetID ?? scope }

    var canLoadOlder: Bool { isPaired && !loadingOlder && (shell?.olderSettledCount ?? 0) > 0 }

    func loadOlder() {
        guard canLoadOlder, let core else { return }
        loadingOlder = true
        olderError = nil
        Task {
            defer { loadingOlder = false }
            do { try await core.loadOlderSettled() }
            catch { olderError = error.localizedDescription }
        }
    }

    let scope: String
    private(set) var linked: [String: CoreStore] = [:]
    private var linkedOrder: [String] = []
    /// Primary store plus every connected linked store (host Nodes and on-demand Instances),
    /// used for attention roll-up and navigation.
    var allOwners: [CoreStore] { [self] + linkedOrder.compactMap { linked[$0] } }
    /// Stores whose threads appear in the inbox: host Nodes only (excluding on-demand Instances).
    var inboxOwners: [CoreStore] { allOwners.filter { !$0.isUnlistedInstance } }

    /// Threads a child's request needs the user on once every environment is merged, so a task
    /// on another machine flags the thread that delegated it. Read on the main store.
    private(set) var rolledUpAttention: Set<FfiThreadKey> = []

    func needsAttention(_ thread: FfiThreadSummary, owner: CoreStore) -> Bool {
        thread.activity == .needsAttention
            || rolledUpAttention.contains(FfiThreadKey(environmentId: owner.environmentId ?? "", threadId: thread.id))
    }

    /// Runs after each inbox commit, and after a machine is linked, forgotten, connects or drops.
    private func refreshRolledUpAttention() {
        let listed = allOwners.filter { $0.shell != nil }
        let keys = Set(inboxAttention(sessions: listed.compactMap(\.session)))
        if keys != rolledUpAttention { rolledUpAttention = keys }
    }

    func registerLinked(_ child: CoreStore) {
        linked[child.scope] = child
        if !linkedOrder.contains(child.scope) {
            linkedOrder.append(child.scope)
            if scope.isEmpty {
                UserDefaults.standard.set(linkedOrder, forKey: "linkedSessions")
            }
        }
        publications.invalidate()
    }

    /// The connection status the workspace shows inline. Once this scope has connected, a
    /// reconnect or re-pair shows here, so the workspace and its open thread stay up.
    var status: FfiConnectionStatus? {
        switch state?.phase {
        case let .live(status): status
        case .connecting where hasConnected: .connecting
        case let .failed(message, _, _) where hasConnected: .failed(message: message)
        default: nil
        }
    }

    /// The connection that is up now.
    var liveConnection: UInt64? { status == .connected ? state?.connectionId : nil }

    /// Reads the Hub's Project names and icons into this store's thread list. A failed read keeps
    /// what is shown.
    func refreshProjectIdentity() async {
        guard liveConnection != nil, let session else { return }
        _ = try? await session.refreshProjectIdentity()
    }

    var isPaired: Bool {
        if case .live = state?.phase { true } else { false }
    }

    /// Rust: this scope has had a working connection this launch.
    var hasConnected: Bool { state?.hasConnected ?? false }

    /// Rust: grows when this scope connects to a different server than before.
    var identityEpoch: UInt64 { state?.identityEpoch ?? 0 }

    private var hasPrimaryInventory = false

    var showsWorkspace: Bool {
        if hasPrimaryInventory { return true }
        // A saved primary can be unavailable while a linked machine already has its inventory.
        return scope.isEmpty && (coldLaunchSession != nil || hasConnected)
            && linked.values.contains { $0.shell != nil }
    }

    private func updateWorkspaceVisibility() {
        guard !hasPrimaryInventory else { return }
        if shell != nil && (hasConnected || coldLaunchSession != nil || offlineReader != nil) {
            hasPrimaryInventory = true
        }
    }
    var serverURL: String? { state?.serverUrl }
    /// The connected server's environment id.
    var environmentId: String? { state?.environmentId ?? coldLaunchSession?.environmentId }
    var attachmentEnvironment: String { environmentId ?? coldLaunchSession?.orbitServerId ?? scope }

    var orbitConnect: OrbitConnectState? {
        var phase = state?.phase
        #if DEBUG && targetEnvironment(simulator)
        switch ProcessInfo.processInfo.environment["CONN_TEST_LAUNCH_PHASE"] {
        case "splash": return .connecting("")
        case "checking": phase = .connecting(target: .primaryAgent)
        case "setup": phase = .live(status: .connecting)
        case "finalizing": phase = .live(status: .connected)
        default: break
        }
        #endif
        return switch phase {
        case nil: .connecting("")
        case .connecting: .connecting("Checking connection")
        case .live(.connected): .connecting("Finalizing")
        case .live: .connecting("Downloading threads")
        case let .failed(message, detail, _): .failed(message: message, detail: detail)
        default: nil
        }
    }

    /// One store can subscribe to only one foreground thread. Even when this environment
    /// is linked, leave that store's subscription, device cache and credentials alone.
    init(peeking link: FfiLiveAgentLink, makeSession: (SessionListener) throws -> ConnSession,
         event: @escaping (TaskAgentPeek.Event) -> Void) throws {
        scope = link.environmentId
        publications = InboxPublications()
        peekEvent = event
        isOrbitInstance = true
        let session = try makeSession(SessionBridge(store: self, scope: nil))
        self.session = session
        guard session.connectAgentLink(environmentId: link.environmentId, disposition: .live(link: link)) else {
            throw URLError(.cannotConnectToHost)
        }
    }

    /// The same Hub serves the board, the resolver and the held session.
    static var taskHub: String? {
        #if DEBUG && targetEnvironment(simulator)
        ProcessInfo.processInfo.environment["CONN_TEST_TASK_HUB"]
        #else
        nil
        #endif
    }

    init(scope: String, session: ConnSession) {
        self.scope = scope
        self.publications = InboxPublications()
        self.session = session
        handleState(session.state())
    }

    init(scope: String = "", deferOrbit: Bool = false, publications: InboxPublications = InboxPublications()) {
        self.publications = publications
        self.scope = scope
        if scope.isEmpty {
            publications.onCommit = { [weak self] in
                self?.refreshRolledUpAttention()
                self?.scheduleDemandRefresh()
            }
        }
        let arguments = ProcessInfo.processInfo.arguments
        if scope.isEmpty && arguments.contains("--reset-session") {
            for key in UserDefaults.standard.dictionaryRepresentation().keys where key.hasPrefix("workspace.route.") {
                UserDefaults.standard.removeObject(forKey: key)
            }
            UserDefaults.standard.removeObject(forKey: Self.bookmarkKey)
            UserDefaults.standard.removeObject(forKey: "workspace.selectedTab")
            clearLinkedSessions()
            KeychainStore.clearSession(scope: scope)
            try? FileManager.default.removeItem(at: Self.cacheDirectory(scope))
        }
        var hubURL = Self.taskHub
        #if DEBUG && targetEnvironment(simulator)
        if arguments.contains("--test-unreachable-hub") { hubURL = "https://127.0.0.1:1" }
        #endif
        perfMark(stage: "swift.store_session_new")
        do {
            session = try ConnSession(
                hubUrl: hubURL,
                cacheDirectory: Self.cacheDirectory(scope).path,
                listener: SessionBridge(store: self, scope: scope)
            )
        } catch {
            lastError = error.localizedDescription
        }
        // A session saved by the removed manual pairing (no Orbit server id) is discarded: it
        // neither reconnects nor draws its old Conn Server's threads at launch.
        let saved = KeychainStore.loadSession(scope: scope).flatMap { $0.orbitServerId == nil ? nil : $0 }.map {
            FfiSavedSession(
                serverUrl: $0.serverURL,
                bearer: $0.bearerToken,
                orbitServerId: $0.orbitServerId,
                orbitInstanceId: $0.orbitInstanceId,
                environmentId: $0.environmentId
            )
        }
        fleetID = saved?.orbitServerId
        if scope.isEmpty {
            let monitor = NWPathMonitor()
            monitor.pathUpdateHandler = { [weak self] path in
                let available = path.status == .satisfied
                Task { @MainActor in self?.pathChanged(available: available) }
            }
            monitor.start(queue: .main)
            networkMonitor = monitor
            session?.launch(saved: saved)
            linkedOrder = UserDefaults.standard.stringArray(forKey: "linkedSessions") ?? []
            for id in linkedOrder {
                // A session saved by the removed manual pairing has no Orbit server id: Rust
                // discards it, so it gets no scope here either.
                guard let savedChild = KeychainStore.loadSession(scope: id), savedChild.orbitServerId != nil
                else { continue }
                let child = CoreStore(scope: id, deferOrbit: true, publications: publications)
                child.isOrbitInstance = savedChild.orbitInstanceId != nil
                child.onThreadActivity = { [weak self] in self?.scheduleDemandRefresh() }
                linked[id] = child
            }
        } else {
            // Restore saved links beside the primary unless the last fleet read
            // confirmed this Node offline. An explicit open bypasses that hint.
            if let id = saved?.orbitServerId, UserDefaults.standard.stringArray(forKey: "offlineFleetNodes")?.contains(id) == true {
                session?.suspend()
            } else {
                session?.restore(saved: saved)
            }
        }
        coldLaunchSession = saved
        if scope.isEmpty {
            openRestoredThread()
            drawLaunchView()
        }
    }

    /// Draws each saved server's thread list, and the restored thread, from the device while
    /// its connection is still being found. The connection's own snapshots replace them.
    private func drawLaunchView() {
        for owner in inboxOwners {
            guard let session = owner.session, let saved = owner.coldLaunchSession,
                  let identity = saved.environmentId ?? saved.orbitServerId else { continue }
            let threadId = owner === self ? openThreadId : nil
            Task {
                let view = await session.launchView(identity: identity, threadId: threadId)
                guard owner.coldLaunchSession != nil, owner.environmentId == identity || saved.orbitServerId == identity
                else { return }
                if owner.shell == nil, let shell = view.shell { owner.setShell(shell) }
                if let thread = view.thread, owner.openThreadId == thread.threadId, owner.openThread == nil {
                    owner.openThread = thread
                }
                owner.updateWorkspaceVisibility()
            }
        }
    }

    /// Opens the thread the workspace will restore (its saved route) at launch, before any view
    /// exists, so its rows are in place when the thread view appears instead of arriving after
    /// the push while the main thread is busy. The view's own `openThread` then finds it open.
    private func openRestoredThread() {
        guard let environment = environmentId, pendingLink == nil,
              let data = UserDefaults.standard.data(forKey: "workspace.route." + environment),
              let route = try? JSONDecoder().decode(WorkspaceRoute.self, from: data),
              case let .thread(threadId, scope: routeScope) = route, routeScope.isEmpty else { return }
        openThread(threadId)
    }

    /// Records which linked scope (if any) is currently pushed on screen so an on-demand Instance
    /// stays connected while its thread is open and disconnects cleanly once the user leaves.
    func setViewedLinkedScope(_ scope: String?) {
        guard self.scope.isEmpty, viewedLinkedScope != scope else { return }
        viewedLinkedScope = scope
        scheduleDemandRefresh()
    }

    /// Computes every Orbit environment ID currently needed on demand: live remote subagents
    /// running under open host threads, a pending link tap, and any linked thread currently open.
    private func collectWorkDemand() async -> Set<String> {
        guard scope.isEmpty else { return [] }
        let primary = environmentId
        let hostSessions: [ConnSession] = allOwners
            .filter { !$0.isOrbitInstance }
            .compactMap(\.session)
        var demand = Set<String>()
        await withTaskGroup(of: [String].self) { group in
            for hostSession in hostSessions {
                group.addTask { await hostSession.activeRemoteChildEnvironments() }
            }
            for await envs in group {
                demand.formUnion(envs)
            }
        }
        if let linkEnv = pendingLink?.environmentId {
            demand.insert(linkEnv)
        }
        if let viewed = viewedLinkedScope, !viewed.isEmpty {
            if let child = linked[viewed] {
                if let env = child.fleetID ?? child.environmentId {
                    demand.insert(env)
                }
            } else {
                demand.insert(viewed)
            }
        }
        if let primary {
            demand.remove(primary)
        }
        return demand
    }

    /// Re-evaluates work demand after a short debounce (matching Desktop's 300ms delay) and only
    /// contacts Orbit when the needed Instance set changed.
    func scheduleDemandRefresh() {
        guard !inBackground, scope.isEmpty, status == .connected, environmentId != nil else { return }
        demandRefreshTask?.cancel()
        demandRefreshTask = Task { [weak self] in
            try? await Task.sleep(for: .milliseconds(350))
            guard let self, !Task.isCancelled, status == .connected else { return }
            let next = await collectWorkDemand()
            guard !Task.isCancelled, next != lastWorkDemand else { return }
            await discoverLinked()
        }
    }

    /// The fleet lookup under way, which a send waiting for its machine joins.
    @ObservationIgnored private var discoveryRun: Task<Void, Never>?
    /// The primary was connected when that read began (only then does it apply a linked plan).
    @ObservationIgnored private var discoveryRunConnected = false

    /// Reads the fleet, or waits for the read already under way.
    func discoverLinked() async {
        guard !inBackground else { return }
        if let running = discoveryRun {
            let startedOffline = !discoveryRunConnected
            await running.value
            if discoveryRun == running { discoveryRun = nil }
            // That read began before the primary connected, so it linked nothing: read again
            // now, with current demand, so a newly granted Node links without waiting a poll.
            guard startedOffline, status == .connected else { return }
            return await discoverLinked()
        }
        // The fleet is Orbit's answer, so a saved primary whose server is down still reads it.
        guard scope.isEmpty, environmentId != nil else { return }
        let run = Task { await readFleet() }
        discoveryRun = run
        discoveryRunConnected = status == .connected
        await run.value
        if discoveryRun == run { discoveryRun = nil }
    }

    private func readFleet() async {
        guard scope.isEmpty, !discovering, let session, let primary = environmentId else { return }
        let connected = status == .connected
        let generation = identityEpoch
        discovering = true
        defer { discovering = false }
        let demand = await collectWorkDemand()
        guard !Task.isCancelled, generation == identityEpoch, environmentId == primary else { return }
        lastWorkDemand = demand
        let savedScopes = UserDefaults.standard.stringArray(forKey: "linkedSessions") ?? []
        let credentials = Dictionary(uniqueKeysWithValues: Set(savedScopes).compactMap { key in
            KeychainStore.loadSession(scope: key).map { (key, $0) }
        })
        let saved = credentials.values.filter { $0.orbitServerId != nil }.map {
            FfiSavedSession(
                serverUrl: $0.serverURL, bearer: $0.bearerToken, orbitServerId: $0.orbitServerId,
                orbitInstanceId: $0.orbitInstanceId, environmentId: $0.environmentId
            )
        }
        let disabled = UserDefaults.standard.stringArray(forKey: "disabledOrbitLinks") ?? []
        let previousLinks = linked
        do {
            let discovery = try await session.linkedNodes(
                primaryId: primary,
                savedSessions: saved,
                disabled: disabled,
                demand: Array(demand).sorted(),
                instanceOptIn: []
            )
            guard !Task.isCancelled, generation == identityEpoch, environmentId == primary else { return }
            if let nodeName = discovery.orbitNodeName { orbitNodeName = nodeName }
            if let primaryLabel = discovery.primaryLabel { fleetLabel = primaryLabel }
            // The machine chip's choices and default come from the Node registry's answer.
            if machineNodes != discovery.nodes { machineNodes = discovery.nodes }
            if primaryAgentId != discovery.primaryAgentId { primaryAgentId = discovery.primaryAgentId }
            hasFleetAnswer = true
            orbitOff = false
            // The Instance or Project registry did not answer: no linked plan, so nothing is
            // linked, suspended or forgotten on a partial inventory.
            // Linking, suspending and forgetting machines waits for the primary's own connection,
            // as before; until then only the machine choices are taken.
            guard discovery.inventoryComplete, connected else { return }
            let targets = discovery.targets
            let offline = targets.filter { $0.isNode && !$0.isAwake }.map(\.serverId)
            hasDeferredNodes = !offline.isEmpty
            UserDefaults.standard.set(offline, forKey: "offlineFleetNodes")
            discoveryError = discovery.unresolvedEndpoints.isEmpty ? nil :
                "Could not verify the server identity at " + discovery.unresolvedEndpoints.joined(separator: ", ")
            discoveredPrimary = primary
            let gone = Set(discovery.goneServerIds)
            for (key, credential) in credentials where credential.orbitServerId.map(gone.contains) == true {
                forgetLinked(key)
            }
            let wanted = Set(targets.map(\.serverId))
            let unresolved = Set(discovery.unresolvedServerIds)
            for (key, child) in previousLinks {
                guard linked[key] === child, let id = child.fleetID, !wanted.contains(id) else { continue }
                if unresolved.contains(id) {
                    child.suspendFleetSession()
                } else {
                    forgetLinked(key)
                }
            }
            for target in targets {
                let id = target.serverId
                let existing = linked.values.first { $0.fleetID == id || $0.environmentId == id }
                if let existing, existing.fleetID == nil { continue }
                let savedScope = credentials.first { $0.value.orbitServerId == id }?.key
                // The picker already lists this Node. Defer allocation until selected or online.
                if target.isNode, !target.isAwake, existing == nil, savedScope == nil { continue }
                let key = existing?.scope ?? savedScope ?? UUID().uuidString
                let child = existing ?? CoreStore(scope: key, deferOrbit: true, publications: publications)
                child.fleetID = id
                child.fleetLabel = target.displayTitle
                child.isOrbitInstance = !target.isNode
                child.onThreadActivity = { [weak self] in self?.scheduleDemandRefresh() }
                registerLinked(child)
                if let instanceId = target.instanceId {
                    KeychainStore.markOrbitInstance(instanceId, serverId: id, scope: key)
                }
                if target.isNode {
                    // A working socket is better evidence than a stale registry heartbeat.
                    if !target.isAwake, child.status == .connected { continue }
                }
                guard target.isAwake else {
                    child.suspendFleetSession()
                    continue
                }
                // Already live or connecting from launch (restore): leave that attempt alone.
                switch child.state?.phase {
                case .live?, .connecting?:
                    if child.lastFleetAttempt == nil { child.lastFleetAttempt = Date() }
                    continue
                default: break
                }
                if let attempt = child.lastFleetAttempt {
                    guard child.showsOffline, Date().timeIntervalSince(attempt) >= 300 else { continue }
                }
                child.lastFleetAttempt = Date()
                let credential = credentials[key].map {
                    FfiSavedSession(
                        serverUrl: $0.serverURL, bearer: $0.bearerToken, orbitServerId: $0.orbitServerId,
                        orbitInstanceId: target.instanceId ?? $0.orbitInstanceId, environmentId: $0.environmentId
                    )
                }
                child.session?.followEnvironment(environmentId: id, saved: credential)
            }
        } catch {
            guard !Task.isCancelled, generation == identityEpoch, environmentId == primary else { return }
            discoveryError = connectionMessage(error)
            // Orbit is off or can't be reached: that is an answer too. A draft never resolved
            // goes to this live connection, without a picker.
            if case let .Orbit(_, reason) = error as? FfiError, [.unreachable, .extensionDisabled].contains(reason) {
                hasFleetAnswer = true
                orbitOff = true
            }
        }
    }

    private func suspendFleetSession() {
        lastFleetAttempt = nil
        guard let session, session.state().phase != .suspended else { return }
        session.suspend()
    }

    private static func cacheDirectory(_ scope: String) -> URL {
        URL.applicationSupportDirectory.appending(path: scope.isEmpty ? "thread-cache" : "thread-cache-" + scope)
    }

    func connectThroughOrbit() {
        lastError = nil
        session?.connectPrimaryAgent()
    }

    /// "Try again" on the Orbit screen: repeats the failed attempt's target.
    func retry() {
        session?.retry()
    }

    func assetURL(id: String, name: String, mime: String, mcp: Bool = false) async throws -> URL {
        guard let core, status == .connected else { throw URLError(.notConnectedToInternet) }
        let epoch = identityEpoch
        let raw = try await core.attachmentUrl(id: id, name: name, mime: mime, mcpApp: mcp)
        guard identityEpoch == epoch, let url = URL(string: raw) else { throw URLError(.cancelled) }
        return url
    }

    func mcpApp(thread: String, item: String, attachment: String) async throws -> ThreadMcpApp {
        guard let core, status == .connected else { throw URLError(.notConnectedToInternet) }
        return try await core.threadMcpApp(thread: thread, item: item, attachment: attachment)
    }

    func patches(thread: String, turn: Int64) async throws -> [FfiFilePatch] {
        guard let core, status == .connected else { throw URLError(.notConnectedToInternet) }
        return try await core.turnPatch(threadId: thread, turn: turn)
    }

    // MARK: Voice call

    /// This store's call with Codex. Tests replace its hardware.
    @ObservationIgnored var voiceCall = VoiceCallController()

    /// Why the phone of the open thread cannot start a call now.
    enum VoiceCallBlock: Equatable {
        case notConnected, ending, working, goal, sending, unsupported

        var hint: String {
            switch self {
            case .notConnected: "Not connected"
            case .ending: "The last call is still ending"
            case .working: "Codex is working"
            case .goal: "Codex is working toward a goal"
            case .sending: "A message is on its way"
            case .unsupported: "This server does not support voice calls yet"
            }
        }
    }

    func voiceCallBlock(_ threadId: String) -> VoiceCallBlock? {
        guard let connection = liveConnection, let thread = openThread, thread.threadId == threadId else { return .notConnected }
        if voiceCall.unsupportedConnection == connection { return .unsupported }
        if voiceCall.isEnding(on: threadId) { return .ending }
        if thread.working { return .working }
        switch thread.openState.goal?.status {
        case .active, .checking: return .goal
        default: break
        }
        // A reply that is still going would start its turn under the call.
        return thread.outbox.contains { $0.state != .failed } ? .sending : nil
    }

    /// Calls Codex on the open thread, on the connection that is up now. The server has the last
    /// word: it refuses a thread that became busy meanwhile.
    func startVoiceCall(threadId: String) {
        guard voiceCallBlock(threadId) == nil, let connection = liveConnection else { return }
        voiceCall.start(thread: threadId, connection: connection) { [weak self] sdp in
            guard let self, liveConnection == connection, openThreadId == threadId, let core else {
                throw FfiVoiceCallError.Disconnected
            }
            return core.startVoiceCall(threadId: threadId, sdp: sdp)
        }
    }

    func setupFeed(thread: String) throws -> WorktreeSetupFeed {
        guard let core, status == .connected else { throw URLError(.notConnectedToInternet) }
        return try core.worktreeSetup(threadId: thread)
    }

    func openThread(_ threadId: String) {
        guard openThreadId != threadId else { return }
        perfMark(stage: "swift.open_thread_call")
        if let previous = openThreadId {
            persist(position, for: previous)
            voiceCall.end(on: previous)
        }
        if let openThread { coveredThread = openThread }
        openThread = nil
        resyncing = false
        historyConnection = nil
        pendingSeek = nil
        lastHistory = nil
        position = bookmarks.first { $0.environment == attachmentEnvironment && $0.thread == threadId }?.position
        feedScroll = position.map { FeedScrollRequest(target: .item($0)) }
        if !isPeek {
            Self.openLog.info("open thread=\(threadId, privacy: .public)")
            firstSnapshotLog = threadId
        }
        openThreadId = threadId
        if state?.phase == .suspended, !isOrbitInstance, let id = fleetID {
            startMachineConnection(id, credentials: savedCredential(for: id))
        } else if status != .connected {
            core?.probe(rebindQuic: false)
        }
        session?.openThread(threadId: threadId)
    }

    func recordPosition(_ visible: FeedPosition?, settled: Bool, threadId: String) {
        guard threadId == openThreadId, pendingSeek == nil else { return }
        if visible?.itemId != position?.itemId {
            core?.setHistoryAnchor(threadId: threadId, entryId: visible?.itemId)
        }
        position = visible
        if settled { persist(position, for: threadId) }
    }

    @discardableResult
    func pageHistory(threadId: String, newer: Bool) -> Bool {
        guard threadId == openThreadId, pendingSeek == nil, let openThread,
              !openThread.loadingEarlier, !openThread.loadingNewer,
              (newer ? openThread.hasNewer : openThread.hasEarlier),
              let core else { return false }
        lastHistory = .page(newer: newer)
        if newer { core.loadNewer(threadId: threadId) }
        else { core.loadEarlier(threadId: threadId) }
        return true
    }

    func seekHistory(threadId: String, target: FeedScrollTarget) {
        guard threadId == openThreadId else { return }
        let request = FeedScrollRequest(target: target)
        // Fast path: already viewing the live tail, so scrolling to `.end` needs no core
        // seek round-trip (and must not arm `pendingSeek`, which drops live snapshots).
        if case .end = target, let openThread, openThread.threadId == threadId, !openThread.hasNewer {
            position = nil
            pendingSeek = nil
            feedScroll = request
            persist(nil, for: threadId)
            return
        }
        guard let core, historyConnection != nil else {
            // A device preview can be visible before the session attaches.
            feedScroll = request
            if case .end = target { position = nil }
            return
        }
        lastHistory = .seek(target)
        pendingSeek = request
        let item: String? = if case let .item(place) = target { place.itemId } else { nil }
        core.seekHistory(threadId: threadId, entryId: item, requestId: request.id.uuidString)
    }

    func retryHistory(threadId: String) {
        switch lastHistory {
        case let .page(newer): pageHistory(threadId: threadId, newer: newer)
        case let .seek(target): seekHistory(threadId: threadId, target: target)
        case nil: break
        }
    }

    /// Match a jump to its own rows. An authoritative reset (including reconnect) may have
    /// replaced the reader's page. Seek once, keeping the previous frame until the result.
    private func acceptHistory(_ snapshot: FfiThreadSnapshot, connectionId: UInt64) -> Bool {
        let id = snapshot.threadId
        let first = historyConnection != connectionId
        if first {
            historyConnection = connectionId
            pendingSeek = nil
        }
        if let request = pendingSeek {
            guard snapshot.historyRequestId == request.id.uuidString else { return false }
            pendingSeek = nil
            if snapshot.historyFailed {
                feedScroll = nil
            } else {
                if case let .item(place) = request.target,
                   snapshot.entries.contains(where: { $0.entryId == place.itemId }) {
                    position = place
                    feedScroll = request
                } else {
                    // A deleted anchor resolves to the current tail.
                    position = nil
                    feedScroll = FeedScrollRequest(target: .end)
                }
                persist(position, for: id)
            }
        } else if let position {
            let present = snapshot.entries.contains { $0.entryId == position.itemId }
            if !present && (first || openThread?.entries.contains { $0.entryId == position.itemId } == true) {
                seekHistory(threadId: id, target: .item(position))
                return false
            }
            if first && present {
                core?.setHistoryAnchor(threadId: id, entryId: position.itemId)
                feedScroll = FeedScrollRequest(target: .item(position))
            }
        } else if first && snapshot.hasNewer {
            seekHistory(threadId: id, target: .end)
            return false
        }
        return true
    }

    func closeThread(_ threadId: String) {
        voiceCall.end(on: threadId)
        if openThreadId == threadId {
            persist(position, for: threadId)
            openThreadId = nil
            openThread = nil
            pendingSeek = nil
            historyConnection = nil
            feedScroll = nil
        }
        session?.closeThread(threadId: threadId)
    }

    /// A reply leaves the composer once the core saved it in the device outbox: it shows under the
    /// queue at once, offline too, and the field is free for the next message. If it could not be
    /// saved it comes back into the draft. A failed reply comes back into
    /// the draft after anything typed since. A new thread keeps its draft until it launches.
    /// `sender` is the store whose server takes a new thread (its chosen machine); the draft
    /// stays this store's.
    func submit(_ draft: ComposerDraft, for draftKey: ComposerDraftKey, to target: FfiComposerTarget,
                via sender: CoreStore? = nil) async -> String? {
        let reply: Bool = if case .reply = target { true } else { false }
        let sender = reply ? self : sender ?? self
        // A reply is saved on the device first and goes when the server is back; a new thread
        // needs the server now.
        guard sender.status == .connected || reply, let core = sender.core, drafts[draftKey] === draft,
              draft.hasContent, !draft.locked else { return nil }
        // The server refuses messages until it has ended the thread's call, not only until the hang-up.
        if case let .reply(threadId, _) = target, voiceCall.isActive(on: threadId) || voiceCall.isEnding(on: threadId) {
            draft.error = voiceCall.isActive(on: threadId)
                ? VoiceCallController.Text.hangUpFirst : VoiceCallController.Text.stillEnding
            return nil
        }
        draft.error = nil
        let epoch = identityEpoch
        let senderEpoch = sender.identityEpoch
        let key = draft.key
        let sentText = draft.text
        let sentFiles = draft.files
        let text = sentText.trimmingCharacters(in: .whitespacesAndNewlines)
        let files = sentFiles.map(\.ffi)
        let uploads = sentFiles.indices.map { "pending:\(key):\($0)" }
        if reply {
            for (id, file) in zip(uploads, sentFiles) { pendingUploads[id] = file }
            draft.text = ""
            draft.files = []
        } else {
            draft.sending = true
        }
        defer {
            for id in uploads { pendingUploads[id] = nil }
            if !reply { draft.sending = false }
        }
        do {
            let id = try await core.submitComposer(target: target, key: key, text: text, files: files)
            guard epoch == identityEpoch, senderEpoch == sender.identityEpoch, drafts[draftKey] === draft else { return nil }
            if !reply, draft.key == key {
                draft.text = ""
                draft.files = []
            }
            if case .new = draftKey { drafts[draftKey] = nil }
            return id
        } catch {
            guard epoch == identityEpoch, drafts[draftKey] === draft else { return nil }
            if reply { draft.restore(text: sentText, files: sentFiles, key: key) }
            draft.error = connectionMessage(error)
            return nil
        }
    }

    // MARK: - The machine a new thread starts on

    /// Every Conn Server Node in the fleet, this connection's own included, from the last
    /// discovery (`linkedNodes`). Read on the main store.
    private(set) var machineNodes: [FfiNodeChoice] = []
    /// The fleet's primary agent from the same discovery, where a fresh General draft starts.
    private(set) var primaryAgentId: String?

    /// Orbit names a primary agent, so a General draft starts there and the chip shows. Without
    /// one (Orbit unreachable, or no agent) a new draft starts on its own store, as before.
    var offersMachines: Bool { scope.isEmpty && !isPeek && !orbitOff && primaryAgentId != nil && !machineNodes.isEmpty }

    /// The main store has applied a fleet answer since it connected. A linked or peek store has
    /// no fleet of its own, the same as Orbit being off.
    private(set) var hasFleetAnswer = false
    /// The last lookup ended because Orbit is off or can't be reached.
    private(set) var orbitOff = false

    /// Where a draft launches as this store sees it. Without a fleet (a linked or peek store) an
    /// unresolved General draft goes home, as it always did.
    func resolution(of draft: ComposerDraft) -> DraftMachine {
        guard draft.resolution == .unresolved, !scope.isEmpty || isPeek else { return draft.resolution }
        return .home
    }

    /// Applies the fleet's answer to an unresolved General draft: the primary agent it names,
    /// or home when it names none. Nothing else resolves a draft, and a resolved one never moves.
    func resolveDraftMachine(_ draft: ComposerDraft) {
        guard draft.resolution == .unresolved else { return }
        if !scope.isEmpty || isPeek {
            draft.resolve(.home)
        } else if hasFleetAnswer {
            if offersMachines, let id = primaryAgentId {
                draft.resolve(.machine(id: id, label: machineName(id)))
            } else {
                draft.resolve(.home)
            }
        }
    }

    /// The machine (server ID) a draft launches on, or nil for home or unresolved.
    func draftMachine(_ draft: ComposerDraft) -> String? {
        if case let .machine(id, _) = resolution(of: draft) { id } else { nil }
    }

    /// The machine the chip names: the draft's, or for an unresolved draft the primary agent the
    /// fleet has answered with (it resolves there on its next bind). Display only.
    func displayedMachine(_ draft: ComposerDraft) -> String? {
        if let id = draftMachine(draft) { return id }
        guard resolution(of: draft) == .unresolved, hasFleetAnswer, offersMachines else { return nil }
        return primaryAgentId
    }

    /// The machine chip shows while the fleet offers a choice or the draft is on another
    /// machine than `home`; a draft on its own store without an agent shows none.
    func showsMachineChip(_ draft: ComposerDraft, home: CoreStore) -> Bool {
        guard scope.isEmpty, !isPeek else { return false }
        return offersMachines || draftMachine(draft).map { $0 != home.environmentId } ?? false
    }

    /// The store whose connection serves this fleet server: this one or a linked one.
    func machineStore(_ id: String) -> CoreStore? {
        if environmentId == id { return self }
        return linked.values.first { $0.fleetID == id || $0.environmentId == id }
    }

    /// New chat stays open while this connection is offline if the known fleet still offers
    /// another machine to pick, or the unsent General draft already has a machine to reopen.
    /// Send still refuses a machine that is not connected.
    var canStartGeneralThread: Bool {
        guard showsOffline else { return true }
        if drafts[.new(project: nil, prompt: "")]?.machine != nil { return true }
        return machineNodes.contains { $0.node.serverId != environmentId && machineAvailability($0).selectable }
    }

    /// The store a workspace route's scope names: this one for the empty scope, else a linked one.
    func owner(forScope scope: String) -> CoreStore? {
        scope.isEmpty ? self : linked[scope]
    }

    /// The store a draft's model, uploads and launch use: its machine's, or `home` (the store
    /// that holds the draft) when it has none. `nil` while its machine has no store here.
    func draftOwner(_ draft: ComposerDraft, home: CoreStore? = nil) -> CoreStore? {
        switch resolution(of: draft) {
        case .unresolved: nil
        case .home: home ?? self
        case let .machine(id, _): machineStore(id)
        }
    }

    func machineName(_ id: String, fallback: String? = nil) -> String {
        machineNodes.first { $0.node.serverId == id }?.node.displayTitle
            ?? fallback ?? machineStore(id)?.fleetLabel ?? "The chosen machine"
    }

    func machineAvailability(_ choice: FfiNodeChoice) -> MachineAvailability {
        let id = choice.node.serverId
        guard choice.usable else { return .unusable }
        let owner = machineStore(id)
        if owner !== self, disabledOrbitLinks.contains(id) { return .turnedOff }
        if owner?.state?.phase == .suspended, choice.node.isNode { return .notConnected }
        return owner?.connectionAvailability ?? .notConnected
    }

    /// How this store's connection stands for the machine chip.
    var connectionAvailability: MachineAvailability {
        switch state?.phase {
        case .live(.connected)?: .ready
        case .live(.failed)?, .failed?, .agentLinkFailed?, .idle(.some)?: .failed
        case .connecting?, .live(.connecting)?, .live(.reconnecting)?: showsOffline ? .offline : .connecting
        case .suspended?: .offline
        case .idle(nil)?, nil: showsOffline ? .offline : .notConnected
        }
    }

    /// Moves an unsent draft to a machine and makes it General there. A Node without a session
    /// yet connects now; a failed, offline or turned-off one can't be picked.
    func selectMachine(_ id: String, for draft: ComposerDraft) {
        guard scope.isEmpty, !isPeek, !draft.locked,
              let choice = machineNodes.first(where: { $0.node.serverId == id }),
              machineAvailability(choice).selectable else { return }
        let owner = machineStore(id) ?? linkMachine(choice.node)
        if owner !== self { owner.startMachineConnection(id, credentials: savedCredential(for: id)) }
        do {
            try draft.selectMachine(id, label: choice.node.displayTitle, uploads: owner.uploads)
            draft.error = nil
        } catch {
            draft.error = "Could not move the files to \(machineName(id)): \(error.localizedDescription)"
        }
    }

    /// Points a draft at its machine's uploads and catalog. While that machine has no store
    /// here the draft holds no uploads at all: its files stay on the device, never on `home`.
    func bindDraft(_ draft: ComposerDraft, home: CoreStore? = nil) {
        guard !draft.locked else { return }
        resolveDraftMachine(draft)
        let owner = draftOwner(draft, home: home)
        guard draft.uploads !== owner?.uploads else { return }
        do { try draft.rebind(to: owner?.uploads) } catch {
            let name = draftMachine(draft).map { machineName($0, fallback: draft.machineLabel) } ?? displayName
            draft.error = "Could not move the files to \(name): \(error.localizedDescription)"
        }
    }

    private func savedCredential(for id: String) -> (scope: String, session: FfiSavedSession)? {
        for key in UserDefaults.standard.stringArray(forKey: "linkedSessions") ?? [] {
            guard let saved = KeychainStore.loadSession(scope: key), saved.orbitServerId == id else { continue }
            return (key, FfiSavedSession(
                serverUrl: saved.serverURL, bearer: saved.bearerToken, orbitServerId: saved.orbitServerId,
                orbitInstanceId: saved.orbitInstanceId, environmentId: saved.environmentId
            ))
        }
        return nil
    }

    /// A linked store for a Node discovery did not link, as discovery would make it.
    private func linkMachine(_ node: FfiOrbitEnvironment) -> CoreStore {
        let key = savedCredential(for: node.serverId)?.scope ?? UUID().uuidString
        let child = CoreStore(scope: key, deferOrbit: true, publications: publications)
        child.fleetID = node.serverId
        child.fleetLabel = node.displayTitle
        child.isOrbitInstance = false
        child.onThreadActivity = { [weak self] in self?.scheduleDemandRefresh() }
        registerLinked(child)
        return child
    }

    /// Connects a picked Node that has no attempt under way; a live or connecting one is left.
    private func startMachineConnection(_ id: String, credentials: (scope: String, session: FfiSavedSession)?) {
        switch state?.phase {
        case .live?, .connecting?: return
        default: break
        }
        lastFleetAttempt = Date()
        session?.followEnvironment(environmentId: id, saved: credentials?.session)
    }

    /// Launches a new thread from `home`'s draft (this store's by default) on the draft's machine
    /// and returns it with the store that owns it. The machine must still be an eligible fleet
    /// Node with a live connection; otherwise it is named, nothing launches anywhere and the
    /// draft keeps its text, files and machine.
    func launchDraft(_ draft: ComposerDraft, for key: ComposerDraftKey,
                     home: CoreStore? = nil) async -> (threadId: String, owner: CoreStore)? {
        let home = home ?? self
        guard home.drafts[key] === draft, draft.hasContent, !draft.locked else { return nil }
        resolveDraftMachine(draft)
        // Unresolved: wait for the fleet lookup, then go where it says. A slow or failed lookup
        // never sends the draft home instead.
        if resolution(of: draft) == .unresolved {
            draft.sending = true
            await discoverLinked()
            draft.sending = false
            guard home.drafts[key] === draft, !draft.locked else { return nil }
            resolveDraftMachine(draft)
            guard resolution(of: draft) != .unresolved else {
                let reason = discoveryError.map { ": " + $0 } ?? ""
                draft.error = "Could not find this fleet's machines\(reason). Your message is kept; send it again."
                return nil
            }
            // Its files were never uploaded and no model could be chosen: fresh copies go to the
            // machine the fleet named.
            bindDraft(draft, home: home)
        }
        var owner = home
        if let id = draftMachine(draft) {
            let name = machineName(id, fallback: draft.machineLabel)
            guard let choice = machineNodes.first(where: { $0.node.serverId == id }), choice.usable else {
                draft.error = "\(name) is no longer available in this fleet. Your message is kept; choose another machine."
                return nil
            }
            guard machineAvailability(choice) == .ready, let store = machineStore(id), store.status == .connected else {
                draft.error = "\(name) is not connected. Your message is kept; send it again once \(name) is back."
                return nil
            }
            owner = store
        }
        guard draft.uploads === owner.uploads else {
            bindDraft(draft, home: home)
            draft.error = "This message moved to \(owner.displayName). Check its model, then send it again."
            return nil
        }
        return await submitLaunch(draft, for: key, home: home, owner: owner)
    }

    private func submitLaunch(_ draft: ComposerDraft, for key: ComposerDraftKey, home: CoreStore,
                              owner: CoreStore) async -> (threadId: String, owner: CoreStore)? {
        guard let threadId = await home.submit(draft, for: key, to: draft.launchTarget, via: owner) else { return nil }
        return (threadId, owner)
    }

    /// The composer's model chip and the thread settings sheet's model list.
    func modelPicker(
        target: FfiModelPickerTarget,
        query: String = "",
        toggled: [String] = [],
        pending: (instanceId: String, model: String)? = nil
    ) async -> FfiModelPicker? {
        guard let core else { return nil }
        return await core.modelPicker(
            target: target,
            query: query,
            toggled: toggled,
            pendingInstanceId: pending?.instanceId,
            pendingModel: pending?.model
        )
    }

    /// Save only after the core confirms the choice in this draft's current catalog.
    func saveDraftModel(_ draft: ComposerDraft, instanceId: String, model: String, changes: [String: String]) async -> FfiModelSave {
        guard let core, status == .connected, !draft.locked else { return .unavailable }
        let target = draft.pickerTarget
        let binding = draft.binding
        guard let choice = try? await core.saveDraftModel(
            projectId: draft.projectId, selection: draft.selection,
            instanceId: instanceId, model: model, changes: changes
        ), !Task.isCancelled, draft.saveModel(choice, for: target, binding: binding) else { return .unavailable }
        return .saved
    }

    /// Save in the thread settings sheet. `.unavailable` means the catalog dropped the pick and
    /// nothing was sent; `nil` means the send failed (see `lastError`).
    func saveThreadModel(threadId: String, instanceId: String, model: String, changes: [String: String]) async -> FfiModelSave? {
        guard let core else { return nil }
        do {
            return try await core.saveThreadModelOptions(threadId: threadId, instanceId: instanceId, model: model, changes: changes)
        } catch {
            lastError = error.localizedDescription
            return nil
        }
    }

    /// Asks the server once for the models of the thread's provider in the thread's cwd.
    /// Keeps the thread's workspace models fresh while the picker is open; the core decides
    /// whether to scan. Returns milliseconds until it wants to be asked again, if ever.
    func scanWorkspaceModels(target: FfiModelPickerTarget) async -> UInt64? {
        guard let core else { return nil }
        return (try? await core.scanWorkspaceModels(target: target)) ?? nil
    }

    private var peekSteer = false

    func followUpSteers(_ threadId: String) -> Bool {
        if isPeek { return peekSteer }
        return UserDefaults.standard.bool(forKey: "steer.\(environmentId ?? scope).\(threadId)")
    }

    func setFollowUpSteers(_ steer: Bool, threadId: String) {
        if isPeek {
            peekSteer = steer
            return
        }
        UserDefaults.standard.set(steer, forKey: "steer.\(environmentId ?? scope).\(threadId)")
    }

    func stopThread(threadId: String) async {
        guard status == .connected, let core else { return }
        do {
            try await core.stopThread(threadId: threadId)
        } catch {
            lastError = error.localizedDescription
        }
    }

    /// Queued runs shown hidden or with new text while their action is on its way, by run id.
    private(set) var queuedOverrides: [String: QueuedOverride] = [:]
    /// Queued runs whose Send now or Remove is on its way.
    private(set) var queuedBusy: Set<String> = []

    /// Send now: steers the running turn, or starts the queued run when the thread is idle.
    /// The core picks, as desktop does. A failure shows under the composer.
    func sendQueuedNow(threadId: String, runId: String) async {
        guard status == .connected, let core, !queuedBusy.contains(runId) else { return }
        queuedBusy.insert(runId)
        defer { queuedBusy.remove(runId) }
        do {
            try await core.sendQueuedNow(threadId: threadId, runId: runId)
        } catch {
            composerDraft(.thread(threadId)).error = "Send now failed: " + connectionMessage(error)
        }
    }

    /// Remove: the row goes at once and comes back if the server refuses.
    func removeQueuedMessage(threadId: String, runId: String) async {
        if let messageId = QueuedMessage.localMessageId(runId) {
            await removeOutboxMessage(threadId: threadId, runId: runId, messageId: messageId)
            return
        }
        guard status == .connected, let core, !queuedBusy.contains(runId) else { return }
        let draft = composerDraft(.thread(threadId))
        if draft.queuedEdit?.runId == runId { draft.cancelQueuedEdit() }
        queuedBusy.insert(runId)
        queuedOverrides[runId] = .removed
        defer { queuedBusy.remove(runId) }
        do {
            try await core.cancelQueuedMessage(threadId: threadId, runId: runId)
        } catch {
            queuedOverrides[runId] = nil
            draft.error = "Could not remove queued message: " + connectionMessage(error)
        }
    }

    /// Save in queued edit mode (desktop `submit` while `editing_queued`): the earlier draft comes
    /// back at once and the row shows the new text. If the server refuses, the row shows its old
    /// text again and, unless something new was typed, the edit reopens with what was written.
    func saveQueuedEdit(threadId: String) async {
        let draft = composerDraft(.thread(threadId))
        if let edit = draft.queuedEdit, let messageId = QueuedMessage.localMessageId(edit.runId) {
            await saveOutboxEdit(threadId: threadId, draft: draft, edit: edit, messageId: messageId)
            return
        }
        guard status == .connected, let core, let edit = draft.queuedEdit, !draft.locked else { return }
        let text = draft.text.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !text.isEmpty else { return }
        let newFiles = draft.files
        let kept = edit.keptAttachmentIds
        draft.error = nil
        draft.queuedEdit = nil
        draft.text = edit.savedText
        draft.files = edit.savedFiles
        queuedOverrides[edit.runId] = .edited(text)
        do {
            try await core.editQueuedMessage(
                threadId: threadId, runId: edit.runId, text: text, keptAttachmentIds: kept,
                files: newFiles.map(\.ffi))
        } catch {
            queuedOverrides[edit.runId] = nil
            if draft.queuedEdit == nil, draft.text == edit.savedText {
                draft.queuedEdit = edit
                draft.text = text
                draft.files = newFiles
            }
            draft.error = "Could not update queued message: " + connectionMessage(error)
        }
    }

    /// Remove on a reply still on this device: it is withdrawn there and never sent. Offline too.
    private func removeOutboxMessage(threadId: String, runId: String, messageId: String) async {
        guard let core, !queuedBusy.contains(runId) else { return }
        let draft = composerDraft(.thread(threadId))
        if draft.queuedEdit?.runId == runId { draft.cancelQueuedEdit() }
        queuedBusy.insert(runId)
        defer { queuedBusy.remove(runId) }
        do {
            try await core.cancelOutbox(messageId: messageId)
        } catch {
            draft.error = "Could not remove the message: " + connectionMessage(error)
        }
    }

    /// Save on a reply still on this device: its text (and the files kept) change in place.
    /// Files added while editing would be lost, so they stay in the draft for a new message.
    private func saveOutboxEdit(threadId: String, draft: ComposerDraft, edit: QueuedEdit, messageId: String) async {
        guard let core, !draft.locked else { return }
        let text = draft.text.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !text.isEmpty || !edit.attachments.isEmpty else { return }
        guard draft.files.isEmpty else {
            draft.error = "Send new files as a new message."
            return
        }
        draft.error = nil
        draft.queuedEdit = nil
        draft.text = edit.savedText
        draft.files = edit.savedFiles
        do {
            try await core.editOutbox(messageId: messageId, text: text, keptAttachmentIds: edit.keptAttachmentIds)
        } catch {
            if draft.queuedEdit == nil, draft.text == edit.savedText {
                draft.queuedEdit = edit
                draft.text = text
            }
            draft.error = "Could not update the message: " + connectionMessage(error)
        }
    }

    /// Drops the overrides the server's queue now agrees with: a removed run gone, an edited run
    /// gone or showing its new text.
    func settleQueuedOverrides(_ queue: [QueuedMessage]) {
        let texts = Dictionary(queue.map { ($0.runId, $0.text) }, uniquingKeysWith: { first, _ in first })
        for (runId, override) in queuedOverrides {
            switch override {
            case .removed where texts[runId] == nil: queuedOverrides[runId] = nil
            case let .edited(text) where texts[runId] == nil || texts[runId] == text: queuedOverrides[runId] = nil
            default: break
            }
        }
    }

    func respondApproval(threadId: String, requestId: String, decision: FfiApprovalDecision) async {
        guard status == .connected, let core else { return }
        do {
            try await core.respondApproval(threadId: threadId, requestId: requestId, decision: decision)
        } catch {
            lastError = error.localizedDescription
        }
    }

    func respondUserInput(threadId: String, requestId: String, answers: [FfiUserInputSubmission]) async {
        guard status == .connected, let core else { return }
        do {
            try await core.respondUserInput(threadId: threadId, requestId: requestId, answers: answers)
        } catch {
            lastError = error.localizedDescription
        }
    }

    func dismissUserInput(threadId: String, requestId: String) async {
        guard status == .connected, let core else { return }
        do {
            try await core.dismissUserInput(threadId: threadId, requestId: requestId)
        } catch {
            lastError = error.localizedDescription
        }
    }

    func answerSecretRequest(threadId: String, turnItemId: String, secret: String?) async {
        guard status == .connected, let core else { return }
        do {
            try await core.answerSecretRequest(threadId: threadId, turnItemId: turnItemId, secret: secret)
        } catch {
            lastError = error.localizedDescription
        }
    }

    func settleThread(threadId: String, settled: Bool) async {
        guard status == .connected, let core else { return }
        do {
            try await core.settleThread(threadId: threadId, settled: settled)
        } catch {
            lastError = error.localizedDescription
        }
    }

    func pinThread(threadId: String, pinned: Bool) async {
        guard status == .connected, let core else { return }
        do {
            try await core.pinThread(threadId: threadId, pinned: pinned)
        } catch {
            lastError = error.localizedDescription
        }
    }

    /// What the thread details sheet lists (the core's `thread_details`).
    func threadDetails(threadId: String) async -> FfiThreadDetails? {
        guard let core else { return nil }
        return await core.threadDetails(threadId: threadId)
    }

    /// The Git facts of a folder for the details sheet (`vcs.refreshStatus`, local only).
    func vcsStatus(cwd: String) async throws -> FfiVcsSummary? {
        guard status == .connected, let core else { return nil }
        return try await core.vcsStatus(cwd: cwd)
    }

    /// "Initialize Git" (`vcs.init`), as desktop's details card does.
    func initGit(cwd: String) async throws {
        guard status == .connected, let core else { throw URLError(.notConnectedToInternet) }
        try await core.initGit(cwd: cwd)
    }

    func renameThread(threadId: String, title: String) async {
        let trimmed = title.trimmingCharacters(in: .whitespacesAndNewlines)
        guard status == .connected, !trimmed.isEmpty, let core else { return }
        do {
            try await core.renameThread(threadId: threadId, title: trimmed)
        } catch {
            lastError = error.localizedDescription
        }
    }

    func deleteThread(threadId: String) async {
        guard status == .connected, let core else { return }
        do {
            try await core.deleteThread(threadId: threadId)
            discardThread(threadId)
        } catch {
            lastError = error.localizedDescription
        }
    }

    func markThreadUnread(threadId: String) async {
        guard status == .connected, let core else { return }
        do {
            try await core.markThreadUnread(threadId: threadId)
        } catch {
            lastError = error.localizedDescription
        }
    }

    var disabledOrbitLinks: [String] {
        UserDefaults.standard.stringArray(forKey: "disabledOrbitLinks") ?? []
    }

    func enableOrbitLink(_ id: String) {
        UserDefaults.standard.set(disabledOrbitLinks.filter { $0 != id }, forKey: "disabledOrbitLinks")
        Task { await discoverLinked() }
    }

    func removeLinked(_ id: String) {
        if let orbit = linked[id]?.fleetID {
            let disabled = UserDefaults.standard.stringArray(forKey: "disabledOrbitLinks") ?? []
            UserDefaults.standard.set(Array(Set(disabled + [orbit])), forKey: "disabledOrbitLinks")
        }
        forgetLinked(id)
    }

    private func forgetLinked(_ id: String) {
        if let child = linked.removeValue(forKey: id), child.session != nil {
            child.disconnect()
        } else {
            KeychainStore.clearSession(scope: id)
            try? FileManager.default.removeItem(at: Self.cacheDirectory(id))
        }
        linkedOrder.removeAll { $0 == id }
        UserDefaults.standard.set(linkedOrder, forKey: "linkedSessions")
        publications.invalidate()
    }

    private func clearLinkedSessions() {
        for id in UserDefaults.standard.stringArray(forKey: "linkedSessions") ?? [] {
            if let child = linked.removeValue(forKey: id) {
                child.disconnect()
            } else {
                KeychainStore.clearSession(scope: id)
                try? FileManager.default.removeItem(at: Self.cacheDirectory(id))
            }
        }
        linked.removeAll()
        linkedOrder.removeAll()
        UserDefaults.standard.removeObject(forKey: "offlineFleetNodes")
        UserDefaults.standard.removeObject(forKey: "linkedSessions")
        publications.invalidate()
    }

    func reconnect() {
        session?.retry()
    }

    func disconnect() {
        voiceCall.leaveServer()
        supersedeLinks()
        imageThumbnails.clear()
        discardComposerDrafts()
        coldLaunchSession = nil
        if scope.isEmpty {
            position = nil
            UserDefaults.standard.removeObject(forKey: Self.bookmarkKey)
            clearLinkedSessions()
        }
        if isPeek, let openThreadId { closeThread(openThreadId) }
        session?.signOut()
        if isPeek { session = nil }
        lastError = nil
    }

    @ObservationIgnored private var backgroundTask: UIBackgroundTaskIdentifier = .invalid

    private func endBackgroundTask() {
        guard backgroundTask != .invalid else { return }
        UIApplication.shared.endBackgroundTask(backgroundTask)
        backgroundTask = .invalid
    }

    func handleScenePhase(_ phase: ScenePhase) {
        perfMark(stage: "swift.scene_\(phase)")
        var stores = allOwners
        if let peek = agentPeek.destination?.owner { stores.append(peek) }
        switch phase {
        case .active:
            endBackgroundTask()
            for store in stores {
                store.inBackground = false
                store.session?.foreground()
            }
        case .background:
            guard !inBackground else { return }
            discoveryRun?.cancel()
            discoveryRun = nil
            demandRefreshTask?.cancel()
            let sessions = stores.compactMap(\.session)
            // Before the connection pauses, so the hang-up still goes out on it.
            let calls = stores.map(\.voiceCall)
            for call in calls { call.end(because: VoiceCallController.Text.background) }
            let task = UIApplication.shared.beginBackgroundTask(withName: "Save conversations") { [weak self] in
                self?.endBackgroundTask()
            }
            backgroundTask = task
            for store in stores {
                store.inBackground = true
                if let thread = store.openThreadId { store.persist(store.position, for: thread) }
                store.session?.background()
            }
            Task {
                await withTaskGroup(of: Void.self) { group in
                    for session in sessions {
                        group.addTask { await session.finishBackground() }
                    }
                    for call in calls { group.addTask { await call.released() } }
                }
                if backgroundTask == task { endBackgroundTask() }
            }
        default: break
        }
    }

    // MARK: - Thread links (orbit://thread/<environment>/<thread>)

    /// Opens a thread from a link, a message or a subagent receipt.
    ///
    /// A bare link (no task) opens as an ordinary thread link, as it always has. A task agent's
    /// link asks Hub first (`OrbitCore.resolveAgentLink`, passive reads only): nothing is pending
    /// and nothing connects until it answers.
    ///
    /// - `Live`: the conversation opens on the environment Hub confirmed.
    /// - `History`: the task's record opens in the Tasks tab, with a notice saying why.
    /// - `Revoked`: what the link showed is cleared and the refusal shown.
    /// - An error: shown; a transport error offers Try again.
    func open(_ link: ThreadLink, push: Bool = false) {
        let pending = PendingThreadLink(link: link, push: push)
        let generation = supersedeLinks()
        guard link.taskId != nil else {
            follow(pending, disposition: .notTaskAgent)
            return
        }
        let resolver = agentResolver()
        let epoch = identityEpoch
        resolvingLink = link
        let target = link.target
        linkResolution = Task { [weak self] in
            let result: Result<FfiAgentLinkDisposition, Error>
            do { result = .success(try await resolver(target)) } catch { result = .failure(error) }
            guard let self, !Task.isCancelled, generation == self.linkGeneration, epoch == self.identityEpoch else { return }
            self.resolvingLink = nil
            self.linkResolution = nil
            self.apply(result, to: pending, generation: generation)
        }
    }

    /// Try again on a retryable notice: resolves the same link again.
    func retryAgentLink(_ notice: AgentLinkNotice) {
        guard let retry = notice.retry, agentLinkNotice?.id == notice.id else { return }
        open(retry.link, push: retry.push)
    }

    /// The workspace showed the notice.
    func dismissAgentLinkNotice(_ notice: AgentLinkNotice) {
        if agentLinkNotice?.id == notice.id { agentLinkNotice = nil }
    }

    func agentResolver() -> @MainActor (FfiAgentLinkTarget) async throws -> FfiAgentLinkDisposition {
        if let resolveAgentLink { return resolveAgentLink }
        let linkOrbit = try? hubClient()
        return { target in
            guard let linkOrbit else { throw FfiAgentLinkError.Transport(message: "") }
            return try await linkOrbit.resolveAgentLink(target: target)
        }
    }

    /// Drops any link still being resolved, its pending thread and its notice, and returns the
    /// next generation.
    @discardableResult
    func supersedeLinks() -> UInt64 {
        agentPeek.cancel()
        linkGeneration &+= 1
        linkResolution?.cancel()
        linkResolution = nil
        resolvingLink = nil
        pendingThreadLink = nil
        agentLinkNotice = nil
        return linkGeneration
    }

    private func apply(_ result: Result<FfiAgentLinkDisposition, Error>, to pending: PendingThreadLink, generation: UInt64) {
        switch result {
        case let .success(disposition):
            switch disposition {
            case let .live(live):
                let link = ThreadLink(environmentId: live.environmentId, threadId: live.threadId, taskId: live.taskId,
                                      agentId: live.agentId, attemptId: pending.link.attemptId)
                follow(PendingThreadLink(link: link, push: pending.push), disposition: disposition)
            case .notTaskAgent:
                follow(pending, disposition: disposition)
            case let .history(history):
                agentLinkNotice = .history(history, id: generation, push: pending.push)
            case let .revoked(revocation):
                pendingThreadLink = nil
                agentLinkNotice = .revoked(revocation, id: generation)
            }
        case let .failure(error):
            agentLinkNotice = .error(error, link: pending, id: generation)
        }
    }

    /// Opens a link Hub resolved `Live`, or a bare one. Rust (`ConnSession.followAgentLink`)
    /// decides: this store keeps it only for its already known environment; any other opens in
    /// its environment's own scope, which never wakes an Instance.
    private func follow(_ pending: PendingThreadLink, disposition: FfiAgentLinkDisposition) {
        let link = pending.link
        if let child = linkedStore(for: link.environmentId) {
            // Tries again if that environment's last attempt failed.
            if child.session?.followAgentLink(environmentId: link.environmentId, disposition: disposition) != .held {
                pendingThreadLink = pending
            }
            return
        }
        switch session?.followAgentLink(environmentId: link.environmentId, disposition: disposition) {
        case .held?: return
        case .here?: pendingThreadLink = pending; return
        case .elsewhere?, nil: pendingThreadLink = pending
        }
        guard scope.isEmpty else { return }
        let child = CoreStore(scope: link.environmentId, publications: publications)
        child.fleetID = link.environmentId
        child.isOrbitInstance = true
        child.onThreadActivity = { [weak self] in self?.scheduleDemandRefresh() }
        registerLinked(child)
        _ = child.session?.connectAgentLink(environmentId: link.environmentId, disposition: disposition)
        scheduleDemandRefresh()
    }

    private func linkedStore(for environmentId: String) -> CoreStore? {
        linked[environmentId] ?? linked.values.first { $0.environmentId == environmentId }
    }

    /// Hands the pending link to the workspace once.
    func consumePendingLink() -> PendingThreadLink? {
        defer { pendingThreadLink = nil }
        return pendingThreadLink
    }

    // MARK: - Session events

    private static let sessionLog = Logger(subsystem: "com.nckrtl.conn.ios", category: "session")
    /// Thread-open timing: the open, its first snapshot and its first frame.
    static let openLog = Logger(subsystem: "com.nckrtl.conn.ios", category: "open")
    /// The opened thread whose first snapshot is not logged yet.
    @ObservationIgnored private var firstSnapshotLog: String?

    private func logFirstSnapshot(_ snapshot: FfiThreadSnapshot, source: String) {
        guard firstSnapshotLog == snapshot.threadId else { return }
        firstSnapshotLog = nil
        let agents = snapshot.entries.filter { if case .subagent = $0 { true } else { false } }.count
        Self.openLog.info("snapshot thread=\(snapshot.threadId, privacy: .public) source=\(source, privacy: .public) entries=\(snapshot.entries.count) subagents=\(agents) synchronized=\(snapshot.synchronized)")
    }

    /// One `.info` line per published state, so a cold start can be read back from the device log.
    /// It names the host only, and strips URLs in error text down to theirs.
    private func logState(_ s: FfiSessionState) {
        func text(_ value: String) -> String {
            let line = value.replacingOccurrences(of: "\\s+", with: " ", options: .regularExpression)
            let hostOnly = line.replacingOccurrences(
                of: "(https?://[^/\\s\"'<>)]+)[^\\s\"'<>)]*", with: "$1/…", options: .regularExpression
            )
            return String(hostOnly.prefix(300))
        }
        var parts = ["scope=\(scope.isEmpty ? "main" : scope)", "rev=\(s.revision)", "conn=\(s.connectionId)"]
        var errors: [String] = []
        switch s.phase {
        case let .idle(message):
            parts.append("phase=idle")
            if let message { errors.append(message) }
        case let .connecting(target):
            let name = switch target {
            case .primaryAgent: "primaryAgent"
            case .environment: "environment"
            }
            parts.append("phase=connecting target=\(name)")
        case let .live(status):
            switch status {
            case .connecting: parts.append("phase=live status=connecting")
            case .connected: parts.append("phase=live status=connected")
            case let .reconnecting(attempt): parts.append("phase=live status=reconnecting(\(attempt))")
            case let .failed(message):
                parts.append("phase=live status=failed")
                errors.append(message)
            }
        case let .failed(message, detail, _):
            parts.append("phase=failed")
            errors.append(message)
            if let detail { errors.append(detail) }
        case .suspended:
            parts.append("phase=suspended")
        case .agentLinkFailed:
            parts.append("phase=agentLinkFailed")
        }
        parts.append("failed_tries=\(s.failedTries)")
        parts.append("start_retries=\(s.startRetries)")
        parts.append("grace=\(s.inGrace ? "on" : "off")")
        parts.append("shows_offline=\(s.showsOffline)")
        if let host = s.serverUrl.flatMap({ URL(string: $0)?.host }) { parts.append("host=\(host)") }
        for (index, error) in errors.enumerated() {
            parts.append("\(index == 0 ? "error" : "detail")=\"\(text(error))\"")
        }
        let line = parts.joined(separator: " ")
        Self.sessionLog.info("\(line, privacy: .public)")
        // The last state changes, shown when the "Not connected" pill is tapped.
        sessionHistory.append(Date().formatted(date: .omitted, time: .standard) + "  " + line)
        if sessionHistory.count > 15 { sessionHistory.removeFirst(sessionHistory.count - 15) }
    }

    func handleState(_ newState: FfiSessionState) {
        if let state, newState.revision <= state.revision { return }
        if let peekEvent {
            guard session != nil else { return }
            switch newState.phase {
            case let .agentLinkFailed(reason):
                peekEvent(reason == .accessDenied || reason == .notANode ? .denied : .failed)
                return
            case .idle, .failed, .suspended, .live(.failed), .live(.reconnecting):
                peekEvent(.failed)
                return
            case .connecting, .live:
                break
            }
        } else {
            logState(newState)
        }
        // The open thread stays: the session resubscribes it on the new connection. Only a switch
        // to another server drops it, with that server's inbox.
        let savedIdentity = coldLaunchSession?.environmentId ?? coldLaunchSession?.orbitServerId
        let differentPrimary = savedIdentity != nil && newState.environmentId != nil && newState.environmentId != savedIdentity
        if newState.identityEpoch != state?.identityEpoch ?? 0 || differentPrimary {
            // A link the old account or server was resolving, or showed, is not this one's.
            supersedeLinks()
            imageThumbnails.clear()
            discardComposerDrafts()
            coldLaunchSession = nil
            setShell(nil)
            offlineReader = nil
            discoveredPrimary = nil
            machineNodes = []
            primaryAgentId = nil
            hasFleetAnswer = false
            orbitOff = false
            hasPrimaryInventory = false
            voiceCall.leaveServer()
            openThread = nil
            coveredThread = nil
            openThreadId = nil
        }
        // The pump may publish its first inventory before the session attaches its core.
        let wasAttached: Bool = if case .live = state?.phase { state?.connectionId == newState.connectionId } else { false }
        state = newState
        voiceCall.connectionChanged(to: liveConnection)
        if case .live = newState.phase, !wasAttached { handleShell(connectionId: newState.connectionId) }
        if newState.hasConnected { coldLaunchSession = nil }
        switch newState.phase {
        case let .idle(message):
            if let message { lastError = message }
            else {
                setShell(nil)
                offlineReader = nil
                hasPrimaryInventory = false
                discoveredPrimary = nil
            }
        case let .live(status):
            if status == .connected { lastError = nil }
        default:
            break
        }
        updateWorkspaceVisibility()
        publications.invalidate()
        if case .live = newState.phase, let core {
            uploads.use(core, connection: newState.connectionId)
        } else {
            uploads.use(nil, connection: nil)
        }
        if newState.offlineReady, readerConnection != newState.connectionId, let reader = session?.offlineReader() {
            showOffline(reader, connection: newState.connectionId)
        }
    }

    /// The connection's image cache and prompt reader, once its device database is open.
    private func showOffline(_ reader: OfflineReader, connection: UInt64) {
        readerConnection = connection
        offlineReader = reader
        updateWorkspaceVisibility()
    }

    fileprivate func handleShell(connectionId: UInt64) {
        guard session?.state().connectionId == connectionId else { return }
        publications.submit(scope: scope) { [weak self] in
            guard let self, let snapshot = session?.publishedShell(connectionId: connectionId) else { return }
            draftScopeRevision &+= 1
            setShell(snapshot)
            updateWorkspaceVisibility()
        }
    }

    func handleThread(_ snapshot: FfiThreadSnapshot, connectionId: UInt64) {
        guard session?.state().connectionId == connectionId else { return }
        // An equal snapshot would still re-run every view that reads the thread.
        if openThreadId == snapshot.threadId, openThread == nil { perfMark(stage: "swift.first_open_snapshot") }
        guard openThreadId == snapshot.threadId else { return }
        // Revisions grow across connections: a lower one was overtaken on its way here.
        if let shown = publishedThread, shown.threadId == snapshot.threadId, snapshot.revision < shown.revision { return }
        guard acceptHistory(snapshot, connectionId: connectionId) else { return }
        resyncing = false
        if publishedThread?.takeRevision(of: snapshot) != true {
            logFirstSnapshot(snapshot, source: "core")
            BodyCount.tick("store.thread")
            openThread = snapshot
            if snapshot.synchronized { peekEvent?(.ready) }
            if scope.isEmpty {
                scheduleDemandRefresh()
            } else {
                onThreadActivity?()
            }
        }
    }

    /// Text added to a streaming entry of the open thread. It applies only to the exact revision
    /// and length it was made for, and touches that entry and its row alone; anything else waits
    /// for the core's full snapshot.
    func handleThreadAppend(_ append: FfiThreadAppend, connectionId: UInt64) {
        guard session?.state().connectionId == connectionId, openThreadId == append.threadId,
              // A jump shows nothing until its own snapshot.
              pendingSeek == nil else { return }
        if let shown = publishedThread, shown.threadId == append.threadId, append.revision <= shown.revision { return }
        guard let entry = publishedThread?.apply(append) else {
            if !resyncing, let core {
                resyncing = true
                core.resyncThread(threadId: append.threadId)
            }
            return
        }
        BodyCount.tick("store.append")
        if let streamingRows, streamingRows.threadId == append.threadId, streamingRows.show(entry) { return }
        // No row takes it: the views read the thread again.
        withMutation(keyPath: \.openThread) {}
    }

    /// The thread's stream reported `thread.deleted` on this store's connection. A thread missing
    /// from the shell is not deleted (older settled threads are left out), so only this and a
    /// successful delete clear a draft.
    fileprivate func handleThreadDeleted(_ threadId: String, connectionId: UInt64) {
        guard session?.state().connectionId == connectionId else { return }
        if openThreadId == threadId { peekEvent?(.failed) }
        discardThread(threadId)
    }

    private func discardThread(_ threadId: String) {
        drafts[.thread(threadId)] = nil
        voiceCall.end(on: threadId)
        if openThreadId == threadId {
            position = nil
            pendingSeek = nil
        }
        persist(nil, for: threadId)
    }

    fileprivate func handleError(_ message: String) {
        if let peekEvent { peekEvent(.failed); return }
        lastError = message
    }

    fileprivate func handleProvidersChanged() {
        providersRevision &+= 1
    }
}

extension FfiThreadSnapshot {
    /// Becomes `next` when only the revision differs. False, unchanged, when anything else does,
    /// down to the spelling of equal text: a revision names exact content, which appends extend.
    mutating func takeRevision(of next: Self) -> Bool {
        var renamed = self
        renamed.revision = next.revision
        guard renamed == next else { return false }
        var (bytes, nextBytes): ([UInt8], [UInt8]) = ([], [])
        FfiConverterTypeFfiThreadSnapshot.write(renamed, into: &bytes)
        FfiConverterTypeFfiThreadSnapshot.write(next, into: &nextBytes)
        guard bytes == nextBytes else { return false }
        self = renamed
        return true
    }

    /// Adds `append` to its entry in place and returns the entry, or changes nothing and returns
    /// nil when it was made for another thread, revision or text.
    mutating func apply(_ append: FfiThreadAppend) -> FfiTimelineEntry? {
        guard threadId == append.threadId, revision == append.baseRevision,
              // Streaming entries are at the end of the window.
              let index = entries.lastIndex(where: { $0.entryId == append.entryId }) else { return nil }
        let next: FfiTimelineEntry
        switch entries[index] {
        case let .assistant(id, text, true, _, runId, status) where text.utf8.count == append.baseLength:
            next = .assistant(id: id, markdown: text + append.text, streaming: true,
                              createdAt: append.createdAt, runId: runId, status: status)
        case let .thinking(id, text, true, runId, durationMs) where text.utf8.count == append.baseLength:
            next = .thinking(id: id, text: text + append.text, streaming: true, runId: runId, durationMs: durationMs)
        default:
            return nil
        }
        entries[index] = next
        revision = append.revision
        return next
    }
}

/// Stores what Rust hands over in this store's Keychain scope, and hops session events to the
/// main actor.
private final class SessionBridge: SessionListener, @unchecked Sendable {
    private weak var store: CoreStore?
    private let scope: String?

    init(store: CoreStore, scope: String?) {
        self.store = store
        self.scope = scope
    }

    func onState(state: FfiSessionState) {
        Task { @MainActor [weak store] in store?.handleState(state) }
    }

    func onSave(session: FfiSavedSession?) {
        guard let scope else { return }
        if let session {
            KeychainStore.saveSession(
                serverURL: session.serverUrl,
                bearerToken: session.bearer,
                orbitServerId: session.orbitServerId,
                orbitInstanceId: session.orbitInstanceId,
                environmentId: session.environmentId,
                scope: scope
            )
        } else {
            KeychainStore.clearSession(scope: scope)
        }
    }

    func onShellChanged(connectionId: UInt64) {
        Task { @MainActor [weak store] in store?.handleShell(connectionId: connectionId) }
    }

    func onThread(connectionId: UInt64, snapshot: FfiThreadSnapshot) {
        Task { @MainActor [weak store] in store?.handleThread(snapshot, connectionId: connectionId) }
    }

    func onThreadAppend(connectionId: UInt64, append: FfiThreadAppend) {
        Task { @MainActor [weak store] in store?.handleThreadAppend(append, connectionId: connectionId) }
    }

    func onThreadDeleted(connectionId: UInt64, threadId: String) {
        Task { @MainActor [weak store] in store?.handleThreadDeleted(threadId, connectionId: connectionId) }
    }

    func onError(message: String) {
        Task { @MainActor [weak store] in store?.handleError(message) }
    }


    func onProvidersChanged() {
        Task { @MainActor [weak store] in store?.handleProvidersChanged() }
    }
}

/// Hub's pull request notices, handed over on the main actor.
private final class PullRequestsListener: OrbitListener, @unchecked Sendable {
    private let changed: @MainActor () -> Void

    init(_ changed: @escaping @MainActor () -> Void) { self.changed = changed }

    func onTasksChanged(taskId: Int64?) {}
    func onRealtimeStatus(status: FfiTasksLiveStatus) {}
    func onFleetChanged() {}
    func onProfileChanged() {}
    func onPullRequestsChanged() {
        Task { @MainActor [changed] in changed() }
    }
}

/// The message an error carries, without the Swift type around it.
func connectionMessage(_ error: Error) -> String {
    guard let error = error as? FfiError else { return error.localizedDescription }
    switch error {
    case let .Connection(message), let .Auth(message), let .Rpc(message), let .Orbit(message, _),
         let .InvalidUrl(message), let .InvalidInput(message), let .InvalidTheme(message):
        return message
    case .Closed: return "Connection closed."
    }
}
