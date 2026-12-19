import Foundation

/// The decisions behind a task agent opened from the Tasks panel (`openTaskAgent`) or a link,
/// with no DesignKit, SwiftUI or UniFFI type, so `scripts/task_agent_chat_check` runs them with
/// the host Swift compiler:
///
/// - where Hub's answer goes (`route`): only `Live` and a bare link open a thread; history and a
///   revocation never connect, wake or contact a Station;
/// - what the native chat offers (`offer`, `mode`): an approval to respond to, a question to
///   answer, or an editable follow-up (an errored or idle agent);
/// - where Back returns (`pushing`, `historyDestination`).
///
/// `CoreStore`, `ThreadView` and `WorkspaceRootView` map their own types onto these.
enum TaskAgentChat {
    // MARK: Hub's answer

    /// `FfiAgentLinkDisposition` without its payloads: what `CoreStore.apply` decides on.
    enum Answer: Equatable, Sendable {
        /// Hub confirmed the conversation awake, ready and usable on `environmentId`.
        case live(environmentId: String, threadId: String, taskId: Int64, agentId: Int64?)
        /// The link names no task; Hub was not asked.
        case notTaskAgent
        /// Hub kept only history.
        case history
        /// Hub refused this caller.
        case revoked
    }

    /// What a resolved link does.
    enum Route: Equatable, Sendable {
        /// Open this thread natively: Hub's environment and thread for `Live`, the link itself for
        /// a bare link. `push` keeps the screen it was opened from beneath it for Back.
        case open(PendingThreadLink)
        /// Show the hosted Tasks history; nothing connects.
        case history(push: Bool)
        /// Clear what the link showed and show the refusal; nothing connects.
        case refuse

        /// Only an opened thread may connect its environment. History and a refusal never wake an
        /// Instance or contact its Station.
        var contactsStation: Bool {
            if case .open = self { return true }
            return false
        }
    }

    /// Where `answer` takes `pending`. `Live` opens on the environment and thread Hub confirmed,
    /// never the ones the panel or link named, keeping only the link's attempt.
    static func route(_ answer: Answer, for pending: PendingThreadLink) -> Route {
        switch answer {
        case let .live(environmentId, threadId, taskId, agentId):
            let link = ThreadLink(environmentId: environmentId, threadId: threadId, taskId: taskId,
                                  agentId: agentId, attemptId: pending.link.attemptId)
            return .open(PendingThreadLink(link: link, push: pending.push))
        case .notTaskAgent: return .open(pending)
        case .history: return .history(push: pending.push)
        case .revoked: return .refuse
        }
    }

    // MARK: The live chat

    /// What the thread's composer area offers.
    enum Mode: Equatable, Sendable {
        /// An agent awaiting approval: the approval card, its buttons respond.
        case approve(requestId: String)
        /// An agent asking: the question card; the composer's text answers it.
        case answer(requestId: String)
        /// The composer sends a follow-up: an errored or idle agent, or one still working (which
        /// queues or steers).
        case followUp
        /// Nothing can be sent or answered: an older window of the thread is on screen.
        case readOnly

        /// The composer takes text.
        var editable: Bool { self != .readOnly }
    }

    /// The approvals and the question offered: only while `interactive` (connected and live at the
    /// tail), approvals from the shown snapshot (`shownApprovals`, `nil` without one), the question
    /// only from the open thread's own snapshot and only without an approval, and never a card the
    /// core lists as stale.
    static func offer<Approval, Question>(
        interactive: Bool, shownApprovals: [Approval]?, isStaleApproval: (Approval) -> Bool,
        openQuestion: Question?, isStaleQuestion: (Question) -> Bool
    ) -> (approvals: [Approval], question: Question?) {
        guard interactive, let shownApprovals else { return ([], nil) }
        let approvals = shownApprovals.filter { !isStaleApproval($0) }
        guard approvals.isEmpty, let question = openQuestion, !isStaleQuestion(question) else { return (approvals, nil) }
        return (approvals, question)
    }

    /// The composer area's mode for what `offer` returned. Reading history wins; then the first
    /// approval, then the question; otherwise a follow-up.
    static func mode(readingHistory: Bool, approvalIds: [String], questionId: String?) -> Mode {
        if readingHistory { return .readOnly }
        if let first = approvalIds.first { return .approve(requestId: first) }
        if let questionId { return .answer(requestId: questionId) }
        return .followUp
    }

    // MARK: Back

    /// `path` with `route` pushed on top: what is beneath, such as the panel, stays for Back. A
    /// repeated open pushes nothing more.
    static func pushing<Route: Equatable>(_ route: Route, onto path: [Route]) -> [Route] {
        path.last == route ? path : path + [route]
    }

    /// Where a task agent's history opens: the hosted Tasks panel. One opened above a screen (a
    /// thread, or the panel itself) pushes `panel` above it so Back returns there, or stays put
    /// when it is already on top; any other opens the Tasks tab with nothing pushed.
    static func historyDestination<Tab, Route: Equatable>(
        push: Bool, tab: Tab, path: [Route], tasksTab: Tab, panel: Route
    ) -> (tab: Tab, path: [Route]) {
        guard push, !path.isEmpty else { return (tasksTab, []) }
        return (tab, pushing(panel, onto: path))
    }
}
