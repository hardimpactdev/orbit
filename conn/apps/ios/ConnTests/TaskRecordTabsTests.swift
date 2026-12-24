import SwiftUI
import UIKit
import XCTest
@testable import Conn

@MainActor
final class TaskRecordTabsTests: XCTestCase {
    func testTaskRecordTabs() {
        XCTAssertEqual(TaskRecordView.Section.allCases.map(\.label), ["Overview", "Objectives", "Agents"])
    }

    func testObjectiveRowsKeepBridgeOrderAndShowProgress() throws {
        let first = FfiTaskObjective(
            id: "fix", position: 1, title: "Remove the race", area: "Browser",
            verifyNote: "Check both fixtures.", requiresHostedCi: false, checked: true)
        let second = FfiTaskObjective(
            id: "browser-check", position: 2, title: "Run the browser checks", area: nil,
            verifyNote: nil, requiresHostedCi: true, checked: false)
        let rows = TaskObjectiveRows(objectives: [first, second])
        XCTAssertEqual(rows.objectives.map(\.position), [1, 2])
        XCTAssertEqual(rows.objectives.map(\.recordStatusText), ["Done · Browser", "Pending · Hosted CI"])
        let rendered = try render(rows)
        XCTAssertGreaterThan(rendered.size.height, 2 * 46)
        var withoutNote = first
        withoutNote.verifyNote = nil
        let shorter = try render(TaskObjectiveRows(objectives: [withoutNote, second]))
        XCTAssertGreaterThan(rendered.size.height, shorter.size.height)
    }

    func testAgentsRenderTaskAndSingleSubtaskScopesWithoutGrouping() throws {
        let implementer = FfiTaskAgent(
            id: 1, role: .implementer, scope: "per_task_group", subtaskId: nil, provider: "codex",
            driverKind: "codex", model: "Demo", effort: nil, state: .working, stateText: "Working",
            stateTone: .info, createdAt: nil, conversation: nil)
        let reviewer = FfiTaskAgent(
            id: 2, role: .reviewer, scope: "per_subtask", subtaskId: 42, provider: "claude",
            driverKind: "claudeAgent", model: nil, effort: nil, state: .stopped, stateText: "Stopped",
            stateTone: .muted, createdAt: nil, conversation: nil)
        let rows = TaskAgentRows(agents: [implementer, reviewer], error: nil)
        XCTAssertEqual(rows.agents.map(\.recordTitle), ["Implementer · Whole task", "Reviewer · Subtask #42"])
        XCTAssertEqual(rows.agents.map(\.recordStatusText), ["Working · Demo", "Stopped · claude"])
        XCTAssertGreaterThanOrEqual(try render(rows).size.height, 2 * 46)
    }

    func testEmptyObjectivesAndRosterFailureRenderDistinctMessages() throws {
        let objectives = try render(TaskObjectiveRows(objectives: []))
        let empty = try render(TaskAgentRows(agents: [], error: nil))
        let failure = try render(TaskAgentRows(agents: [], error: "Could not load agents."))
        XCTAssertGreaterThan(objectives.size.height, 0)
        XCTAssertGreaterThan(empty.size.height, 0)
        XCTAssertGreaterThan(failure.size.height, 0)
        XCTAssertNotEqual(empty.pngData(), failure.pngData())
        XCTAssertNotEqual(objectives.pngData(), empty.pngData())
    }

    private func render(_ rows: some View) throws -> UIImage {
        let content = VStack(alignment: .leading, spacing: 0) { rows }
            .font(.system(size: 14))
            .frame(width: 350, alignment: .leading)
        return try XCTUnwrap(ImageRenderer(content: content).uiImage)
    }
}
