import XCTest
@testable import Conn

/// Hub's task state on the iPhone Tasks tab: lifecycle, attention, Instance power, setup, Station,
/// review approval and the actions Hub allows, shown exactly as `conn-ffi` hands them over.
/// The fixtures repeat the Hub tasks recorded in `conn-ffi`'s
/// `exposes_authoritative_hub_2e_facts_across_phone_list_rows_and_detail`.
final class TaskAuthorityDisplayTests: XCTestCase {
    // MARK: Recorded Hub tasks

    private static let stamp = "2026-12-07T10:00:00Z"

    /// #101: reviewing, awake, ready, Station unknown; Hub sent `start, future_action, cancel`
    /// and `conn-ffi` already dropped `future_action`.
    private static let reviewing = hub(.awake, .ready, .unknown, [.start, .cancel])
    /// #102: waiting for review on an asleep Instance with a failed turn.
    private static let waitingAsleep = hub(.asleep, .ready, .unavailable, [.complete, .cancel])
    private static let turnFailed = FfiTaskAttention(kind: .failure, question: nil, reason: "turn_failed",
                                                     message: "The turn failed.", since: stamp)
    /// #103 / #104: no Instance yet, every fact unknown.
    private static let unknownState = hub(.unknown, .unknown, .unknown, [.moveToTodo, .cancel])
    /// An Instance that is awake but still setting up, its Station not usable yet.
    private static let waking = hub(.awake, .notReady, .unavailable, [.cancel])
    /// A reviewed task: Hub offers `Request changes` against its current approval.
    private static let approved = FfiHubTaskState(power: .asleep, setup: .ready, station: .unavailable,
                                                  availableActions: [.requestChanges, .complete, .cancel],
                                                  reviewApprovalId: "apr_01JF8Z")

    private static func hub(_ power: FfiTaskPower, _ setup: FfiTaskSetup, _ station: FfiTaskStation,
                            _ actions: [FfiTaskAction]) -> FfiHubTaskState {
        FfiHubTaskState(power: power, setup: setup, station: station, availableActions: actions, reviewApprovalId: nil)
    }

    private static func row(id: Int64, status: FfiTaskStatus, statusText: String, needsAttention: Bool = false,
                            attention: FfiTaskAttention? = nil, hub: FfiHubTaskState?) -> FfiPhoneTaskRow {
        FfiPhoneTaskRow(id: id, title: "Task \(id)", status: status, statusText: statusText, dot: .waiting,
                        recede: false, tileLetter: "S", tileColorIndex: 0, detail: "shop · #\(id)",
                        pullRequest: nil, accessibilityLabel: "Task \(id), \(statusText)", instanceId: id,
                        needsAttention: needsAttention, attention: attention, todoReadiness: nil,
                        startWaiting: nil, hub: hub, environment: .stopped)
    }

    private static func summary(id: Int64, status: FfiTaskStatus, statusText: String, needsAttention: Bool = false,
                                attention: FfiTaskAttention? = nil, hub: FfiHubTaskState?) -> FfiTaskSummary {
        FfiTaskSummary(id: id, title: "Task \(id)", status: status, statusText: statusText, lane: .inProgress,
                       label: nil, labelTone: nil, cardDetail: "", instanceId: id, needsAttention: needsAttention,
                       attention: attention, todoReadiness: nil, startWaiting: nil, hub: hub,
                       project: FfiTaskProject(id: 7, slug: "shop", name: "shop", code: "SHO"), workspace: nil,
                       environment: .stopped, pullRequest: nil,
                       subtaskCounts: FfiSubtaskCounts(total: 0, todo: 0, running: 0, completed: 0, failed: 0, cancelled: 0),
                       createdAt: stamp, updatedAt: stamp, lastActivityAt: nil)
    }

    private static func detail(_ summary: FfiTaskSummary) -> FfiTaskDetail {
        FfiTaskDetail(summary: summary, brief: "", implementerMode: .task,
                      metrics: FfiTaskMetrics(durationMs: nil, tokens: nil, linesAdded: nil, linesDeleted: nil),
                      usageText: "", usageDescription: "", subtasks: [], agents: [])
    }

    private static func values(_ facts: TaskAuthorityFacts) -> [String: String] {
        Dictionary(uniqueKeysWithValues: TaskAuthorityText.fields(facts).map { ($0.id, $0.value) })
    }

    // MARK: Lifecycle

