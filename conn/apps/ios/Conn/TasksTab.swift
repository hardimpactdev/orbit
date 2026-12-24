import CryptoKit
import Observation
import SwiftUI

// MARK: - Orbit binding (which Hub and profile the workspace is bound to)

/// The Hub and profile a `/me` read reached: what a kept Tasks list belongs to. The Hub is the
/// Gateway origin with its Fleet Root CA (`OrbitCore.orbitBinding`), so Hubs that share an origin,
/// such as the default Gateway address, stay apart. Only hashes of it reach the disk.
struct TasksScope: Hashable, Sendable {
    let hubKey: String
    let profile: String

    init(hubKey: String, profile: String) {
        self.hubKey = hubKey
        self.profile = profile
    }

    init(hub: String, profileId: Int64?) {
        self.init(hubKey: TasksCache.hash("hub:" + hub), profile: profileId.map { String($0) } ?? "none")
    }

    /// `nil` when the connection named no Hub: such an answer cannot be told from another Hub's.
    init?(_ binding: FfiOrbitBinding) {
        guard let hub = binding.hubIdentity, !hub.isEmpty else { return nil }
        self.init(hub: hub, profileId: binding.profileId)
    }
}

/// Which Hub and profile Orbit says this device is bound to, as the workspace knows it in this run.
/// The workspace starts it when it opens and it asks `/me` every 30 s while the workspace shows,
/// whatever the tab; the Tasks tab draws only the list kept for `current`. Never read from disk.
@MainActor
@Observable
final class OrbitBinding {
    typealias Answer = Result<TasksScope?, Error>

    /// The Hub and profile of the last answer; `nil` before one, or when it named no Hub.
    private(set) var current: TasksScope?
    /// Orbit answered `/me` in this run.
    private(set) var hasAnswered = false
    /// Every answer, with whether it changed `current`.
    @ObservationIgnored var onAnswer: ((Answer, _ changed: Bool) -> Void)?

    @ObservationIgnored private var inflight: Task<Answer, Never>?
    @ObservationIgnored private var poll: Task<Void, Never>?
    @ObservationIgnored private var orbit: OrbitCore?
    @ObservationIgnored private let loader: (@Sendable () async throws -> FfiOrbitBinding)?

    init(loader: (@Sendable () async throws -> FfiOrbitBinding)? = nil) {
        self.loader = loader
    }

    /// The read running now, if any.
    var pending: Task<Answer, Never>? { inflight }

    /// Asks now, then every `interval`, until `stop()`.
    func start(every interval: Duration = .seconds(30)) {
        guard poll == nil else { return }
        poll = Task { [weak self] in
            while !Task.isCancelled {
                await self?.refresh()
                try? await Task.sleep(for: interval)
            }
        }
    }

    func stop() {
        poll?.cancel()
        poll = nil
    }

    /// Asks `/me` once; a call while one runs shares its answer.
    @discardableResult
    func refresh() async -> Answer {
        if let inflight { return await inflight.value }
        let task = Task { [weak self] () -> Answer in
            guard let self else { return .failure(CancellationError()) }
            return await self.read()
        }
        inflight = task
        let answer = await task.value
        inflight = nil
        record(answer)
        return answer
    }

    /// An answer read elsewhere (the `/me` read paired with a list read). `notify: false` when the
    /// reader handles it itself.
    func record(_ answer: Answer, notify: Bool = true) {
        var changed = false
        if case let .success(scope) = answer {
            changed = !hasAnswered || scope != current
            current = scope
            hasAnswered = true
        }
        if notify { onAnswer?(answer, changed) }
    }

    private func read() async -> Answer {
        do {
            let binding: FfiOrbitBinding
            if let loader {
                binding = try await loader()
            } else {
                if orbit == nil { orbit = try OrbitCore(gatewayUrl: CoreStore.taskGateway) }
                guard let orbit else { throw URLError(.cannotConnectToHost) }
                binding = try await orbit.orbitBinding()
            }
            return .success(TasksScope(binding))
        } catch {
            return .failure(error)
        }
    }
}

// MARK: - TasksModel (port of useOrbitTaskList in orbitTasks.ts)

/// Every Orbit task this device may read. While the Tasks tab is on screen it follows Orbit's
/// realtime notices and reads the list again after each burst of them, like Conn mobile.
/// The rules for lanes, search, rows, errors and the cache format live in Rust (`conn-ffi`
/// `phone_board`).
///
/// The last list read is kept in the Caches directory per Hub and profile. Whose list a read is
/// comes from the `/me` read paired with it, so a list is only kept for the Hub and profile it was
/// read for. The tab draws only the list kept for the workspace's current binding
/// (`OrbitBinding.current`): at once when the workspace knows it, as soon as it learns it
/// otherwise. Rows of any other binding, and their Done cursor, give way. Offline, before the
/// workspace heard from Orbit at all, it draws the list kept for the binding Orbit named last.
@MainActor
@Observable
final class TasksModel {
    enum State {
        case loading
        case loaded(FfiPhoneTasks)
        case failed(FfiPhoneNotice)
    }

    private(set) var state: State = .loading
    private(set) var now = Date()
    private(set) var boundProfile: FfiOrbitBoundProfile?
    /// True while a page of older Done tasks loads.
    private(set) var isLoadingMoreDone = false
    /// The lane survives leaving the tab, like the other lists' filters.
    var lane: FfiTaskLane = .inProgress
    /// The workspace's binding the tab draws for.
    let binding: OrbitBinding

    @ObservationIgnored private var orbit: OrbitCore?
    @ObservationIgnored private var request: UInt64 = 0
    /// Moves when the rows on screen are replaced for another binding, or the tab leaves.
    @ObservationIgnored private var epoch: UInt64 = 0
    @ObservationIgnored private var visible = false
    @ObservationIgnored private var listener: TasksListener?
    @ObservationIgnored private var clock: Task<Void, Never>?
    @ObservationIgnored private var profileRefreshTask: Task<Void, Never>?
    @ObservationIgnored private var debounceTask: Task<Void, Never>?
    @ObservationIgnored private var refreshLoop: Task<Void, Never>?
    @ObservationIgnored private var trailingRead = false
    /// The user loaded older Done pages, so a refresh reads Done down to the oldest one shown.
    @ObservationIgnored private var keepsOlderDone = false
    /// Whose rows are on screen; `nil` when none are, or Orbit did not say whose they are.
    @ObservationIgnored private var shownScope: TasksScope?
    @ObservationIgnored private let cache: TasksCache
    @ObservationIgnored private let debounce: Duration
    @ObservationIgnored private let bindingLoader: (@Sendable () async throws -> FfiOrbitBinding)?
    @ObservationIgnored private let boundProfileLoader: (@Sendable () async throws -> FfiOrbitBoundProfile?)?
    @ObservationIgnored private let tasksLoader: (@Sendable (_ oldestDoneId: Int64?) async throws -> FfiPhoneTasks)?
    @ObservationIgnored private let moreDoneLoader: (@Sendable (String) async throws -> FfiPhoneDonePage)?
    @ObservationIgnored private let detailLoader: (@Sendable (Int64) async throws -> FfiTaskDetail)?

