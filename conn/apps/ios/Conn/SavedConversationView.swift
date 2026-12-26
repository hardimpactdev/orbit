import SwiftUI

/// A finished task agent's current conversation as Hub saved it: its user and assistant text, in
/// order. Read only. Built from the resolver's History answer, never from a Conn Server, and never
/// stored.
struct SavedConversation: Equatable {
    struct Row: Identifiable, Equatable {
        let id: String
        let kind: FfiAgentLinkMessageKind
        /// `nil` when the capture left the text out.
        let text: String?
        let timestamp: String?
    }

    let taskId: Int64
    let agentId: Int64
    let attemptId: Int64
    /// The agent's row title, such as "Reviewer · Subtask #42".
    let title: String
    let rows: [Row]
    /// "Tool activity isn’t included", with the count Hub recorded when it recorded one.
    let activityLine: String
    /// Set when the saved copy is partial: what is missing, in safe words.
    let warning: String?

    /// Only an answer that names this task and agent, the attempt that holds the conversation and
    /// at least one saved message makes a reader. `nil` otherwise.
    init?(history: FfiAgentLinkHistory, taskId: Int64, agentId: Int64, title: String) {
        guard history.taskId == taskId, history.agentId == agentId,
              let attemptId = history.attemptId, history.conversation != nil,
              history.state == .available || history.state == .incomplete,
              let transcript = history.transcript, !transcript.messages.isEmpty
        else { return nil }
        self.taskId = taskId
        self.agentId = agentId
        self.attemptId = attemptId
        self.title = title
        rows = transcript.messages.map {
            Row(id: $0.id, kind: $0.kind, text: $0.text, timestamp: $0.timestamp)
        }
        activityLine = Self.activityLine(transcript.omittedActivity)
        warning = Self.warning(state: history.state, transcript: transcript)
    }

    /// Hub's count is shown whenever it sent one, zero included: only a missing count goes unsaid.
    static func activityLine(_ omitted: UInt64?) -> String {
        let line = "Tool activity isn’t included"
        guard let omitted else { return line }
        return line + " · \(omitted) activity \(omitted == 1 ? "item" : "items") omitted"
    }

    /// Why a saved copy is partial, from Hub's reason code and omissions. Never Hub's own text.
    static func warning(state: FfiAgentLinkHistoryState, transcript: FfiAgentLinkTranscript) -> String? {
        guard state == .incomplete || transcript.unreadable > 0 || transcript.oversized > 0 else { return nil }
        var parts = ["Some of this conversation wasn’t saved."]
        if state == .incomplete { parts.append(issueText(transcript.issue)) }
        if transcript.oversized > 0 {
            parts.append(count(transcript.oversized, "message was", "messages were") + " too long to keep.")
        }
        if transcript.unreadable > 0 {
            parts.append(count(transcript.unreadable, "saved entry", "saved entries") + " can’t be shown.")
        }
        return parts.joined(separator: " ")
    }

    /// Hub's reason code, in words. Unknown or missing codes get the general sentence.
    static func issueText(_ issue: FfiAgentLinkCaptureIssue?) -> String {
        switch issue {
        case .unavailable: "The task instance couldn’t be read while saving."
        case .timedOut: "Saving ran out of time."
        case .pageLimit: "The conversation was longer than a save keeps."
        case .byteLimit: "The conversation was larger than a save keeps."
        case .childLimit: "It delegated to more threads than a save keeps."
        case .cursorStalled: "Saving stopped early."
        case .malformed: "Saving got an unexpected answer."
        case .childrenIncomplete: "A delegated thread wasn’t saved in full."
        case .pageIncomplete, .other, nil: "Some entries were left out."
        }
    }

    private static func count(_ n: UInt64, _ one: String, _ many: String) -> String {
        "\(n) " + (n == 1 ? one : many)
    }
}

/// The saved conversation in the thread's own rows, with no composer, live state or actions.
struct SavedConversationView: View {
    let saved: SavedConversation
    @Environment(\.connTheme) private var theme

    var body: some View {
        ScrollView {
            LazyVStack(alignment: .leading, spacing: ThreadFeed.spacing) {
                SavedConversationHeader(saved: saved)
                ForEach(saved.rows) { row in
                    SavedMessageRow(row: row)
                }
            }
            .frame(maxWidth: .infinity, alignment: .leading)
            .padding(.horizontal, 12)
            .padding(.top, 16)
            .padding(.bottom, 48)
        }
        // Links in saved text go nowhere: no thread, task or system opens from here.
        .environment(\.openURL, MessageActions.inert.openURL)
        .background(theme.background)
        .navigationTitle(saved.title)
        .navigationSubtitle("Saved conversation")
        .navigationBarTitleDisplayMode(.inline)
        .accessibilityIdentifier("task.agent.saved")
    }
}

/// What the reader is and what it leaves out.
struct SavedConversationHeader: View {
    let saved: SavedConversation
    @Environment(\.connTheme) private var theme

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            Label("Saved conversation · read only", systemImage: "archivebox")
                .font(.system(size: 13, weight: .medium))
                .foregroundStyle(theme.mutedForeground)
                .accessibilityIdentifier("task.agent.saved.badge")
            Text(saved.activityLine)
                .font(.system(size: 13))
                .foregroundStyle(theme.mutedForeground)
                .accessibilityIdentifier("task.agent.saved.activity")
            if let warning = saved.warning {
                KitNotice(warning, icon: .warning, tone: .warning)
                    .accessibilityIdentifier("task.agent.saved.partial")
            }
        }
    }
}

/// One saved message, drawn by the live feed's own presentation with no actions.
struct SavedMessageRow: View {
    let row: SavedConversation.Row
    /// Saved text never opens links, starts drafts or acts on plans.
    let actions = MessageActions.inert
    @Environment(\.connTheme) private var theme

    var body: some View {
        if let text = row.text {
            switch row.kind {
            case .user:
                UserMessageBubble(text: text, date: row.timestamp)
            case .assistant:
                AssistantMessageText(markdown: text, timestamp: row.timestamp, actions: actions)
            case .plan:
                VStack(alignment: .leading, spacing: 6) {
                    Label("Proposed plan", systemImage: "checklist")
                        .font(.system(size: 13, weight: .medium))
                        .foregroundStyle(theme.mutedForeground)
                    AssistantMessageText(markdown: text, timestamp: row.timestamp, actions: actions)
                }
            }
        } else {
            Text("This message’s text wasn’t saved.")
                .font(.system(size: 14)).italic()
                .foregroundStyle(theme.mutedForeground)
                .frame(maxWidth: .infinity, alignment: row.kind == .user ? .trailing : .leading)
        }
    }
}