    func testWaitingForReviewStaysDistinctFromReviewing() {
        let reviewing = TaskAuthorityFacts(row: Self.row(id: 101, status: .reviewing, statusText: "In review", hub: Self.reviewing))
        let waiting = TaskAuthorityFacts(row: Self.row(id: 102, status: .waitingForReview, statusText: "Waiting for review",
                                                       hub: Self.waitingAsleep))
        XCTAssertEqual(TaskAuthorityText.lifecycle(reviewing), "In review")
        XCTAssertEqual(TaskAuthorityText.lifecycle(waiting), "Waiting for review")
        XCTAssertNotEqual(Self.values(reviewing)["status"], Self.values(waiting)["status"])
        XCTAssertTrue(TaskAuthorityText.rowNote(reviewing).hasPrefix("In review · "))
        XCTAssertTrue(TaskAuthorityText.rowNote(waiting).hasPrefix("Waiting for review · "))
    }

    // MARK: Attention

    func testAttentionShowsKindReasonAndMessageVerbatim() {
        let facts = TaskAuthorityFacts(row: Self.row(id: 102, status: .waitingForReview, statusText: "Waiting for review",
                                                     needsAttention: true, attention: Self.turnFailed, hub: Self.waitingAsleep))
        XCTAssertEqual(TaskAuthorityText.attention(facts), "Failure · reason turn_failed · The turn failed.")
        XCTAssertTrue(TaskAuthorityText.rowNote(facts).contains("Attention: turn_failed"))
    }

    func testFlagOnlyAttentionSaysTheReasonIsMissing() {
        // #105: Hub flags the task but sends no attention record.
        let facts = TaskAuthorityFacts(row: Self.row(id: 105, status: .running, statusText: "Running", needsAttention: true,
                                                     hub: Self.hub(.awake, .ready, .usable, [.start, .cancel])))
        XCTAssertEqual(TaskAuthorityText.attention(facts), "Needs attention · reason not reported by Hub")
        XCTAssertTrue(TaskAuthorityText.rowNote(facts).contains("Attention: not reported by Hub"))
    }

    func testNoAttentionAddsNoField() {
        let facts = TaskAuthorityFacts(row: Self.row(id: 101, status: .reviewing, statusText: "In review", hub: Self.reviewing))
        XCTAssertNil(TaskAuthorityText.attention(facts))
        XCTAssertNil(Self.values(facts)["attention"])
        XCTAssertFalse(TaskAuthorityText.rowNote(facts).contains("Attention"))
    }

    // MARK: Instance, setup and Station

    func testSleepingInstanceShowsAsleepAndUnavailableStation() {
        let facts = TaskAuthorityFacts(summary: Self.summary(id: 102, status: .waitingForReview, statusText: "Waiting for review",
                                                             hub: Self.waitingAsleep))
        let values = Self.values(facts)
        XCTAssertEqual(values["power"], "Asleep")
        XCTAssertEqual(values["setup"], "Ready")
        XCTAssertEqual(values["station"], "Unavailable")
    }

    func testWakingInstanceWithUnreadyStation() {
        let facts = TaskAuthorityFacts(row: Self.row(id: 106, status: .running, statusText: "Running", hub: Self.waking))
        let values = Self.values(facts)
        XCTAssertEqual(values["power"], "Awake")
        XCTAssertEqual(values["setup"], "Not ready")
        XCTAssertEqual(values["station"], "Unavailable")
        XCTAssertEqual(TaskAuthorityText.rowNote(facts),
                       "Running · Awake · Setup not ready · Station unavailable · Allows Cancel")
    }

    func testUnknownHubStatesStayUnknown() {
        let facts = TaskAuthorityFacts(row: Self.row(id: 104, status: .backlog, statusText: "Backlog", hub: Self.unknownState))
        let values = Self.values(facts)
        XCTAssertEqual(values["power"], "Unknown")
        XCTAssertEqual(values["setup"], "Unknown")
        XCTAssertEqual(values["station"], "Unknown")
        XCTAssertEqual(values["actions"], "Move to To do, Cancel")
    }

    func testMissingHubStateIsShownAsNotReported() {
        let facts = TaskAuthorityFacts(row: Self.row(id: 107, status: .todo, statusText: "To do", hub: nil))
        let values = Self.values(facts)
        XCTAssertEqual(values["power"], "Not reported by Hub")
        XCTAssertEqual(values["setup"], "Not reported by Hub")
        XCTAssertEqual(values["station"], "Not reported by Hub")
        XCTAssertEqual(values["actions"], "Not reported by Hub")
        XCTAssertNil(values["approval"])
        XCTAssertEqual(TaskAuthorityText.rowNote(facts), "To do · Hub state not reported")
    }

    // MARK: Actions and review approval