    /// - Parameters:
    ///   - binding: the workspace's binding; one of the model's own by default.
    ///   - bindingLoader: the `/me` read paired with each list read; `OrbitCore.orbitBinding()`
    ///     by default.
    ///   - tasksLoader: the list, with Done read down to the given task when it is not `nil`;
    ///     `phoneTasks` / `phoneTasksThroughDone` by default.
    ///   - cacheDirectory: where the lists are kept; the app's Caches directory by default.
    ///   - debounce: how long a burst of realtime notices may last before the list is read again.
    init(
        binding: OrbitBinding? = nil,
        bindingLoader: (@Sendable () async throws -> FfiOrbitBinding)? = nil,
        boundProfileLoader: (@Sendable () async throws -> FfiOrbitBoundProfile?)? = nil,
        tasksLoader: (@Sendable (_ oldestDoneId: Int64?) async throws -> FfiPhoneTasks)? = nil,
        moreDoneLoader: (@Sendable (String) async throws -> FfiPhoneDonePage)? = nil,
        detailLoader: (@Sendable (Int64) async throws -> FfiTaskDetail)? = nil,
        cacheDirectory: URL? = nil,
        debounce: Duration = .milliseconds(400)
    ) {
        self.binding = binding ?? OrbitBinding(loader: bindingLoader)
        self.bindingLoader = bindingLoader
        self.boundProfileLoader = boundProfileLoader
        self.tasksLoader = tasksLoader
        self.moreDoneLoader = moreDoneLoader
        self.detailLoader = detailLoader
        self.debounce = debounce
        cache = TasksCache(directory: cacheDirectory ?? TasksCache.defaultDirectory)
        self.binding.onAnswer = { [weak self] answer, changed in
            self?.bindingAnswered(answer, changed: changed)
        }
    }

    private static let emptyList = FfiPhoneTasks(tasks: [], runningDurationsMs: [:], laneCounts: nil, doneNextCursor: nil)

    /// The tab for `query`. Before the list arrives the lanes still show, with no tasks.
    func view(query: String) -> FfiPhoneTasksView {
        phoneTasksView(
            list: list ?? Self.emptyList,
            lane: lane,
            query: query,
            nowMs: Int64(now.timeIntervalSince1970 * 1000)
        )
    }

    var isLoaded: Bool { list != nil }

    /// Where the next page of older Done tasks starts; `nil` when all are loaded.
    var doneNextCursor: String? { list?.doneNextCursor }

    /// The notice waiting out its debounce, if any.
    var pendingInvalidation: Task<Void, Never>? { debounceTask }

    private var list: FfiPhoneTasks? {
        if case let .loaded(list) = state { return list }
        return nil
    }

    private var oldestDoneId: Int64? {
        list?.tasks.lazy.filter { $0.lane == .done }.map(\.id).min()
    }

    /// The tab came on screen: keep rows of the workspace's current binding (drop any other's),
    /// draw its kept list if none are shown, follow Orbit's notices, read the list and tick the
    /// row timers.
    func appear() {
        visible = true
        if list != nil, binding.hasAnswered, shownScope != binding.current {
            dropRows()
        }
        hydrate()
        if !binding.hasAnswered {
            Task { [binding] in await binding.refresh() }
        }
        if tasksLoader == nil {
            guard let orbit = orbitCore() else { return }
            let listener = TasksListener(model: self)
            self.listener = listener
            orbit.startRealtime(listener: listener)
        }
        read()
        clock?.cancel()
        clock = Task { [weak self] in
            // Re-renders every 30 s for the minute timers on running rows (`useNow`).
            while !Task.isCancelled {
                try? await Task.sleep(for: .seconds(30))
                self?.now = Date()
            }
        }
    }

    /// The tab left the screen: stop following Orbit's notices and discard reads still running.
    func disappear() {
        visible = false
        orbit?.stopRealtime()
        listener = nil
        clock?.cancel()
        clock = nil
        profileRefreshTask?.cancel()
        profileRefreshTask = nil
        debounceTask?.cancel()
        debounceTask = nil
        trailingRead = false
        request &+= 1
        epoch &+= 1
    }

    /// The workspace closed.
    func stop() {
        disappear()
    }

    /// Pull to refresh: the same single read as a realtime notice, awaited.
    func refresh() async {
        read()
        await refreshLoop?.value
    }

    /// Orbit says tasks changed. A burst of notices reads the list once, after it settles.
    func invalidate() {
        debounceTask?.cancel()
        debounceTask = Task { [weak self, debounce] in
            try? await Task.sleep(for: debounce)
            guard !Task.isCancelled, let self else { return }
            self.debounceTask = nil
            self.read()
        }
    }

    /// Reads the list. Only one read runs at a time: a request while one runs reads once more
    /// after it.
    func read() {
        if refreshLoop != nil {
            trailingRead = true
            return
        }
        refreshLoop = Task { [weak self] in
            guard let self else { return }
            repeat {
                self.trailingRead = false
                await self.load()
            } while self.trailingRead
            self.refreshLoop = nil
        }
    }

    /// Waits until no notice waits to be read, no read runs and the binding has no read running.
    func settle() async {
        while true {
            if let task = debounceTask ?? refreshLoop {
                await task.value
            } else if let pending = binding.pending {
                _ = await pending.value
                await Task.yield()
            } else {
                return
            }
        }
    }

