import XCTest
@testable import Conn

@MainActor
final class PanelsTabTests: XCTestCase {
    override func setUp() {
        UserDefaults.standard.removeObject(forKey: "panels.projectContext")
    }

    nonisolated private static func panel(_ id: String, url: String? = nil, project: Int64 = 3, needsProject: Bool = false) -> FfiOrbitPanel {
        FfiOrbitPanel(
            id: id, name: id.capitalized, icon: nil, url: url ?? "https://\(id).orbit/app",
            previewActive: false, orbitProject: "project-\(project)", orbitProjectId: project, needsProject: needsProject
        )
    }

    nonisolated private static func bound(_ panels: [FfiOrbitPanel], profile: Int64 = 42) -> FfiOrbitBoundProfile {
        FfiOrbitBoundProfile(
            profile: FfiOrbitProfile(id: profile, name: "Nick", settingsVersion: 1, updatedAt: "2026-12-18T00:00:00Z"),
            settings: FfiOrbitProfileSettings(
                profileId: profile, version: 1, updatedAt: "2026-12-18T00:00:00Z",
                workspaces: [], appearance: nil, mobilePanels: panels
            )
        )
    }

    func testOnlyHTTPSRegistrationsWhoseProjectNeedIsMetAreListed() {
        let panels = [
            Self.panel("tasks"),
            Self.panel("board", project: 3, needsProject: true),
            Self.panel("phone", project: 9, needsProject: true),
            Self.panel("dev", url: "http://localhost:5173/"),
            Self.panel("custom", url: "conn://panel"),
            Self.panel("nosource", project: 0),
        ]
        XCTAssertEqual(PanelsModel.eligible(panels, projectContext: nil).map(\.id), ["tasks"])
        XCTAssertEqual(PanelsModel.eligible(panels, projectContext: 3).map(\.id), ["tasks", "board"])
        XCTAssertEqual(PanelsModel.eligible(panels, projectContext: 9).map(\.id), ["tasks", "phone"])
    }

    func testRefreshListsMobilePanelsKeepsThemOnErrorAndClearsOnUnbind() async {
        enum Transient: Error { case down }
        let answers = Queue<Result<FfiOrbitBoundProfile?, Error>>([
            .success(Self.bound([Self.panel("tasks"), Self.panel("board", needsProject: true)])),
            .failure(Transient.down),
            .success(nil),
        ])
        let model = PanelsModel(loader: { try answers.next().get() })
        XCTAssertEqual(model.state, .loading)

        await model.refresh()
        XCTAssertEqual(model.state, .loaded)
        XCTAssertEqual(model.profileId, 42)
        XCTAssertEqual(model.visible().map(\.id), ["tasks"])
        XCTAssertEqual(model.projects.map(\.id), [3])
        model.projectContext = 3
        XCTAssertEqual(model.visible().map(\.id), ["tasks", "board"])
        XCTAssertEqual(model.visible(query: "BOA").map(\.id), ["board"])
        XCTAssertNotNil(model.panel(id: "board"))

        await model.refresh()
        XCTAssertEqual(model.state, .loaded, "a transient failure keeps the list")
        XCTAssertEqual(model.visible().count, 2)

        await model.refresh()
        XCTAssertEqual(model.state, .unbound)
        XCTAssertNil(model.profileId)
        XCTAssertTrue(model.visible().isEmpty)
        XCTAssertNil(model.panel(id: "tasks"), "an unbound profile's panel must close")
    }

    func testFailureBeforeAnyListShowsAnError() async {
        enum Transient: Error { case down }
        let model = PanelsModel(loader: { throw Transient.down })
        await model.refresh()
        guard case .failed = model.state else { return XCTFail("\(model.state)") }
    }

    func testSupersededAndCancelledReadsChangeNothing() async throws {
        let gate = Gate()
        let calls = Counter()
        let model = PanelsModel(loader: {
            if calls.next() == 0 {
                await gate.wait()
                return Self.bound([Self.panel("stale")], profile: 1)
            }
            return Self.bound([Self.panel("fresh")], profile: 2)
        })
        let slow = Task { await model.refresh() }
        try await waitUntil("the first read to start") { calls.value == 1 }
        await model.refresh()
        XCTAssertEqual(model.visible().map(\.id), ["fresh"])
        gate.open()
        await slow.value
        XCTAssertEqual(model.visible().map(\.id), ["fresh"], "an older read overwrote a newer one")
        XCTAssertEqual(model.profileId, 2)

        // Leaving the tab cancels its read.
        let held = Gate()
        let cancelled = PanelsModel(loader: { await held.wait(); return Self.bound([Self.panel("late")]) })
        cancelled.appear()
        cancelled.disappear()
        held.open()
        try await Task.sleep(for: .milliseconds(100))
        XCTAssertEqual(cancelled.state, .loading)
        XCTAssertTrue(cancelled.registrations.isEmpty)
    }

