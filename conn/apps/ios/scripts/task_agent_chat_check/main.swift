// Exercises Conn/TaskAgentChat.swift (with Conn/ThreadLink.swift) on its own, without DesignKit,
// SwiftUI, UniFFI or the app target:
//
//     xcrun swiftc -swift-version 6 ../../Conn/ThreadLink.swift ../../Conn/TaskAgentChat.swift main.swift
//
// test_task_agent_chat.py builds and runs it; it exits non-zero after listing every failing case.
import Foundation

nonisolated(unsafe) var failures: [String] = []
func expect<T: Equatable>(_ actual: T, _ expected: T, _ what: String) {
    if actual != expected { failures.append("\(what): got \(actual), want \(expected)") }
}

// MARK: A Tasks panel `openTaskAgent`, resolved Hub-first

/// What the panel named: its environment and thread, the task and an attempt.
let named = ThreadLink(environmentId: "env-panel", threadId: "thread-panel", taskId: 624, agentId: 7, attemptId: 3)
let pushed = PendingThreadLink(link: named, push: true)
let hubLive = TaskAgentChat.Answer.live(environmentId: "env-hub", threadId: "thread-hub", taskId: 624, agentId: 7)

// Live opens the environment and thread Hub confirmed, never the panel's, keeping the attempt
// and the push (Back returns to the Tasks panel).
let live = TaskAgentChat.route(hubLive, for: pushed)
expect(live, .open(PendingThreadLink(
    link: ThreadLink(environmentId: "env-hub", threadId: "thread-hub", taskId: 624, agentId: 7, attemptId: 3), push: true
)), "live opens Hub's conversation")
expect(live.contactsStation, true, "live may connect its Station")
// A child thread Hub knows only by its attempt.
expect(TaskAgentChat.route(.live(environmentId: "env-hub", threadId: "child", taskId: 624, agentId: nil), for: pushed),
       .open(PendingThreadLink(link: ThreadLink(environmentId: "env-hub", threadId: "child", taskId: 624, attemptId: 3), push: true)),
       "live child keeps the attempt")

// A handoff without a task opens as an ordinary thread link.
let bare = PendingThreadLink(link: ThreadLink(environmentId: "env-1", threadId: "thread-2"), push: false)
expect(TaskAgentChat.route(.notTaskAgent, for: bare), .open(bare), "a bare link opens itself")

// Sleeping or deleted: retained history, no thread, no wake and no Station contact.
for push in [true, false] {
    let route = TaskAgentChat.route(.history, for: PendingThreadLink(link: named, push: push))
    expect(route, .history(push: push), "history (push \(push))")
    expect(route.contactsStation, false, "history wakes nothing (push \(push))")
}
// Revoked fails closed: nothing opens, nothing connects.
let revoked = TaskAgentChat.route(.revoked, for: pushed)
expect(revoked, .refuse, "revoked refuses")
expect(revoked.contactsStation, false, "revoked contacts nothing")

// MARK: The three live interactive states in the native chat

struct Card: Equatable { let id: String; let stale: Bool }
func offered(interactive: Bool = true, approvals: [Card]? = [], question: Card? = nil) -> TaskAgentChat.Mode {
    let offer = TaskAgentChat.offer(interactive: interactive, shownApprovals: approvals, isStaleApproval: { $0.stale },
                                    openQuestion: question, isStaleQuestion: { $0.stale })
    return TaskAgentChat.mode(readingHistory: false, approvalIds: offer.approvals.map(\.id), questionId: offer.question?.id)
}

// `awaiting_approval`: the first fresh approval responds.
expect(offered(approvals: [Card(id: "a1", stale: false), Card(id: "a2", stale: false)]), .approve(requestId: "a1"),
       "awaiting approval offers the first approval")
expect(offered(approvals: [Card(id: "a0", stale: true), Card(id: "a1", stale: false)]), .approve(requestId: "a1"),
       "a stale approval is never offered")
// `asking`: the question, answered from the composer.
expect(offered(question: Card(id: "q1", stale: false)), .answer(requestId: "q1"), "asking offers the question")
expect(offered(approvals: [Card(id: "a1", stale: false)], question: Card(id: "q1", stale: false)), .approve(requestId: "a1"),
       "an approval comes before a question")
expect(offered(question: Card(id: "q1", stale: true)), .followUp, "a stale question is not offered")
// `errored` (or idle): an editable follow-up.
expect(offered(), .followUp, "errored accepts a follow-up")
expect(TaskAgentChat.Mode.followUp.editable, true, "a follow-up is editable")
expect(TaskAgentChat.Mode.answer(requestId: "q").editable, true, "an answer is typed")
expect(TaskAgentChat.Mode.approve(requestId: "a").editable, true, "the composer stays editable under an approval")
// Not interactive (disconnected, or no live snapshot): no card to answer, only the composer.
expect(offered(interactive: false, approvals: [Card(id: "a1", stale: false)], question: Card(id: "q1", stale: false)),
       .followUp, "nothing is answered while not interactive")
expect(offered(approvals: nil, question: Card(id: "q1", stale: false)), .followUp, "no snapshot offers no question")
// Reading an older window: read-only.
let history = TaskAgentChat.mode(readingHistory: true, approvalIds: ["a1"], questionId: "q1")
expect(history, .readOnly, "reading history is read-only")
expect(history.editable, false, "reading history takes no text")

// MARK: Back returns to the Tasks panel

enum Route: Equatable { case panel(String), thread(String) }
enum Tab: Equatable { case threads, tasks }
let panelPath: [Route] = [.panel("tasks-addon")]
let opened = TaskAgentChat.pushing(Route.thread("thread-hub"), onto: panelPath)
expect(opened, [.panel("tasks-addon"), .thread("thread-hub")], "the thread pushes above the panel")
expect(Array(opened.dropLast()), panelPath, "Back pops to the panel")
expect(TaskAgentChat.pushing(Route.thread("thread-hub"), onto: opened), opened, "a repeated tap pushes nothing more")
// From the embedded Tasks tab (empty path): Back returns to the tab.
expect(TaskAgentChat.pushing(Route.thread("t"), onto: []), [.thread("t")], "the thread pushes above the Tasks tab")

// History from the Tasks tab stays on the tab; from a pushed panel it stays put; from a thread
// it pushes the panel above it; an unpushed link opens the Tasks tab.
func historyAt(push: Bool, tab: Tab, path: [Route]) -> String {
    let d = TaskAgentChat.historyDestination(push: push, tab: tab, path: path, tasksTab: Tab.tasks, panel: Route.panel("tasks-addon"))
    return "\(d.tab) \(d.path)"
}
expect(historyAt(push: true, tab: .tasks, path: []), "\(Tab.tasks) \([Route]())", "history from the Tasks tab")
expect(historyAt(push: true, tab: .threads, path: panelPath), "\(Tab.threads) \(panelPath)", "history from the panel")
expect(historyAt(push: true, tab: .threads, path: [.thread("x")]),
       "\(Tab.threads) \([Route.thread("x"), .panel("tasks-addon")])", "history from a thread")
expect(historyAt(push: false, tab: .threads, path: [.thread("x")]), "\(Tab.tasks) \([Route]())", "history from a link")

if failures.isEmpty {
    print("task-agent-chat-check: ok")
} else {
    for failure in failures { print("task-agent-chat-check: \(failure)") }
    exit(1)
}