    /// Refreshes `/api/v1/conn/me` (applying any renewed `profile_channel` back to the active
    /// follower in order) and pulls the bound profile's latest settings. Clears `boundProfile`
    /// when the device is no longer bound, and preserves it on error or cancellation. The
    /// workspace's binding is asked again too.
    func refreshProfile() {
        profileRefreshTask?.cancel()
        profileRefreshTask = Task { [weak self] in
            guard let self else { return }
            await self.loadBoundProfile()
            await self.binding.refresh()
        }
    }

    func loadBoundProfile() async {
        do {
            let profile: FfiOrbitBoundProfile?
            if let loader = boundProfileLoader {
                profile = try await loader()
            } else {
                guard let orbit = orbitCore() else { return }
                profile = try await orbit.boundProfile()
            }
            if !Task.isCancelled {
                self.boundProfile = profile
            }
        } catch {
            // Preserve the last known bound profile on transient errors or cancellation.
        }
    }

    /// Loads the next page of older Done tasks and adds the ones not shown yet; it is kept only
    /// when the `/me` read with it names the binding whose rows are on screen. A refusal that will
    /// not pass, on either read, forgets the list; any other failure keeps the row to try again.
    func loadMoreDone() async {
        guard let list, let cursor = list.doneNextCursor, !isLoadingMoreDone else { return }
        isLoadingMoreDone = true
        defer { isLoadingMoreDone = false }
        let started = epoch
        async let me = fetchBinding()
        let page = await fetchPage(cursor)
        let answer = await me
        guard epoch == started else { return }
        binding.record(answer, notify: false)
        if let refusal = Self.permanentReason(answer.error) {
            fail(refusal)
            return
        }
        if case let .success(scope) = answer {
            if let scope { remember(scope) }
            if scope != shownScope {
                // Another binding: this page is not for these rows.
                adopt(scope)
                return
            }
        }
        switch page {
        case let .success(page):
            // A refresh since replaced the list this page continues.
            guard let current = self.list, current.doneNextCursor == cursor else { return }
            keepsOlderDone = true
            let merged = phoneTasksAppendDone(list: current, page: page)
            state = .loaded(merged)
            if case let .success(scope?) = answer, scope == shownScope {
                cache.write(merged, scope: scope)
            }
        case let .failure(error):
            if let refusal = Self.permanentReason(error) { fail(refusal) }
            // Otherwise the row stays, so the user can try again.
        }
    }

    private func load() async {
        request &+= 1
        let current = request
        let through = keepsOlderDone ? oldestDoneId : nil
        // Whose list this is: the `/me` read alongside it.
        async let me = fetchBinding()
        let fresh = await fetchTasks(through)
        let answer = await me
        guard current == request else { return }
        binding.record(answer, notify: false)
        if let refusal = Self.permanentReason(answer.error) {
            // Orbit refuses this device: whatever the list said, it is no longer for it.
            fail(refusal)
            return
        }
        if case let .success(scope?) = answer { remember(scope) }
        switch fresh {
        case let .success(fresh):
            if keepsOlderDone, let needed = oldestDoneId, through.map({ needed < $0 }) ?? true {
                // Load more reached older tasks while this read ran: read down to them.
                trailingRead = true
                return
            }
            now = Date()
            // Unanswered, or no Hub named: the device's list now, drawn but kept for no one.
            let scope: TasksScope? = if case let .success(scope) = answer { scope } else { nil }
            if shownScope != scope { keepsOlderDone = false }
            state = .loaded(fresh)
            shownScope = scope
            if let scope { cache.write(fresh, scope: scope) }
        case let .failure(error):
            if case let .success(scope) = answer {
                adopt(scope)
            } else {
                restoreUnanswered()
            }
            fail(Self.reason(error))
        }
    }

    /// The workspace's binding answered (its own check, not a list read's).
    private func bindingAnswered(_ answer: OrbitBinding.Answer, changed: Bool) {
        switch answer {
        case let .success(scope):
            if let scope { remember(scope) }
            if changed || list == nil { adopt(scope) }
        case let .failure(error):
            if let refusal = Self.permanentReason(error) {
                fail(refusal)
            } else {
                restoreUnanswered()
            }
        }
    }

    /// Orbit will not serve tasks to this device on this Gateway until something changes there.
    private static func isPermanent(_ reason: FfiOrbitErrorReason) -> Bool {
        switch reason {
        case .notANode, .accessRequired, .extensionDisabled: true
        default: false
        }
    }

    private static func reason(_ error: Error) -> FfiOrbitErrorReason {
        if case let FfiError.Orbit(_, reason) = error { return reason }
        return .unreachable
    }

    private static func permanentReason(_ error: Error?) -> FfiOrbitErrorReason? {
        guard let error else { return nil }
        let reason = reason(error)
        return isPermanent(reason) ? reason : nil
    }

    /// A dropped connection or a Gateway outage (5xx) keeps the list on screen, also a kept one. A
    /// device that may no longer read tasks forgets every kept list; any other answer replaces it
    /// on screen.
    private func fail(_ reason: FfiOrbitErrorReason) {
        if reason == .unreachable || reason == .gateway, list != nil { return }
        if Self.isPermanent(reason) {
            cache.removeAll()
            keepsOlderDone = false
        }
        state = .failed(phoneTasksErrorText(reason: reason))
        shownScope = nil
    }

    /// The binding Orbit just named is the one named last, for drawing offline at the next launch.
    private func remember(_ scope: TasksScope) {
        if cache.last() != scope { cache.setLast(scope) }
    }

    /// Rows of another binding give way to the list kept for `scope`, read again if the tab is on
    /// screen.
    private func adopt(_ scope: TasksScope?) {
        if list != nil, shownScope != scope {
            dropRows()
            hydrate()
            if visible { read() }
        } else if list == nil {
            hydrate()
        }
    }

    /// Orbit did not answer: before the workspace heard from it at all, the binding named last
    /// stands, so its kept list draws.
    private func restoreUnanswered() {
        guard list == nil, !binding.hasAnswered, let last = cache.last(),
              let kept = cache.read(scope: last) else { return }
        state = .loaded(kept)
        shownScope = last
    }

    /// Forgets the rows, their Done cursor and the reads asked for them.
    private func dropRows() {
        request &+= 1
        epoch &+= 1
        keepsOlderDone = false
        state = .loading
        shownScope = nil
    }

    /// Draws the list kept for the workspace's current binding, while no list is on screen.
    private func hydrate() {
        guard list == nil, let scope = binding.current, let kept = cache.read(scope: scope) else { return }
        state = .loaded(kept)
        shownScope = scope
    }