    func testPanelRouteRoundTrips() throws {
        let route = WorkspaceRoute.panel("tasks")
        let decoded = try JSONDecoder().decode(WorkspaceRoute.self, from: JSONEncoder().encode(route))
        XCTAssertEqual(decoded, route)
        XCTAssertEqual(WorkspaceTab(rawValue: "panels"), .panels)
        XCTAssertEqual(WorkspaceTab.panels.searchPlaceholder, "Search panels")
    }

    func testTaskAgentOpensItsThreadAboveThePanelSoBackReturnsToIt() throws {
        let panelPath: [WorkspaceRoute] = [.panel("tasks-addon")]
        let thread = WorkspaceRoute.thread("thread_9f2c-1", scope: "env-task")
        let pushed = WorkspaceRootView.pushing(thread, onto: panelPath)
        XCTAssertEqual(pushed, [.panel("tasks-addon"), thread])
        XCTAssertEqual(Array(pushed.dropLast()), panelPath, "Back pops to the same panel")
        XCTAssertEqual(WorkspaceRootView.pushing(thread, onto: pushed), pushed, "a repeated tap pushes nothing more")
        let decoded = try JSONDecoder().decode([WorkspaceRoute].self, from: JSONEncoder().encode(pushed))
        XCTAssertEqual(decoded, pushed, "the restored stack keeps the panel beneath the thread")
    }

    /// The native chat a live task agent opens: `awaiting_approval` responds, `asking` answers
    /// from the composer, `errored` takes an editable follow-up; an older window is read-only.
    func testLiveTaskAgentStatesOfferTheirInteraction() {
        struct Card { let id: String; let stale: Bool }
        func mode(approvals: [Card] = [], question: Card? = nil, interactive: Bool = true,
                  readingHistory: Bool = false) -> TaskAgentChat.Mode {
            let offer = TaskAgentChat.offer(interactive: interactive && !readingHistory, shownApprovals: approvals,
                                            isStaleApproval: { $0.stale }, openQuestion: question,
                                            isStaleQuestion: { $0.stale })
            return TaskAgentChat.mode(readingHistory: readingHistory, approvalIds: offer.approvals.map(\.id),
                                      questionId: offer.question?.id)
        }
        XCTAssertEqual(mode(approvals: [Card(id: "a1", stale: false)]), .approve(requestId: "a1"), "awaiting_approval")
        XCTAssertEqual(mode(question: Card(id: "q1", stale: false)), .answer(requestId: "q1"), "asking")
        XCTAssertEqual(mode(), .followUp, "errored")
        XCTAssertTrue(mode().editable, "an errored agent's follow-up is editable")
        XCTAssertEqual(mode(approvals: [Card(id: "a1", stale: true)], question: Card(id: "q1", stale: false)),
                       .answer(requestId: "q1"), "a stale approval yields to the question")
        XCTAssertEqual(mode(approvals: [Card(id: "a1", stale: false)], interactive: false), .followUp,
                       "nothing is answered while disconnected")
        XCTAssertEqual(mode(question: Card(id: "q1", stale: false), readingHistory: true), .readOnly)
        XCTAssertFalse(TaskAgentChat.Mode.readOnly.editable)
    }

    /// Back from a live task agent returns to the Tasks tab or the pushed Tasks panel, with the
    /// tab bar's root beneath.
    func testBackFromALiveTaskAgentReturnsToTasks() {
        let thread = WorkspaceRoute.thread("thread-hub", scope: "env-hub")
        XCTAssertEqual(WorkspaceRootView.pushing(thread, onto: []), [thread], "from the embedded Tasks tab")
        XCTAssertEqual(Array(WorkspaceRootView.pushing(thread, onto: []).dropLast()), [], "Back shows the Tasks tab")
        let panel = WorkspaceRoute.panel(PanelsModel.tasksPanelId)
        XCTAssertEqual(Array(WorkspaceRootView.pushing(thread, onto: [panel]).dropLast()), [panel], "Back shows the panel")
    }

