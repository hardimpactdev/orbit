import Foundation
import Observation
import OSLog
import SwiftUI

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

/// One environment's store: the main one (`scope` empty) or a linked one. It renders its
/// `ConnSession`'s state. Rust owns the connection: which attempt counts, its status, what Retry
/// repeats, when to re-pair, and the offline cache.
@MainActor
@Observable
final class CoreStore {
    private(set) var state: FfiSessionState?
    private(set) var shell: FfiShellSnapshot?
    private(set) var linkDirectoryVersion: Int = 0
    @ObservationIgnored private var linkIdentities: [String: ProjectIdentity] = [:]

    /// The Project a thread link to `threadId` shows: the Hub's identity where it covers the
    /// thread, else Station's filing or project.
    func linkProject(threadId: String) -> ProjectIdentity? {
        linkIdentities[threadId]
    }

    private func setShell(_ snapshot: FfiShellSnapshot?) {
        guard shell != snapshot else { return }
        shell = snapshot
        updateLinkDirectory(from: snapshot)
    }

    private func updateLinkDirectory(from snapshot: FfiShellSnapshot?) {
        guard let snapshot else {
            if !linkIdentities.isEmpty {
                linkIdentities.removeAll(keepingCapacity: true)
                linkDirectoryVersion &+= 1
            }
            return
        }
        let projects = Dictionary(uniqueKeysWithValues: snapshot.projects.map { ($0.id, $0) })
        var next: [String: ProjectIdentity] = Dictionary(minimumCapacity: snapshot.threads.count)
        for thread in snapshot.threads {
            let identity = ProjectIdentity.thread(thread, project: projects[thread.projectId])
            if identity.label != nil { next[thread.id] = identity }
        }
        if next != linkIdentities {
            linkIdentities = next
            linkDirectoryVersion &+= 1
        }
    }
    private let publications: InboxPublications
    private(set) var openThread: FfiThreadSnapshot?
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
        guard let data = UserDefaults.standard.data(forKey: Self.bookmarkKey) else { return [] }
        return (try? JSONDecoder().decode([Bookmark].self, from: data)) ?? []
    }

    /// Keep only lightweight reading positions across eviction and launches. Absence follows live.
    private func persist(_ position: FeedPosition?, for thread: String) {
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
    /// A thread to show, set once a link's Hub-first resolution allows it; the workspace consumes
    /// it.
    var pendingLink: ThreadLink? { pendingThreadLink?.link }
    private(set) var pendingThreadLink: PendingThreadLink?
    /// A task agent's link that opened no conversation (history, a refusal or an error).
    private(set) var agentLinkNotice: AgentLinkNotice?
    /// The link Hub is being asked about. A newer link, a sign-out or an account or primary
    /// environment change supersedes it.
    private(set) var resolvingLink: ThreadLink?
    /// Asks Hub where a link stands (`OrbitCore.resolveAgentLink`). Tests replace it.
    @ObservationIgnored var resolveAgentLink: (@MainActor (FfiAgentLinkTarget) async throws -> FfiAgentLinkDisposition)?
    @ObservationIgnored private var linkResolution: Task<Void, Never>?
    /// Bumped by every link and by anything that supersedes one; a resolution applies only under
    /// the generation it started with.
    @ObservationIgnored private var linkGeneration: UInt64 = 0
    /// Bumped whenever the server's provider list changes; model pickers re-read on it.
    private(set) var providersRevision = 0
    @ObservationIgnored private var drafts: [ComposerDraftKey: ComposerDraft] = [:]
    /// The files of replies still uploading, by their pending attachment id (`pending:<key>:<n>`),
    /// so the pending row shows them and their copies live until the upload has read them.
    @ObservationIgnored private(set) var pendingUploads: [String: ComposerFile] = [:]

    func composerDraft(_ key: ComposerDraftKey, initialText: String = "") -> ComposerDraft {
        if let existing = drafts[key] { return existing }
        let draft = ComposerDraft(text: initialText)
        draft.uploads = uploads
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

    @ObservationIgnored private var session: ConnSession?
    @ObservationIgnored private var projectIdentityTask: Task<Void, Never>?
    @ObservationIgnored private var projectIdentityAgain = false
    /// The live connection the Hub Project identity was last refreshed for.
    @ObservationIgnored private var projectIdentityConnection: UInt64?
    @ObservationIgnored private var hubOrbit: OrbitCore?
    private var core: ConnCore? { session?.core() }
    /// The account whose held session this store's Hub confirmed (`nil` until it confirms one).
    /// It keys local review drafts only; it is never given to a panel.
    var reviewAccount: String? { session?.confirmedAccount() }

    private func orbitCore() throws -> OrbitCore {
        if let hubOrbit { return hubOrbit }
        let created = try OrbitCore(gatewayUrl: nil)
        hubOrbit = created
        return created
    }

    func hubResolveProjectSlug(repository: String, number: Int, host: String?) async throws -> String {
        struct LookupEntry: Decodable { let projectSlug: String?; let projectId: String }
        struct LookupEnvelope: Decodable { let entry: LookupEntry }
        let orbit = try orbitCore()
        let raw = try await orbit.lookupPullRequestJson(
            repository: repository,
            number: Int64(number),
            host: host
        )
        let lookup = try JSONDecoder().decode(LookupEnvelope.self, from: Data(raw.utf8))
        return lookup.entry.projectSlug ?? lookup.entry.projectId
    }

    func hubShowPullRequestView<T: Decodable>(
        project: String?,
        repository: String,
        host: String?,
        number: Int,
        view: String,
        cursor: String? = nil,
        as: T.Type
    ) async throws -> T {
        let orbit = try orbitCore()
        let resolvedProject: String
        if let project, !project.isEmpty {
            resolvedProject = project
        } else {
            resolvedProject = try await hubResolveProjectSlug(repository: repository, number: number, host: host)
        }
        let raw = try await orbit.showPullRequestViewJson(
            project: resolvedProject,
            number: Int64(number),
            view: view,
            commit: nil,
            cursor: cursor,
            oldPath: nil,
            newPath: nil,
            changeType: nil
        )
        return try JSONDecoder().decode(DataEnvelope<T>.self, from: Data(raw.utf8)).data
    }

    func hubPostPullRequestWrite(
        project: String?,
        repository: String,
        host: String?,
        number: Int,
        endpoint: String,
        payload: [String: Any]
    ) async throws {
        let orbit = try orbitCore()
        let resolvedProject: String
        if let project, !project.isEmpty {
            resolvedProject = project
        } else {
            resolvedProject = try await hubResolveProjectSlug(repository: repository, number: number, host: host)
        }
        let data = try JSONSerialization.data(withJSONObject: payload)
        let json = String(decoding: data, as: UTF8.self)
        _ = try await orbit.postPullRequestWriteJson(
            project: resolvedProject,
            number: Int64(number),
            endpoint: endpoint,
            payloadJson: json
        )
    }

    func pullRequest<T: Decodable>(_ operation: FfiPullRequestOperation, input: [String: Any], as: T.Type) async throws -> T {
        guard let core else { throw URLError(.notConnectedToInternet) }
        let data = try JSONSerialization.data(withJSONObject: input)
        let response = try await core.pullRequest(operation: operation, input: String(decoding: data, as: UTF8.self))
        return try JSONDecoder().decode(T.self, from: Data(response.utf8))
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
    private var lastFleetAttempt: Date?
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
            try? FileManager.default.removeItem(at: Self.projectCacheDirectory(scope))
        }
        var gatewayURL: String?
        #if DEBUG && targetEnvironment(simulator)
        gatewayURL = ProcessInfo.processInfo.environment["CONN_TEST_TASK_GATEWAY"]
        if arguments.contains("--test-unreachable-gateway") { gatewayURL = "https://127.0.0.1:1" }
        #endif
        perfMark(stage: "swift.store_session_new")
        do {
            session = try ConnSession(
                gatewayUrl: gatewayURL,
                cacheDirectory: Self.cacheDirectory(scope).path,
                listener: SessionBridge(store: self, scope: scope)
            )
            try session?.setProjectCacheDirectory(directory: Self.projectCacheDirectory(scope).path)
        } catch {
            lastError = error.localizedDescription
        }
        // A session saved by the removed manual pairing (no Orbit server id) is discarded: it
        // neither reconnects nor draws its old Station's threads at launch.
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
            // A saved linked machine reconnects at once with its saved credentials, beside the
            // primary and inside the launch grace window. It used to sit suspended until the
            // primary connected and discovery woke it, which showed "Not connected" and blocked
            // sending in its threads for a long while after every cold launch. Discovery still
            // suspends machines Orbit no longer lists or that are asleep.
            session?.restore(saved: saved)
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
        // Only a link Hub already resolved counts; one still being resolved connects nothing.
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
        guard scope.isEmpty, status == .connected, environmentId != nil else { return }
        demandRefreshTask?.cancel()
        demandRefreshTask = Task { [weak self] in
            try? await Task.sleep(for: .milliseconds(350))
            guard let self, !Task.isCancelled, status == .connected else { return }
            let next = await collectWorkDemand()
            guard !Task.isCancelled, next != lastWorkDemand else { return }
            await discoverLinked()
        }
    }

    func discoverLinked() async {
        guard scope.isEmpty, !discovering, let session, status == .connected, let primary = environmentId else { return }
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
            let targets = discovery.targets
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
                let key = existing?.scope ?? credentials.first { $0.value.orbitServerId == id }?.key ?? UUID().uuidString
                let child = existing ?? CoreStore(scope: key, deferOrbit: true, publications: publications)
                child.fleetID = id
                child.fleetLabel = target.displayTitle
                child.isOrbitInstance = !target.isNode
                child.onThreadActivity = { [weak self] in self?.scheduleDemandRefresh() }
                registerLinked(child)
                if let instanceId = target.instanceId {
                    KeychainStore.markOrbitInstance(instanceId, serverId: id, scope: key)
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
            if !Task.isCancelled && environmentId == primary { discoveryError = connectionMessage(error) }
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

    /// The confirmed Hub Project identity cache (conn-ffi `CachedProjectSync`) of one scope.
    private static func projectCacheDirectory(_ scope: String) -> URL {
        URL.applicationSupportDirectory.appending(path: scope.isEmpty ? "project-identity" : "project-identity-" + scope)
    }

    // MARK: - Hub Project identity

    /// Projects the Hub's Project names and icons into this store's thread list through the
    /// shared cache lifecycle (conn-ffi `ConnSession.refreshProjectIdentity`): a live
    /// `GET /conn/me` confirms the Hub and account, that scope's cached identity shows until a
    /// live `project-sync` read replaces it, and a 401/403 withdraws it. Runs at each new live
    /// connection and on foreground, one read at a time; a request during a read runs once more
    /// after it. Rust drops answers that a sign-out or an account or Hub switch superseded.
    private func refreshProjectIdentity() {
        guard let session else { return }
        guard projectIdentityTask == nil else {
            projectIdentityAgain = true
            return
        }
        projectIdentityTask = Task { [weak self] in
            do {
                _ = try await session.refreshProjectIdentity()
            } catch {
                Self.sessionLog.info("project identity: \(error.localizedDescription, privacy: .public)")
            }
            guard let self else { return }
            projectIdentityTask = nil
            if projectIdentityAgain {
                projectIdentityAgain = false
                if status == .connected { refreshProjectIdentity() }
            }
        }
    }

    // MARK: - Hub Project icon edits

    /// Moves on at each sign-out and account or server switch, so an icon editor opened before
    /// closes and its write's answer is dropped (`ProjectIconEditorModel`).
    private(set) var projectIconScope: UInt64 = 0
    @ObservationIgnored private var iconWriteScope = ProjectIconWriteScope()

    private func endProjectIconEdits() {
        iconWriteScope.invalidate()
        projectIconScope = iconWriteScope.epoch
    }

    /// The Hub Project `slug` as an icon edit names it: its icon and the `icon_revision` the
    /// session's live `project-sync` read confirmed. `nil` for a Station-only filing, while only
    /// the cache is shown, or with no confirmed account: the edit action is then not offered,
    /// never sent with a guessed revision.
    func editableProjectIcon(slug: String) -> ProjectIconTarget? {
        guard !slug.isEmpty, let session else { return nil }
        _ = shell // a new projection reaches the shell: read again then
        return session.editableProjectIcons().first { $0.slug == slug }.map(ProjectIconTarget.init)
    }

    /// Reads the Hub's Project identity now and returns once the read (and any queued after it)
    /// finished.
    private func refreshProjectIdentityAndWait() async {
        refreshProjectIdentity()
        while let task = projectIdentityTask { await task.value }
    }

    /// Hands a confirmed failure's text to the editor.
    private static func iconWriteMessage(_ error: Error) -> String {
        if case let FfiError.Orbit(_, reason) = error, reason == .unreachable {
            return "Orbit can't be reached. Try again when you're back online."
        }
        return connectionMessage(error)
    }

    /// Sets or clears (`icon` `nil`, an explicit `null`) Project `slug`'s Hub icon through the
    /// session's confirmed Hub and account (conn-ffi `ConnSession.writeProjectIcon`),
    /// compare-and-set on `expectedRevision`. Every answer is followed by a read of the Hub's
    /// Project identity, so each `ProjectFaviconView` shows what the Hub holds; nothing is applied
    /// locally. A conflict is returned, never resent. An answer that lands after a sign-out or an
    /// account or server switch is `.superseded`.
    func writeProjectIcon(slug: String, icon: ProjectIconChoice?, expectedRevision: Int64) async -> ProjectIconSaveResult {
        let scope = iconWriteScope.epoch
        guard let session else { return .superseded }
        let result: ProjectIconSaveResult
        do {
            switch try await session.writeProjectIcon(slug: slug, icon: icon?.ffi, expectedIconRevision: expectedRevision) {
            case let .written(icon, revision):
                result = .written(icon.map(ProjectIconChoice.init), revision: revision)
            case let .conflict(currentRevision):
                result = .conflict(currentRevision: currentRevision)
            case .superseded:
                result = .superseded
            }
        } catch {
            result = .failed(Self.iconWriteMessage(error))
        }
        guard scope == iconWriteScope.epoch, result != .superseded else { return .superseded }
        await refreshProjectIdentityAndWait()
        guard scope == iconWriteScope.epoch else { return .superseded }
        return result
    }

    // MARK: - Brief proposal submissions (Save draft, Save and start)

    /// Each proposal's Save draft / Save and start state, in memory only, keyed by identity epoch,
    /// environment, thread and proposal. It outlives the preview sheet, so closing and reopening it
    /// keeps the `submissionId` and any locked snapshot; sign-out and an account or server switch
    /// drop it all, and a relaunch never brings it back.
    private(set) var briefSubmissions: [BriefSubmissionKey: BriefSubmission] = [:]
    /// Bumped with every drop; an answer applies only under the generation its request began in.
    @ObservationIgnored private var briefSubmissionGeneration: UInt64 = 0
    /// Sends a draft to Hub (`OrbitCore.saveTaskDraft` / `saveAndStartTask`). Tests replace it.
    @ObservationIgnored var sendTaskDraft: (@MainActor (BriefSubmitAction, FfiTaskDraftSubmission) async throws -> FfiTaskSummary)?

    /// The submission key for a proposal shown in `threadId` on this store's environment, or `nil`
    /// before the environment is known.
    func briefSubmissionKey(threadId: String, proposalId: String) -> BriefSubmissionKey? {
        guard let environmentId else { return nil }
        return BriefSubmissionKey(identityEpoch: identityEpoch, environmentId: environmentId, threadId: threadId,
                                  proposalId: proposalId)
    }

    /// The proposal's submission. One never sent reads as a fresh one; its `submissionId` is
    /// minted and kept with its first request.
    func briefSubmission(_ key: BriefSubmissionKey) -> BriefSubmission {
        briefSubmissions[key] ?? BriefSubmission()
    }

    /// Save draft or Save and start from the editor's accepted fields (`nil` while it holds errors).
    /// Refused while a request is out, after no answer (Retry instead) and once a start is recorded.
    func submitBrief(_ action: BriefSubmitAction, key: BriefSubmissionKey, fields: BriefSubmissionFields?, editable: Bool) {
        guard key.identityEpoch == identityEpoch else { return }
        var submission = briefSubmission(key)
        guard let request = submission.submit(action, fields: fields, editable: editable) else { return }
        briefSubmissions[key] = submission
        send(request, key: key)
    }

    /// Retry after no answer: the exact snapshot with the same `submissionId`.
    func retryBrief(key: BriefSubmissionKey, editable: Bool) {
        guard key.identityEpoch == identityEpoch, var submission = briefSubmissions[key],
              let request = submission.retry(editable: editable) else { return }
        briefSubmissions[key] = submission
        send(request, key: key)
    }

    /// "Discard and start over": forgets the unconfirmed request and mints a fresh `submissionId`.
    func discardBrief(key: BriefSubmissionKey) {
        guard var submission = briefSubmissions[key], submission.canDiscard else { return }
        submission.discard()
        briefSubmissions[key] = submission
    }

    private func send(_ request: BriefSubmissionRequest, key: BriefSubmissionKey) {
        let generation = briefSubmissionGeneration
        let epoch = identityEpoch
        let transport: @MainActor (BriefSubmitAction, FfiTaskDraftSubmission) async throws -> FfiTaskSummary
        if let sendTaskDraft {
            transport = sendTaskDraft
        } else {
            do {
                let orbit = try orbitCore()
                transport = { action, draft in
                    switch action {
                    case .saveDraft: try await orbit.saveTaskDraft(draft: draft)
                    case .saveAndStart: try await orbit.saveAndStartTask(draft: draft)
                    }
                }
            } catch {
                // Nothing was sent: a definite refusal, never an ambiguous one.
                completeBrief(request, key: key, .failure(.Rejected(status: 0, code: nil, message: connectionMessage(error))))
                return
            }
        }
        Task { [weak self] in
            let result: Result<FfiTaskSummary, FfiTaskSubmitError>
            do {
                result = .success(try await transport(request.action, request.draft))
            } catch let error as FfiTaskSubmitError {
                result = .failure(error)
            } catch {
                // An answer Conn could not read: the draft may be saved.
                result = .failure(.Unreachable(message: String(describing: error)))
            }
            // Another account, server or sign-out since: the answer is not this session's.
            guard let self, generation == self.briefSubmissionGeneration, epoch == self.identityEpoch else { return }
            self.completeBrief(request, key: key, result)
        }
    }

    private func completeBrief(_ request: BriefSubmissionRequest, key: BriefSubmissionKey,
                               _ result: Result<FfiTaskSummary, FfiTaskSubmitError>) {
        guard var submission = briefSubmissions[key] else { return }
        submission.complete(request.token, result)
        briefSubmissions[key] = submission
    }

    /// Drops every submission and any answer still in flight.
    private func endBriefSubmissions() {
        briefSubmissionGeneration &+= 1
        briefSubmissions.removeAll()
    }

    /// Where a preview sheet stands now, for its navigation recheck.
    func briefSourceContext(threadId: String) -> BriefSourceContext {
        BriefSourceContext(identityEpoch: identityEpoch, environmentId: environmentId, threadId: threadId,
                           threadOpen: openThread?.threadId == threadId)
    }

    // MARK: - Session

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

    func setupFeed(thread: String) throws -> WorktreeSetupFeed {
        guard let core, status == .connected else { throw URLError(.notConnectedToInternet) }
        return try core.worktreeSetup(threadId: thread)
    }

    func openThread(_ threadId: String) {
        guard openThreadId != threadId else { return }
        perfMark(stage: "swift.open_thread_call")
        if let previous = openThreadId { persist(position, for: previous) }
        if let openThread { coveredThread = openThread }
        openThread = nil
        historyConnection = nil
        pendingSeek = nil
        lastHistory = nil
        position = bookmarks.first { $0.environment == attachmentEnvironment && $0.thread == threadId }?.position
        feedScroll = position.map { FeedScrollRequest(target: .item($0)) }
        Self.openLog.info("open thread=\(threadId, privacy: .public)")
        firstSnapshotLog = threadId
        openThreadId = threadId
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
    func submit(_ draft: ComposerDraft, for draftKey: ComposerDraftKey, to target: FfiComposerTarget) async -> String? {
        let reply: Bool = if case .reply = target { true } else { false }
        // A reply is saved on the device first and goes when the server is back; a new thread
        // needs the server now.
        guard status == .connected || reply, let core, drafts[draftKey] === draft, draft.hasContent, !draft.locked else { return nil }
        draft.error = nil
        let epoch = identityEpoch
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
            guard epoch == identityEpoch, drafts[draftKey] === draft else { return nil }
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

    /// The composer's model chip and the thread settings sheet's model list.
    func modelPicker(
        threadId: String,
        query: String = "",
        toggled: [String] = [],
        pending: (instanceId: String, model: String)? = nil
    ) async -> FfiModelPicker? {
        guard let core else { return nil }
        return await core.modelPicker(
            threadId: threadId,
            query: query,
            toggled: toggled,
            pendingInstanceId: pending?.instanceId,
            pendingModel: pending?.model
        )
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
    func scanThreadWorkspaceModels(threadId: String) async -> UInt64? {
        guard let core else { return nil }
        return (try? await core.scanThreadWorkspaceModels(threadId: threadId)) ?? nil
    }

    func followUpSteers(_ threadId: String) -> Bool {
        UserDefaults.standard.bool(forKey: "steer.\(environmentId ?? scope).\(threadId)")
    }

    func setFollowUpSteers(_ steer: Bool, threadId: String) {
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
        try? FileManager.default.removeItem(at: Self.projectCacheDirectory(id))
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
            try? FileManager.default.removeItem(at: Self.projectCacheDirectory(id))
        }
        linked.removeAll()
        linkedOrder.removeAll()
        UserDefaults.standard.removeObject(forKey: "linkedSessions")
        publications.invalidate()
    }

    func reconnect() {
        session?.retry()
    }

    func disconnect() {
        supersedeLinks()
        imageThumbnails.clear()
        discardComposerDrafts()
        coldLaunchSession = nil
        if scope.isEmpty {
            position = nil
            UserDefaults.standard.removeObject(forKey: Self.bookmarkKey)
            clearLinkedSessions()
        }
        // Signing out withdraws the Hub Project identity shown and stops the cache until a Hub
        // answer confirms an account again.
        session?.signOut()
        projectIdentityConnection = nil
        endProjectIconEdits()
        endBriefSubmissions()
        lastError = nil
    }

    func handleScenePhase(_ phase: ScenePhase) {
        perfMark(stage: "swift.scene_\(phase)")
        switch phase {
        case .active:
            session?.foreground()
            if status == .connected { refreshProjectIdentity() }
        case .background:
            if let openThreadId { persist(position, for: openThreadId) }
            session?.background()
        default: return
        }
        for child in linked.values { child.handleScenePhase(phase) }
    }

    // MARK: - Thread links (orbit://thread/<environment>/<thread>)

    /// Opens a thread from a link, a message or a Tasks panel handoff. Hub answers first
    /// (`OrbitCore.resolveAgentLink`, passive reads only): nothing is pending, no linked store is
    /// registered and no environment connects or wakes until it does. A newer link, a sign-out or
    /// an account or primary environment change drops the answer.
    ///
    /// - `Live`: the conversation opens on the environment Hub confirmed.
    /// - `NotTaskAgent` (a bare link without a task): an ordinary thread link, as before.
    /// - `History`: the workspace opens the hosted Tasks panel, which reads the kept history.
    /// - `Revoked`: what the link showed is cleared and the refusal shown.
    /// - An error: shown; a transport error offers Try again, never a cached or woken fallback.
    func open(_ link: ThreadLink, push: Bool = false) {
        let pending = PendingThreadLink(link: link, push: push)
        let generation = supersedeLinks()
        let epoch = identityEpoch
        let resolve: @MainActor (FfiAgentLinkTarget) async throws -> FfiAgentLinkDisposition
        if let resolveAgentLink {
            resolve = resolveAgentLink
        } else {
            do {
                let orbit = try orbitCore()
                resolve = { try await orbit.resolveAgentLink(target: $0) }
            } catch {
                agentLinkNotice = .error(FfiAgentLinkError.Transport(message: ""), link: pending, id: generation)
                return
            }
        }
        resolvingLink = link
        let target = link.target
        linkResolution = Task { [weak self] in
            let result: Result<FfiAgentLinkDisposition, Error>
            do { result = .success(try await resolve(target)) } catch { result = .failure(error) }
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

    /// Drops any link still being resolved, its pending thread and its notice, and returns the
    /// next generation.
    @discardableResult
    private func supersedeLinks() -> UInt64 {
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
            // `TaskAgentChat.route` decides; only an opened thread may connect its environment.
            switch (TaskAgentChat.route(Self.answer(disposition), for: pending), disposition) {
            case let (.open(opened), _):
                follow(opened, disposition: disposition)
            case let (.history(push), .history(history)):
                agentLinkNotice = .history(history, id: generation, push: push)
            case let (.refuse, .revoked(revocation)):
                pendingThreadLink = nil
                agentLinkNotice = .revoked(revocation, id: generation)
            case (.history, _), (.refuse, _):
                // `route` maps history and revocation only from those answers.
                pendingThreadLink = nil
            }
        case let .failure(error):
            agentLinkNotice = .error(error, link: pending, id: generation)
        }
    }

    /// Hub's answer as `TaskAgentChat` reads it.
    static func answer(_ disposition: FfiAgentLinkDisposition) -> TaskAgentChat.Answer {
        switch disposition {
        case let .live(live):
            .live(environmentId: live.environmentId, threadId: live.threadId, taskId: live.taskId, agentId: live.agentId)
        case .notTaskAgent: .notTaskAgent
        case .history: .history
        case .revoked: .revoked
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
        logState(newState)
        // The open thread stays: the session resubscribes it on the new connection. Only a switch
        // to another server drops it, with that server's inbox.
        let savedIdentity = coldLaunchSession?.environmentId ?? coldLaunchSession?.orbitServerId
        let differentPrimary = savedIdentity != nil && newState.environmentId != nil && newState.environmentId != savedIdentity
        if newState.identityEpoch != state?.identityEpoch ?? 0 || differentPrimary {
            // Another account or server: what the old one's Hub showed goes before its threads
            // draw. The next refresh confirms the new scope and shows only its cache.
            session?.resetProjectIdentity()
            projectIdentityConnection = nil
            endProjectIconEdits()
            endBriefSubmissions()
            // A link the old account or server was resolving, or showed, is not this one's.
            supersedeLinks()
            imageThumbnails.clear()
            discardComposerDrafts()
            coldLaunchSession = nil
            setShell(nil)
            offlineReader = nil
            discoveredPrimary = nil
            hasPrimaryInventory = false
            openThread = nil
            coveredThread = nil
            openThreadId = nil
        }
        // The pump may publish its first inventory before the session attaches its core.
        let wasAttached: Bool = if case .live = state?.phase { state?.connectionId == newState.connectionId } else { false }
        state = newState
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
            if status == .connected {
                lastError = nil
                if projectIdentityConnection != newState.connectionId {
                    projectIdentityConnection = newState.connectionId
                    refreshProjectIdentity()
                }
            }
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
            setShell(snapshot)
            updateWorkspaceVisibility()
        }
    }

    fileprivate func handleThread(_ snapshot: FfiThreadSnapshot, connectionId: UInt64) {
        guard session?.state().connectionId == connectionId else { return }
        acceptThread(snapshot, connectionId: connectionId)
    }

    /// A thread snapshot from the live connection `connectionId` (the caller checked it): it
    /// replaces the open one only for the open thread and when its history fits. The open-thread
    /// state it carries (goal, activity, request, unread) is drawn as the core supplied it.
    func acceptThread(_ snapshot: FfiThreadSnapshot, connectionId: UInt64) {
        // An equal snapshot would still re-run every view that reads the thread.
        if openThreadId == snapshot.threadId, openThread == nil { perfMark(stage: "swift.first_open_snapshot") }
        guard openThreadId == snapshot.threadId, acceptHistory(snapshot, connectionId: connectionId) else { return }
        if openThread != snapshot {
            logFirstSnapshot(snapshot, source: "core")
            BodyCount.tick("store.thread")
            openThread = snapshot
            if scope.isEmpty {
                scheduleDemandRefresh()
            } else {
                onThreadActivity?()
            }
        }
    }

    /// The thread's stream reported `thread.deleted` on this store's connection. A thread missing
    /// from the shell is not deleted (older settled threads are left out), so only this and a
    /// successful delete clear a draft.
    fileprivate func handleThreadDeleted(_ threadId: String, connectionId: UInt64) {
        guard session?.state().connectionId == connectionId else { return }
        discardThread(threadId)
    }

    private func discardThread(_ threadId: String) {
        drafts[.thread(threadId)] = nil
        if openThreadId == threadId {
            position = nil
            pendingSeek = nil
        }
        persist(nil, for: threadId)
    }

    fileprivate func handleError(_ message: String) {
        lastError = message
    }

    fileprivate func handleProvidersChanged() {
        providersRevision &+= 1
    }
}

/// A Gateway reply's `data` payload. Swift does not allow a type nested in a generic function.
private struct DataEnvelope<Payload: Decodable>: Decodable { let data: Payload }

/// Stores what Rust hands over in this store's Keychain scope, and hops session events to the
/// main actor.
private final class SessionBridge: SessionListener, @unchecked Sendable {
    private weak var store: CoreStore?
    private let scope: String

    init(store: CoreStore, scope: String) {
        self.store = store
        self.scope = scope
    }

    func onState(state: FfiSessionState) {
        Task { @MainActor [weak store] in store?.handleState(state) }
    }

    func onSave(session: FfiSavedSession?) {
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

private func connectionMessage(_ error: Error) -> String {
    guard let error = error as? FfiError else { return error.localizedDescription }
    switch error {
    case let .Connection(message), let .Auth(message), let .Rpc(message), let .Orbit(message, _),
         let .InvalidUrl(message), let .InvalidInput(message), let .InvalidTheme(message):
        return message
    case .Closed: return "Connection closed."
    }
}

// MARK: - ProjectIconWriting

extension CoreStore: ProjectIconWriting {}