    private func fetchBinding() async -> OrbitBinding.Answer {
        do {
            let answer: FfiOrbitBinding
            if let loader = bindingLoader {
                answer = try await loader()
            } else {
                guard let orbit = orbitCore() else { throw URLError(.cannotConnectToHost) }
                answer = try await orbit.orbitBinding()
            }
            return .success(TasksScope(answer))
        } catch {
            return .failure(error)
        }
    }

    private func fetchTasks(_ through: Int64?) async -> Result<FfiPhoneTasks, Error> {
        do {
            if let loader = tasksLoader { return .success(try await loader(through)) }
            guard let orbit = orbitCore() else { throw URLError(.cannotConnectToHost) }
            if let through { return .success(try await orbit.phoneTasksThroughDone(oldestDoneId: through)) }
            return .success(try await orbit.phoneTasks())
        } catch {
            return .failure(error)
        }
    }

    private func fetchPage(_ cursor: String) async -> Result<FfiPhoneDonePage, Error> {
        do {
            if let loader = moreDoneLoader { return .success(try await loader(cursor)) }
            guard let orbit = orbitCore() else { throw URLError(.cannotConnectToHost) }
            return .success(try await orbit.phoneTasksMoreDone(cursor: cursor))
        } catch {
            return .failure(error)
        }
    }

    /// One task's record. A refusal that will not pass forgets the list like a list read would;
    /// a missing task or no answer leaves it.
    func detail(for id: Int64) async throws -> FfiTaskDetail {
        let started = epoch
        do {
            if let loader = detailLoader { return try await loader(id) }
            guard let orbit = orbitCore() else { throw URLError(.cannotConnectToHost) }
            return try await orbit.taskDetail(taskId: id)
        } catch {
            if let reason = Self.permanentReason(error), epoch == started { fail(reason) }
            throw error
        }
    }

    private func orbitCore() -> OrbitCore? {
        if let orbit { return orbit }
        do {
            let created = try OrbitCore(gatewayUrl: CoreStore.taskGateway)
            orbit = created
            return created
        } catch {
            fail(.unreachable)
            return nil
        }
    }
}

private extension Result {
    var error: Failure? {
        if case let .failure(error) = self { return error }
        return nil
    }
}

/// The Tasks lists kept on disk: a folder per Hub, a file per bound profile in it, and the binding
/// Orbit named last. Every name and the scope inside each file are hashes, so no Gateway address,
/// Hub or profile reaches the disk. The format belongs to Rust (`encode_phone_tasks_cache`); a file
/// it cannot read is deleted.
struct TasksCache {
    let directory: URL

    static var defaultDirectory: URL {
        let caches = FileManager.default.urls(for: .cachesDirectory, in: .userDomainMask).first
            ?? FileManager.default.temporaryDirectory
        return caches.appendingPathComponent("tasks", isDirectory: true)
    }

    func read(scope: TasksScope) -> FfiPhoneTasks? {
        let url = file(scope)
        guard let data = try? Data(contentsOf: url) else { return nil }
        guard let list = decodePhoneTasksCache(data: data, scope: key(scope)) else {
            try? FileManager.default.removeItem(at: url)
            return nil
        }
        return list
    }

    func write(_ list: FfiPhoneTasks, scope: TasksScope) {
        let data = encodePhoneTasksCache(list: list, scope: key(scope))
        try? FileManager.default.createDirectory(at: folder(scope), withIntermediateDirectories: true)
        try? data.write(to: file(scope), options: [.atomic, .completeFileProtectionUntilFirstUserAuthentication])
    }

    /// Forgets every kept list and the binding named last.
    func removeAll() {
        try? FileManager.default.removeItem(at: directory)
    }

    /// The binding Orbit named last, whether or not a list was kept for it.
    func last() -> TasksScope? {
        guard let data = try? Data(contentsOf: lastFile),
              let text = String(data: data, encoding: .utf8) else { return nil }
        let parts = text.split(separator: "\n", omittingEmptySubsequences: false).map(String.init)
        guard parts.count == 2, !parts[0].isEmpty, !parts[1].isEmpty else { return nil }
        return TasksScope(hubKey: parts[0], profile: parts[1])
    }

    func setLast(_ scope: TasksScope) {
        try? FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
        try? Data("\(scope.hubKey)\n\(scope.profile)".utf8).write(to: lastFile, options: .atomic)
    }

    private func key(_ scope: TasksScope) -> String { Self.hash("hub:\(scope.hubKey)|profile:\(scope.profile)") }

    private func folder(_ scope: TasksScope) -> URL {
        directory.appendingPathComponent(scope.hubKey, isDirectory: true)
    }

    private func file(_ scope: TasksScope) -> URL {
        folder(scope).appendingPathComponent("tasks-\(key(scope)).json")
    }

    private var lastFile: URL { directory.appendingPathComponent("last") }

    static func hash(_ text: String) -> String {
        SHA256.hash(data: Data(text.utf8)).map { String(format: "%02x", $0) }.joined()
    }
}

/// Orbit's realtime notices, handed to the model on the main actor.
private final class TasksListener: OrbitListener, @unchecked Sendable {
    private weak var model: TasksModel?

    @MainActor
    init(model: TasksModel) {
        self.model = model
    }

    func onTasksChanged(taskId: Int64?) {
        // Any change, to one task or to the list, reads the list again (`onInvalidate`), once per
        // burst.
        Task { @MainActor [weak model] in
            model?.invalidate()
        }
    }

    func onRealtimeStatus(status: FfiTasksLiveStatus) {}

    func onFleetChanged() {}

    func onProfileChanged() {
        Task { @MainActor [weak model] in
            model?.refreshProfile()
        }
    }

    func onPullRequestsChanged() {}
}

// MARK: - TasksTabView (1:1 port of TasksScreen.tsx)

struct TasksTabView: View {
    @Bindable var model: TasksModel
    let searchQuery: String
    @Environment(\.connTheme) private var theme

    var body: some View {
        let view = model.view(query: searchQuery)
        // The title, status line and lane filter live in the navigation bar (`WorkspaceRootView`).
        ScrollView {
            LazyVStack(spacing: 0) {
                content(view)
            }
            .padding(.top, 8)
        }
        .refreshable { await model.refresh() }
        .background(theme.background)
        .scrollEdgeEffectStyle(.soft, for: .top)
        .scrollEdgeEffectHidden(true, for: .bottom)
    }