    func testTaskAgentOpensOnlyOnTheStoreThatHoldsItsEnvironment() {
        let primary: (environmentId: String?, fleetID: String?) = ("env-primary", "fleet-primary")
        let linked: [String: (environmentId: String?, fleetID: String?)] = [
            "env-task": ("env-task", "fleet-task"),
            "scope-b": ("env-b", "fleet-b"),
            "scope-pending": (nil, "fleet-pending"),
        ]
        func scope(_ id: String) -> String? { WorkspaceRootView.linkScope(for: id, primary: primary, linked: linked) }
        XCTAssertEqual(scope("env-primary"), "")
        XCTAssertEqual(scope("fleet-primary"), "")
        XCTAssertEqual(scope("env-task"), "env-task")
        XCTAssertEqual(scope("fleet-task"), "env-task")
        XCTAssertEqual(scope("env-b"), "scope-b")
        XCTAssertEqual(scope("fleet-pending"), "scope-pending")
        XCTAssertNil(scope("env-asleep"), "an environment no store holds is never guessed")
        XCTAssertNil(WorkspaceRootView.linkScope(for: "env-1", primary: (nil, nil), linked: [:]))
    }

    func testPanelsModelAuthorizesHostActionsThroughItsAuthorizer() async throws {
        let actions = PanelHostActionRecorder()
        let model = PanelsModel(loader: { nil }, send: { _ in throw FfiPanelBridgeError.Closed }, authorizeHostAction: actions.authorize)
        let request = FfiPanelHostActionRequest(
            registrationId: "tasks", profileId: 42, route: "https://tasks.orbit/app", committedOrigin: "https://tasks.orbit",
            action: .openTaskAgent(environmentId: "env-1", threadId: "t-1", taskId: 7, agentLabel: nil)
        )
        try await model.authorizeHostAction(request)
        XCTAssertEqual(actions.requests, [request])
        actions.fail(with: .NotRegistered)
        do {
            try await model.authorizeHostAction(request)
            XCTFail("a refused action was authorized")
        } catch FfiPanelBridgeError.NotRegistered {
            // Refused as Rust refused it.
        }
    }

    func testRegistrationChangeProfileChangeAndTeardownRevokeTheBridge() {
        let host = PanelWebHost(send: { _ in throw FfiPanelBridgeError.Closed })
        let tasks = Self.panel("tasks", url: "https://localhost:1/app")
        host.load(panel: tasks, profileId: 42)
        host.bridge.documentCommitted(url: URL(string: tasks.url))
        XCTAssertEqual(host.bridge.committedOrigin, "https://localhost:1")
        let generation = host.bridge.generation

        host.load(panel: tasks, profileId: 42)
        XCTAssertEqual(host.bridge.generation, generation, "the same registration keeps its document")

        var moved = tasks
        moved.url = "https://localhost:1/v2"
        host.load(panel: moved, profileId: 42)
        XCTAssertNil(host.bridge.committedOrigin)
        XCTAssertGreaterThan(host.bridge.generation, generation)
        XCTAssertEqual(host.bridge.registration?.panel, moved)

        host.bridge.documentCommitted(url: URL(string: moved.url))
        host.load(panel: moved, profileId: 43)
        XCTAssertNil(host.bridge.committedOrigin, "another profile revokes the grant")
        XCTAssertEqual(host.bridge.registration?.profileId, 43)

        host.teardown()
        XCTAssertNil(host.bridge.registration)
        XCTAssertNil(host.webView.navigationDelegate)
    }

    // MARK: Hosted Tasks tab

    /// The Tasks tab hosts the registered `tasks-addon`; the Panels tab lists every other panel,
    /// and the Tasks panel closes once the profile is unbound.
    func testTasksTabHostsTasksAddonAndThePanelsTabListsTheRest() async {
        let answers = Queue<Result<FfiOrbitBoundProfile?, Error>>([
            .success(Self.bound([Self.panel(PanelsModel.tasksPanelId), Self.panel("board")])),
            .success(nil),
        ])
        let model = PanelsModel(loader: { try answers.next().get() })
        XCTAssertNil(model.panel(id: PanelsModel.tasksPanelId), "nothing opens before the profile is read")

        await model.refresh()
        XCTAssertEqual(model.panel(id: PanelsModel.tasksPanelId)?.url, "https://tasks-addon.orbit/app")
        XCTAssertEqual(model.listed().map(\.id), ["board"])
        XCTAssertEqual(model.visible().map(\.id), [PanelsModel.tasksPanelId, "board"])

        await model.refresh()
        XCTAssertNil(model.panel(id: PanelsModel.tasksPanelId), "an unbound profile's Tasks panel must close")
    }