    func testActionsAreHubsListInHubOrder() {
        XCTAssertEqual(TaskAuthorityText.actions(Self.reviewing), "Start, Cancel")
        XCTAssertEqual(TaskAuthorityText.actions(Self.waitingAsleep), "Complete, Cancel")
        XCTAssertEqual(TaskAuthorityText.actions(Self.hub(.awake, .ready, .usable, [.cancel, .start])), "Cancel, Start")
        XCTAssertEqual(TaskAuthorityText.actions(Self.hub(.awake, .ready, .usable, [])), "None")
        XCTAssertEqual(TaskAuthorityText.rowNote(TaskAuthorityFacts(row: Self.row(
            id: 108, status: .completed, statusText: "Done", hub: Self.hub(.asleep, .ready, .unavailable, [])))),
                       "Done · Asleep · Setup ready · Station unavailable · No actions")
    }

    func testEveryActionHasItsOwnLabel() {
        let all: [FfiTaskAction] = [.moveToTodo, .start, .complete, .cancel, .requestChanges]
        XCTAssertEqual(all.map(TaskAuthorityText.action),
                       ["Move to To do", "Start", "Complete", "Cancel", "Request changes"])
    }

    func testReviewApprovalIdentityIsShownVerbatim() {
        let facts = TaskAuthorityFacts(summary: Self.summary(id: 109, status: .waitingForReview,
                                                             statusText: "Waiting for review", hub: Self.approved))
        let values = Self.values(facts)
        XCTAssertEqual(values["approval"], "apr_01JF8Z")
        XCTAssertEqual(values["actions"], "Request changes, Complete, Cancel")
        XCTAssertEqual(TaskAuthorityText.fields(facts).map(\.id),
                       ["status", "power", "setup", "station", "actions", "approval"])

        var missing = Self.approved
        missing.reviewApprovalId = nil
        XCTAssertEqual(TaskAuthorityText.reviewApproval(missing), "Not reported by Hub")
        XCTAssertNil(TaskAuthorityText.reviewApproval(Self.waitingAsleep))
    }

    func testRowAccessibilityKeepsRustLabelAndNamesEveryFact() {
        let row = Self.row(id: 102, status: .waitingForReview, statusText: "Waiting for review", needsAttention: true,
                           attention: Self.turnFailed, hub: Self.waitingAsleep)
        XCTAssertEqual(TaskAuthorityText.rowAccessibilityLabel(row),
                       "Task 102, Waiting for review; Status: Waiting for review; "
                       + "Attention: Failure · reason turn_failed · The turn failed.; Instance power: Asleep; "
                       + "Setup: Ready; Station: Unavailable; Actions Hub allows: Complete, Cancel")
    }

    func testListRowAndDetailShowTheSameFacts() {
        let row = Self.row(id: 102, status: .waitingForReview, statusText: "Waiting for review", needsAttention: true,
                           attention: Self.turnFailed, hub: Self.waitingAsleep)
        let summary = Self.summary(id: 102, status: .waitingForReview, statusText: "Waiting for review",
                                   needsAttention: true, attention: Self.turnFailed, hub: Self.waitingAsleep)
        XCTAssertEqual(TaskAuthorityFacts(row: row), TaskAuthorityFacts(summary: summary))
    }

    // MARK: Reading never wakes

    /// Opening and refreshing an asleep task only reads it: one read per open or refresh, no list
    /// read or realtime follow, and Hub's asleep state comes back untouched.
    @MainActor
    func testOpeningAndRefreshingSleepingTaskOnlyReadsIt() async throws {
        let sleeping = Self.detail(Self.summary(id: 102, status: .waitingForReview, statusText: "Waiting for review",
                                                needsAttention: true, attention: Self.turnFailed, hub: Self.waitingAsleep))
        let reads = ReadLog()
        let model = TasksModel(detailLoader: { id in
            reads.record(id)
            return sleeping
        })

        let opened = try await model.detail(for: 102)
        let refreshed = try await model.detail(for: 102)

        XCTAssertEqual(reads.ids, [102, 102])
        XCTAssertEqual(opened, sleeping)
        XCTAssertEqual(refreshed, sleeping)
        XCTAssertEqual(refreshed.summary.hub?.power, .asleep)
        XCTAssertEqual(refreshed.summary.hub?.station, .unavailable)
        XCTAssertFalse(model.isLoaded, "Opening a task must not read or follow the task list")
        XCTAssertEqual(Self.values(TaskAuthorityFacts(summary: refreshed.summary))["power"], "Asleep")
    }
}

private final class ReadLog: @unchecked Sendable {
    private let lock = NSLock()
    private var recorded: [Int64] = []

    func record(_ id: Int64) {
        lock.lock(); defer { lock.unlock() }
        recorded.append(id)
    }

    var ids: [Int64] {
        lock.lock(); defer { lock.unlock() }
        return recorded
    }
}