    @ViewBuilder
    private func content(_ view: FfiPhoneTasksView) -> some View {
        switch model.state {
        case .loading:
            ProgressView()
                .padding(.top, 40)
                .accessibilityIdentifier("tasks.loading")
        case let .failed(notice):
            VStack(spacing: 4) {
                Text(notice.title)
                    .font(.system(size: 16, weight: .medium))
                    .foregroundStyle(theme.foreground)
                Text(notice.detail)
                    .font(.system(size: 15))
                    .foregroundStyle(theme.mutedForeground)
            }
            .multilineTextAlignment(.center)
            .frame(maxWidth: .infinity)
            .padding(.horizontal, 32)
            .padding(.vertical, 40)
            .accessibilityElement(children: .combine)
            .accessibilityIdentifier("tasks.error")
        case let .loaded(list):
            let projects = Dictionary(list.tasks.map { ($0.id, $0.project.name) }, uniquingKeysWith: { first, _ in first })
            if let emptyText = view.emptyText {
                Text(emptyText)
                    .font(.system(size: 16))
                    .foregroundStyle(theme.foreground)
                    .multilineTextAlignment(.center)
                    .frame(maxWidth: .infinity)
                    .padding(.horizontal, 32)
                    .padding(.vertical, 40)
                    .accessibilityIdentifier("tasks.empty")
            } else {
                ForEach(view.rows, id: \.id) { row in
                    NavigationLink(value: WorkspaceRoute.task(row.id)) {
                        TaskRowView(row: row, project: projects[row.id])
                    }
                    .buttonStyle(.plain)
                }
            }
            if model.lane == .done, model.doneNextCursor != nil {
                LoadMoreDoneRow(loading: model.isLoadingMoreDone) {
                    Task { await model.loadMoreDone() }
                }
            }
        }
    }
}

/// The last row of the Done lane while older Done tasks remain on Orbit.
struct LoadMoreDoneRow: View {
    let loading: Bool
    let action: () -> Void
    @Environment(\.connTheme) private var theme

    var body: some View {
        Button(action: action) {
            ZStack {
                Text("Load more")
                    .font(.system(size: 15, weight: .medium))
                    .foregroundStyle(theme.primary)
                    .opacity(loading ? 0 : 1)
                if loading { ProgressView() }
            }
            .frame(maxWidth: .infinity, minHeight: 44)
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .disabled(loading)
        .padding(.horizontal, 8)
        .padding(.vertical, 8)
        .accessibilityLabel(loading ? "Loading older tasks" : "Load more")
        .accessibilityIdentifier("tasks.loadMoreDone")
    }
}

/// The lanes as menu items: a check on the selected lane, each lane's task count under its name.
struct TaskLaneMenuItems: View {
    let lanes: [FfiPhoneTaskLane]
    let onSelect: (FfiTaskLane) -> Void

    var body: some View {
        ForEach(lanes, id: \.id) { lane in
            Toggle(isOn: Binding(get: { lane.selected }, set: { _ in onSelect(lane.id) })) {
                Text(lane.label)
                Text("\(lane.count)")
            }
        }
    }
}

// MARK: - TaskRowView (1:1 port of TaskCard in TasksScreen.tsx)

/// A task as a list row: project, number, subtasks, time, machine and the pull request under the title.
struct TaskRowView: View {
    let row: FfiPhoneTaskRow
    let project: String?
    @Environment(\.colorScheme) private var colorScheme

    var body: some View {
        ProjectListRow(project: project, status: .badge(RowBadge(task: row.dot)), title: row.title, titleWeight: row.recede ? .regular : .medium) {
            EmptyView()
        } meta: {
            Text(row.pullRequest == nil ? row.detail : row.detail + " · ")
                .monospacedDigit()
                .lineLimit(1)
                .layoutPriority(-1)
            if let pr = row.pullRequest {
                HStack(spacing: 3) {
                    ThreadGlyph(name: pr.state == .merged ? "merge" : "pull-request", size: 12)
                    Text("#\(pr.number)").monospacedDigit()
                }
                .foregroundStyle(pullRequestColor(pr.state))
                .fixedSize()
            }
        }
        .accessibilityElement(children: .ignore)
        .accessibilityLabel(row.accessibilityLabel)
        .accessibilityIdentifier("tasks.row.\(row.id)")
    }

    private func pullRequestColor(_ state: FfiPullRequestState?) -> Color {
        switch state {
        case .merged?: AdaptiveColor.violet600400.color(colorScheme)
        case .closed?: theme.destructive
        case .open?, nil: AdaptiveColor.emerald700300.color(colorScheme)
        }
    }

    @Environment(\.connTheme) private var theme
}

/// The lab's `ProjectListRow`, shared by Tasks and Pull requests: inset 8, padding 12/8/12/4, the
/// project favicon (status dot on its corner) and title on line 1, 13/17 details under the title.
struct ProjectListRow<Trailing: View, Meta: View>: View {
    let project: String?
    let status: ProjectListStatus
    let title: String
    var titleWeight: Font.Weight = .medium
    @ViewBuilder let trailing: Trailing
    @ViewBuilder let meta: Meta
    @Environment(\.connTheme) private var theme

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            HStack(alignment: .center, spacing: 12) {
                switch status {
                case let .dot(state):
                    ProjectFaviconView(title: project, size: 20)
                        .overlay(alignment: .topTrailing) {
                            StatusDot(state: state).offset(x: 4, y: -4)
                        }
                case let .badge(badge):
                    ProjectFaviconView(title: project, size: 20).rowStatusBadge(badge)
                }
                Text(title)
                    .font(.system(size: 16, weight: titleWeight))
                    .foregroundStyle(theme.foreground)
                    .lineLimit(1)
                    .frame(maxWidth: .infinity, minHeight: 20, alignment: .leading)
                trailing
            }
            HStack(spacing: 0) { meta }
                .font(.system(size: 13))
                .foregroundStyle(theme.mutedForeground)
                .frame(height: 17)
                .padding(.leading, 32)
        }
        .padding(EdgeInsets(top: 12, leading: 4, bottom: 12, trailing: 8))
        .contentShape(RoundedRectangle(cornerRadius: 12))
        .padding(.horizontal, 8)
        .padding(.bottom, 4)
    }
}