    /// A missing, disabled (absent from the mobile list), non-HTTPS, out-of-context or unbound
    /// Tasks registration shows why the Tasks tab cannot open it, never a blank page.
    func testTasksTabExplainsEveryUnavailableRegistration() {
        func reason(_ state: PanelsModel.State, _ panel: FfiOrbitPanel?) -> String? {
            PanelHostView.unavailableReason(state: state, registration: panel).map { $0.title + ": " + $0.detail }
        }
        XCTAssertNil(reason(.loading, nil), "the first read shows progress")
        XCTAssertEqual(reason(.unbound, nil), "No profile: Bind this iPhone to an Orbit profile to see its tasks.")
        XCTAssertEqual(reason(.failed("Orbit is unavailable. Pull to try again."), nil),
                       "Tasks unavailable: Orbit is unavailable. Pull to try again.")
        XCTAssertEqual(reason(.loaded, nil), "Tasks unavailable: This profile has no Tasks panel enabled for iPhone.")
        let devRoute = Self.panel(PanelsModel.tasksPanelId, url: "http://localhost:5173/")
        XCTAssertEqual(reason(.loaded, devRoute),
                       "Tasks unavailable: This profile’s Tasks panel has no private HTTPS route for iPhone.")
        let needsProject = Self.panel(PanelsModel.tasksPanelId, project: 9, needsProject: true)
        XCTAssertTrue(PanelsModel.eligible([needsProject], projectContext: 3).isEmpty)
        XCTAssertEqual(reason(.loaded, needsProject),
                       "Tasks unavailable: Choose the Tasks panel’s Project in the Panels tab to see its tasks.")
    }

    /// The Tasks tab keeps its identity, and a saved native task route from an older build no
    /// longer restores (the workspace ignores a route it cannot decode).
    func testTasksTabKeepsItsIdentityAndDropsNativeTaskRoutes() {
        XCTAssertEqual(WorkspaceTab(rawValue: "tasks"), .tasks)
        XCTAssertEqual(WorkspaceTab.tasks.searchPlaceholder, "Search tasks")
        let saved = Data(#"{"task":{"_0":5}}"#.utf8)
        XCTAssertNil(try? JSONDecoder().decode(WorkspaceRoute.self, from: saved))
    }

    /// A task agent opened from the Tasks tab (no screen pushed yet) is pushed above the tab, so
    /// Back returns to the hosted board.
    func testTaskAgentFromTheTasksTabPushesAboveIt() {
        let thread = WorkspaceRoute.thread("thread_9f2c-1", scope: "")
        XCTAssertEqual(WorkspaceRootView.pushing(thread, onto: []), [thread])
    }

    func testOriginsMatchConnOrbitSerialization() {
        XCTAssertEqual(PanelOrigin.of(URL(string: "https://Tasks.Orbit:443/app")), "https://tasks.orbit")
        XCTAssertEqual(PanelOrigin.of(URL(string: "https://tasks.orbit:8443")), "https://tasks.orbit:8443")
        XCTAssertNil(PanelOrigin.of(URL(string: "http://tasks.orbit/")))
        XCTAssertTrue(PanelRoute.matches(URL(string: "https://tasks.orbit/"), route: "https://tasks.orbit"))
        XCTAssertTrue(PanelRoute.matches(URL(string: "https://tasks.orbit/app?a=1#x"), route: "https://tasks.orbit/app?a=1"))
        XCTAssertFalse(PanelRoute.matches(URL(string: "https://tasks.orbit/app?a=2"), route: "https://tasks.orbit/app?a=1"))
        XCTAssertFalse(PanelRoute.matches(URL(string: "https://tasks.orbit:444/app"), route: "https://tasks.orbit/app"))
    }
}

private final class Queue<T>: @unchecked Sendable {
    private let lock = NSLock()
    private var items: [T]
    init(_ items: [T]) { self.items = items }
    func next() -> T { lock.withLock { items.removeFirst() } }
}

private final class Counter: @unchecked Sendable {
    private let lock = NSLock()
    private var count = 0
    var value: Int { lock.withLock { count } }
    func next() -> Int { lock.withLock { defer { count += 1 }; return count } }
}

private final class Gate: @unchecked Sendable {
    private let lock = NSLock()
    private var isOpen = false
    private var waiting: [CheckedContinuation<Void, Never>] = []

    func wait() async {
        await withCheckedContinuation { continuation in
            let resume = lock.withLock { () -> Bool in
                if isOpen { return true }
                waiting.append(continuation)
                return false
            }
            if resume { continuation.resume() }
        }
    }

    func open() {
        let continuations = lock.withLock { () -> [CheckedContinuation<Void, Never>] in
            isOpen = true
            defer { waiting = [] }
            return waiting
        }
        continuations.forEach { $0.resume() }
    }
}
