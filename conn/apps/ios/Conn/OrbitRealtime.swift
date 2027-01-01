import Foundation

/// The app's one follower of Orbit Hub's change notices, owned by the root `CoreStore`.
///
/// Rust decides how the Hub is heard, asks for a full read on each new connection and polls only
/// without one (`conn-orbit` `realtime`). This says when to follow: from the first start until the
/// background, and anew after it or on another network. Screens subscribe while they are visible and
/// read over HTTP when told; they neither start nor stop the follower.
@MainActor
final class OrbitRealtime {
    enum Topic { case tasks, pullRequests }

    /// A visible screen. What it shows may be old when `changed` is called.
    struct Screen {
        let topic: Topic
        let changed: @MainActor () -> Void
        var profileChanged: @MainActor () -> Void = {}
        /// The Hub refuses this device. The screen shows it and drops each read that still waits: nothing
        /// asks again by itself.
        let refused: @MainActor (FfiOrbitErrorReason) -> Void
    }

    /// The `OrbitCore` calls the follower needs. Tests replace them.
    struct Hub {
        let start: @MainActor (any OrbitListener) throws -> Void
        let stop: @MainActor () -> Void
        let retry: @MainActor () -> Void
    }

    fileprivate enum Notice: Sendable {
        case changed(Topic)
        case profile
        case status(FfiTasksLiveStatus)
        case refused(FfiOrbitErrorReason)
    }

    private let hub: Hub
    private let coalescing: Duration
    private var screens: [UUID: Screen] = [:]
    /// Which follower counts: what an older one still says is dropped.
    private var generation: UInt64 = 0
    /// The app asked to follow, also while it is in the background.
    private var wanted = false
    private var running = false
    private var restarting: Task<Void, Never>?
    /// A restarted follower has not connected yet, so the visible screen may have missed changes.
    private var readsWithoutConnection = false
    /// The Hub refused this device, and nobody asked again since. No notice or status leads to a read.
    private var refused = false

    /// - Parameter coalescing: how long a restart waits for further reasons to restart.
    init(hub: Hub, coalescing: Duration = .milliseconds(250)) {
        self.hub = hub
        self.coalescing = coalescing
    }

    /// Follows from now on. Does nothing while a follower runs or is about to.
    func start() {
        wanted = true
        guard !running, restarting == nil else { return }
        follow(afterPause: false)
    }

    /// Follows anew after the background or on another network. Reasons that come together lead to one
    /// restart, which comes after the last of them.
    func restart() {
        guard wanted, restarting == nil else { return }
        end()
        restarting = Task { [weak self, coalescing] in
            try? await Task.sleep(for: coalescing)
            guard !Task.isCancelled, let self else { return }
            self.restarting = nil
            self.follow(afterPause: true)
        }
    }

    /// Stops following until `restart`.
    func stop() {
        restarting?.cancel()
        restarting = nil
        end()
    }

    /// The user asks again: one new attempt if the Hub refused this device.
    func retryAfterAccessRefresh() {
        refused = false
        if running { hub.retry() }
    }

    /// The screen came into view under `id`.
    func subscribe(_ id: UUID, _ screen: Screen) { screens[id] = screen }

    func unsubscribe(_ id: UUID) { screens[id] = nil }

    private func follow(afterPause: Bool) {
        generation &+= 1
        readsWithoutConnection = afterPause
        refused = false
        do {
            try hub.start(Listener(realtime: self, generation: generation))
            running = true
        } catch {
            // Without a Hub client the screens show their own failed read.
        }
    }

    private func end() {
        generation &+= 1
        guard running else { return }
        running = false
        hub.stop()
    }

    fileprivate func receive(_ notice: Notice, generation: UInt64) {
        guard generation == self.generation else { return }
        switch notice {
        case let .changed(topic):
            guard !refused else { return }
            for screen in screens.values where screen.topic == topic { screen.changed() }
        case .profile:
            guard !refused else { return }
            for screen in screens.values { screen.profileChanged() }
        case .status(.live):
            // The full read comes as notices of its own.
            readsWithoutConnection = false
            refused = false
        case .status(.polling):
            guard readsWithoutConnection else { return }
            readsWithoutConnection = false
            for screen in screens.values { screen.changed() }
        case .status(.connecting):
            break
        case let .refused(reason):
            // The follower polls no more, though it says `polling` with the refusal, before or after it.
            refused = true
            readsWithoutConnection = false
            for screen in screens.values { screen.refused(reason) }
        }
    }
}

/// What one follower says, handed over on the main actor.
private final class Listener: OrbitListener {
    private weak let realtime: OrbitRealtime?
    private let generation: UInt64

    @MainActor
    init(realtime: OrbitRealtime, generation: UInt64) {
        self.realtime = realtime
        self.generation = generation
    }

    private func send(_ notice: OrbitRealtime.Notice) {
        Task { @MainActor [weak realtime, generation] in realtime?.receive(notice, generation: generation) }
    }

    func onTasksChanged(taskId: Int64?) { send(.changed(.tasks)) }
    func onPullRequestsChanged() { send(.changed(.pullRequests)) }
    func onProfileChanged() { send(.profile) }
    func onRealtimeStatus(status: FfiTasksLiveStatus) { send(.status(status)) }
    func onRefused(reason: FfiOrbitErrorReason) { send(.refused(reason)) }
    func onFleetChanged() {}
}