/// A list row's corner mark: the thread list's badge (Tasks), or the older dot (Pull requests).
enum ProjectListStatus {
    case dot(StatusDotState)
    case badge(RowBadge?)
}

extension RowBadge {
    /// A task wears the thread list's badges (lab `TasksScreen`): blue turning work, grey wait,
    /// red failure; done shows none.
    init?(task dot: FfiTaskDot) {
        switch dot {
        case .working: self = .row(.working)
        case .waiting: self = .row(.waiting)
        case .failed: self = .row(.failed)
        case .done: return nil
        }
    }
}

/// The lab's `StatusDot` states and colours.
enum StatusDotState {
    case working, waiting, done, failed, limited, merged

    init(_ dot: FfiTaskDot) {
        switch dot {
        case .working: self = .working
        case .waiting: self = .waiting
        case .done: self = .done
        case .failed: self = .failed
        }
    }

    func color(_ theme: ConnTheme, _ scheme: ColorScheme) -> Color {
        switch self {
        case .working: AdaptiveColor.sky600400.color(scheme)
        case .waiting: theme.mutedForeground
        case .done: AdaptiveColor.emerald600400.color(scheme)
        case .failed: theme.destructive
        case .limited: theme.warning
        case .merged: AdaptiveColor.violet600400.color(scheme)
        }
    }
}

/// A 6pt status dot in a 2pt ring of the screen colour (`StatusDot`).
struct StatusDot: View {
    let state: StatusDotState
    @Environment(\.connTheme) private var theme
    @Environment(\.colorScheme) private var colorScheme

    var body: some View {
        Circle()
            .fill(state.color(theme, colorScheme))
            .frame(width: 6, height: 6)
            .padding(2)
            .background(Circle().fill(theme.background))
            .allowsHitTesting(false)
    }
}

/// A task's status dot (`StatusBadgeDot`).
struct StatusBadgeDot: View {
    let dot: FfiTaskDot

    var body: some View {
        StatusDot(state: StatusDotState(dot))
    }
}

// MARK: - Adaptive colours

/// Conn mobile's `adaptive-*` colours: one Tailwind shade in light mode, a lighter one in dark
/// mode (`generated-uniwind-themes.css`). They do not change with the Conn theme.
enum AdaptiveColor {
    case sky600400
    case emerald600400
    case emerald700300
    case violet600400
    case rose600400

    func color(_ scheme: ColorScheme) -> Color {
        let (light, dark): (UInt32, UInt32) = switch self {
        case .sky600400: (0x0084D1, 0x00BCFF)
        case .emerald600400: (0x009966, 0x00D492)
        case .emerald700300: (0x007A55, 0x5EE9B5)
        case .violet600400: (0x7F22FE, 0xA684FF)
        case .rose600400: (0xEC003F, 0xFF637E)
        }
        return Color(rgbHex: scheme == .dark ? dark : light)
    }
}

extension Color {
    /// A colour from `0xRRGGBB`.
    init(rgbHex hex: UInt32) {
        self.init(
            red: Double((hex >> 16) & 0xFF) / 255.0,
            green: Double((hex >> 8) & 0xFF) / 255.0,
            blue: Double(hex & 0xFF) / 255.0
        )
    }
}

struct TaskRecordView: View {
    enum Section: String, CaseIterable {
        case overview, objectives, agents

        var label: String {
            switch self {
            case .overview: "Overview"
            case .objectives: "Objectives"
            case .agents: "Agents"
            }
        }

        var icon: String {
            switch self {
            case .overview: "file-text"
            case .objectives: "checklist"
            case .agents: "users"
            }
        }
    }

    let id: Int64
    let model: TasksModel
    let store: CoreStore
    @State private var section = Section.overview
    @State private var detail: FfiTaskDetail?
    @State private var failure: String?
    @State private var attempt = 0
    @Environment(\.connTheme) private var theme

    private var sectionTitle: String {
        section == .overview ? "Task #\(id)" : section.label
    }

    private var subtitle: String? {
        guard let detail else { return nil }
        switch section {
        case .objectives where !detail.objectives.isEmpty:
            let completed = detail.objectives.count(where: \.checked)
            return "\(completed) of \(detail.objectives.count) completed"
        case .agents where !detail.agents.isEmpty:
            return "\(detail.agents.count) \(detail.agents.count == 1 ? "agent" : "agents") assigned"
        default: return nil
        }
    }

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 0) {
                if let detail {
                    switch section {
                    case .overview:
                        RecordHeading(title: detail.summary.title) {
                            if let workspace = detail.summary.workspace {
                                RecordField(icon: "server", label: "Workspace",
                                            value: [workspace.name, workspace.nodeName].compactMap { $0 }.joined(separator: " · "))
                                if let branch = workspace.branch { RecordField(icon: "branch", label: "Branch", value: branch) }
                            }
                            if let pr = detail.summary.pullRequest, let url = URL(string: pr.url) {
                                Link(destination: url) {
                                    RecordField(icon: "pull-request", label: "Pull request",
                                                value: "#\(pr.number)" + (pr.state.map { " · " + String(describing: $0).capitalized } ?? ""),
                                                link: true)
                                }.buttonStyle(.plain)
                            }
                            if !detail.usageText.isEmpty { RecordField(icon: "clock", label: "Usage", value: detail.usageText) }
                            if detail.metrics.linesAdded != nil || detail.metrics.linesDeleted != nil {
                                RecordFieldRow(icon: "trend-up", label: "Changes") {
                                    RecordLineStats(added: detail.metrics.linesAdded, removed: detail.metrics.linesDeleted)
                                }
                            }
                        }
                        MarkdownView(source: detail.brief, recordStyle: true)
                            .padding(.top, 13)
                    case .objectives:
                        TaskObjectiveRows(objectives: detail.objectives)
                    case .agents:
                        TaskAgentRows(agents: detail.agents, error: detail.agentsError, taskId: id, store: store)
                    }
                } else if let failure {
                    Text(failure)
                    Button("Try again") { attempt += 1 }
                } else { ProgressView() }
            }
            .font(.system(size: 14))
            .foregroundStyle(theme.foreground)
            .frame(maxWidth: .infinity, alignment: .leading)
            .padding(.horizontal, 20).padding(.top, 28).padding(.bottom, 100)
        }
        .background(theme.background)
        .modifier(RecordChrome(title: sectionTitle, subtitle: subtitle,
                               tabs: Section.allCases.map { ($0.label, $0.icon) },
                               selection: section.label) { name in
            section = Section.allCases.first { $0.label == name } ?? .overview
        })
        .onChange(of: section) { _, section in
            if section != .agents { store.agentPeek.cancel() }
        }
        .task(id: attempt) {
            guard detail == nil else { return }
            failure = nil
            do { detail = try await model.detail(for: id) }
            catch { if !Task.isCancelled { failure = error.localizedDescription } }
        }
    }
}

extension FfiTaskObjective {
    var recordStatusText: String {
        [checked ? "Done" : "Pending", area, requiresHostedCi ? "Hosted CI" : nil]
            .compactMap { $0 }.filter { !$0.isEmpty }.joined(separator: " · ")
    }
}

/// The bridge supplies objectives in position order.
struct TaskObjectiveRows: View {
    let objectives: [FfiTaskObjective]
    @Environment(\.connTheme) private var theme

    var body: some View {
        if objectives.isEmpty {
            RecordMutedText("No objectives yet.")
        }
        ForEach(Array(objectives.enumerated()), id: \.element.id) { index, objective in
            HStack(alignment: .top, spacing: 8) {
                RecordStatusIndicator(status: objective.checked ? .passed : .todo, iconSize: 17)
                    .frame(width: 18, height: RecordRow.lineHeight)
                VStack(alignment: .leading, spacing: 0) {
                    Text(objective.title).fontWeight(.medium)
                        .frame(maxWidth: .infinity, minHeight: RecordRow.lineHeight, alignment: .leading)
                    Text(objective.recordStatusText)
                        .font(.system(size: 13)).foregroundStyle(theme.mutedForeground)
                        .frame(minHeight: 19.24)
                    if let note = objective.verifyNote, !note.isEmpty {
                        Text(note).lineHeight(.exact(points: RecordRow.lineHeight)).padding(.top, 3)
                    }
                }
            }
            .padding(.top, index == 0 ? 0 : 8).padding(.bottom, 8)
            .frame(minHeight: 46, alignment: .top)
            .accessibilityElement(children: .combine)
            .accessibilityIdentifier("task.objective." + objective.id)
        }
    }
}

extension FfiTaskAgent {
    var recordTitle: String {
        let roleName = switch role {
        case .implementer: "Implementer"
        case .reviewer: "Reviewer"
        case .unknown: "Agent"
        }
        let assignment: String? = switch scope {
        case "per_task_group": "Whole task"
        case "per_subtask": subtaskId.map { "Subtask #\($0)" } ?? "Per subtask"
        default: scope?.replacingOccurrences(of: "_", with: " ")
        }
        return [roleName, assignment].compactMap { $0 }.joined(separator: " · ")
    }

    var recordStatusText: String {
        [stateText, model ?? provider].compactMap { $0 }.joined(separator: " · ")
    }
}

struct TaskAgentRows: View {
    let agents: [FfiTaskAgent]
    let error: String?
    let taskId: Int64
    let store: CoreStore
    @Environment(\.connTheme) private var theme

    var body: some View {
        if let error {
            Text(error).foregroundStyle(theme.destructive)
        } else if agents.isEmpty {
            RecordMutedText("No agents assigned.")
        } else {
            ForEach(Array(agents.enumerated()), id: \.element.id) { index, agent in
                Button { select(agent) } label: {
                    agentRow(agent, first: index == 0)
                        .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
                .accessibilityIdentifier("task.agent." + String(agent.id))
                if store.agentPeek.agentId == agent.id, let notice = store.agentPeek.notice {
                    VStack(alignment: .leading, spacing: 6) {
                        Text(notice.message)
                            .foregroundStyle(theme.mutedForeground)
                            .accessibilityIdentifier("task.agent.notice")
                        if notice.canRetry {
                            Button("Try again") { select(agent) }
                                .accessibilityIdentifier("task.agent.retry")
                        }
                    }
                    .padding(.leading, 26).padding(.bottom, 8)
                }
            }
        }
    }

    @discardableResult
    func select(_ agent: FfiTaskAgent) -> Task<Void, Never>? {
        store.agentPeek.select(agent, taskId: taskId, store: store)
    }

    private func agentRow(_ agent: FfiTaskAgent, first: Bool) -> some View {
        HStack(alignment: .top, spacing: 8) {
            ProviderIcon(driver: agent.driverKind ?? agent.provider, size: 14)
                .overlay(alignment: .topTrailing) {
                    StatusDot(state: agentDot(agent)).offset(x: 4, y: -4)
                }
                .frame(width: 18, height: RecordRow.lineHeight)
            VStack(alignment: .leading, spacing: 0) {
                Text(agent.recordTitle).fontWeight(.medium).frame(minHeight: RecordRow.lineHeight)
                Text(agent.recordStatusText)
                    .font(.system(size: 13)).foregroundStyle(theme.mutedForeground).frame(minHeight: 19.24)
            }
            Spacer(minLength: 0)
            if store.agentPeek.agentId == agent.id, store.agentPeek.notice == nil {
                ProgressView().controlSize(.small)
            } else {
                ThreadGlyph(name: "chevron-right", size: 14)
                    .foregroundStyle(theme.mutedForeground)
            }
        }
        .padding(.top, first ? 0 : 8).padding(.bottom, 8)
        .frame(minHeight: 46, alignment: .top)
        .accessibilityElement(children: .combine)
    }

    private func agentDot(_ agent: FfiTaskAgent) -> StatusDotState {
        switch agent.state {
        case .working?: .working
        case .done?: .done
        case .failed?: .failed
        case .stopped?, .idle?, .askingForInput?, .awaitingApproval?, .unknown?, nil: .waiting
        }
    }
}

/// Line height of `.ios-detail-row` text: 14pt at 1.48.
enum RecordRow {
    static let lineHeight: CGFloat = 20.72
}

/// The lab's filter button: the `filter` glyph at 19pt in a 44pt glass circle.
struct WorkspaceFilterIcon: View {
    @Environment(\.connTheme) private var theme
    var body: some View {
        // Lab `FilterPopover`: a 44pt glass circle with the 19pt filter glyph.
        ThreadGlyph(name: "filter", size: 19)
            .foregroundStyle(theme.foreground).frame(width: 44, height: 44)
            .glassEffect(.regular.interactive(), in: .circle)
    }
}

private struct RecordMutedText: View {
    let text: String
    @Environment(\.connTheme) private var theme

    init(_ text: String) { self.text = text }

    var body: some View {
        Text(text).foregroundStyle(theme.mutedForeground)
    }
}

/// `RecordHeading`: the fields (14pt apart), 28pt, then the record's title at 17/23.4 medium.
struct RecordHeading<Fields: View>: View {
    let title: String
    @ViewBuilder let fields: Fields

    var body: some View {
        VStack(alignment: .leading, spacing: 14) { fields }
            .padding(.bottom, 28)
        Text(title)
            .font(.system(size: 17, weight: .medium))
            .lineHeight(.exact(points: 23.375))
    }
}

/// `DetailField`: a 15pt muted glyph (2pt down) and a 14/19 value, 10pt apart.
struct RecordFieldRow<Value: View>: View {
    let icon: String
    let label: String
    @ViewBuilder let value: Value
    @Environment(\.connTheme) private var theme

    var body: some View {
        HStack(alignment: .top, spacing: 10) {
            ThreadGlyph(name: icon, size: 15)
                .foregroundStyle(theme.mutedForeground)
                .padding(.top, 2)
            value
                .frame(maxWidth: .infinity, minHeight: 19, alignment: .topLeading)
        }
        .font(.system(size: 14))
        .foregroundStyle(theme.foreground)
        .accessibilityElement(children: .combine)
        .accessibilityLabel(label)
    }
}

struct RecordField: View {
    let icon: String
    let label: String
    let value: String
    /// A link field ends in a 13pt chevron (`ios-detail-link`).
    var link = false

    var body: some View {
        RecordFieldRow(icon: icon, label: label) {
            HStack(spacing: 0) {
                Text(value)
                if link { ThreadGlyph(name: "chevron-right", size: 13) }
            }
        }
        .accessibilityValue(value)
    }
}

/// `ios-detail-diff`: +added in emerald, −removed in the destructive colour, 5pt apart.
struct RecordLineStats: View {
    let added: Double?
    let removed: Double?
    @Environment(\.connTheme) private var theme
    @Environment(\.colorScheme) private var colorScheme

    var body: some View {
        HStack(spacing: 5) {
            if let added { Text("+\(Int(added))").foregroundStyle(AdaptiveColor.emerald700300.color(colorScheme)) }
            if let removed { Text("−\(Int(removed))").foregroundStyle(theme.destructive) }
        }.monospacedDigit()
    }
}

struct RecordChrome: ViewModifier {
    let title: String
    let subtitle: String?
    let tabs: [(String, String)]
    let selection: String
    let choose: (String) -> Void
    @Environment(\.connTheme) private var theme

    func body(content: Content) -> some View {
        content
            .navigationTitle(title).navigationBarTitleDisplayMode(.inline)
            .toolbar(.visible, for: .navigationBar)
            .toolbar(.hidden, for: .bottomBar)
            .toolbar {
                ToolbarItem(placement: .principal) {
                    VStack(spacing: 0) {
                        Text(title).font(.system(size: 17, weight: .semibold)).frame(height: 22)
                        if let subtitle {
                            Text(subtitle).font(.system(size: 12)).foregroundStyle(theme.mutedForeground).frame(height: 16)
                        }
                    }
                    .foregroundStyle(theme.foreground)
                    .lineLimit(1)
                }
            }
            .safeAreaInset(edge: .bottom, spacing: 0) {
                HStack(spacing: 0) {
                    ForEach(tabs, id: \.0) { name, icon in
                        Button { choose(name) } label: {
                            ThreadGlyph(name: icon, size: 22)
                                .foregroundStyle(name == selection ? theme.foreground : theme.mutedForeground)
                                .frame(maxWidth: .infinity).frame(height: 40)
                                .background { if name == selection { Capsule().fill(theme.foreground.opacity(0.12)) } }
                                .contentShape(Capsule())
                        }.buttonStyle(.plain).accessibilityLabel(name)
                            .accessibilityAddTraits(name == selection ? .isSelected : [])
                    }
                }.padding(4).frame(width: 256).glassEffect(.regular, in: .capsule).padding(.horizontal, 24).offset(y: 4)
            }
    }
}

/// The lab's status indicators for objectives and checks.
enum RecordStatus {
    case passed, failed, running, queued, todo
}

/// `check-circle` / `error-circle` glyphs, or the 18pt `StatusRing` (spinning while running).
struct RecordStatusIndicator: View {
    let status: RecordStatus
    var iconSize: CGFloat = 18
    /// Checks can override the failure colour.
    var failedColor: Color?
    @Environment(\.connTheme) private var theme
    @Environment(\.colorScheme) private var colorScheme

    var body: some View {
        Group {
            switch status {
            case .passed:
                ThreadGlyph(name: "check-circle", size: iconSize)
                    .foregroundStyle(AdaptiveColor.emerald600400.color(colorScheme))
            case .failed:
                ThreadGlyph(name: "error-circle", size: iconSize)
                    .foregroundStyle(failedColor ?? theme.foreground)
            case .running:
                StatusRing(spinning: true).foregroundStyle(AdaptiveColor.sky600400.color(colorScheme))
            case .queued:
                StatusRing(spinning: false).foregroundStyle(theme.mutedForeground)
            case .todo:
                StatusRing(spinning: false).foregroundStyle(theme.mutedForeground).opacity(0.6)
            }
        }
        .frame(width: 18, height: 18)
        .accessibilityLabel(String(describing: status).capitalized)
    }
}

/// The lab's `StatusRing`: an r 8.75 circle with a 2pt stroke in a 24pt box, drawn at 18pt.
struct StatusRing: View {
    let spinning: Bool
    @State private var turned = false
    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    var body: some View {
        let scale: CGFloat = 18 / 24
        let circumference = 2 * .pi * 8.75
        Circle()
            .inset(by: (12 - 8.75) * scale)
            .stroke(style: StrokeStyle(lineWidth: 2 * scale, lineCap: .round,
                                       dash: spinning ? [39 * scale, (circumference - 39) * scale] : []))
            .frame(width: 18, height: 18)
            .rotationEffect(.degrees(turned ? 360 : 0))
            .onAppear {
                guard spinning, !reduceMotion else { return }
                withAnimation(.linear(duration: 1).repeatForever(autoreverses: false)) { turned = true }
            }
    }
}
