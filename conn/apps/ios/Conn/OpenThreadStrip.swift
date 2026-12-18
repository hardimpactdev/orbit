import SwiftUI

/// What the open thread's strip above the composer draws, read straight from the core's
/// `FfiOpenThreadState` (conn-state's shared `OpenThreadState`). Every rule (which goal state,
/// whether a seen met goal stays met, when the thread counts as disconnected) is decided in
/// Rust; this only gives each supplied state its words and glyph.
struct OpenThreadPresentation: Equatable, Hashable {
    struct Goal: Equatable, Hashable {
        let objective: String
        let status: FfiOpenGoalStatus
        /// Codex's counters, `12.4k tokens · 1m 35s`; `nil` before any use.
        let usage: String?
    }

    let goal: Goal?
    let activity: FfiOpenActivity
    let unread: Bool
    /// What the thread, or a child of it, asks of the user (the card itself is the composer's).
    let request: FfiOpenRequest?

    init(_ state: FfiOpenThreadState) {
        goal = state.goal.map {
            Goal(objective: $0.objective, status: $0.status,
                 usage: Self.usage(tokens: $0.tokensUsed, budget: $0.tokenBudget, seconds: $0.timeUsedSeconds))
        }
        activity = state.activity
        unread = state.unread
        request = state.pendingRequest
    }

    /// The strip shows for a goal, an activity worth naming, or a request the composer has no
    /// card for.
    var isVisible: Bool { goal != nil || activityLabel != nil || requestLabel != nil }

    /// The goal chip's words, as desktop's goal strip names them.
    static func label(_ status: FfiOpenGoalStatus) -> String {
        switch status {
        case .checking: "Checking"
        case .active: "Active"
        case .paused: "Paused"
        case .blocked: "Blocked"
        case .usageLimited: "Usage limit"
        case .budgetLimited: "Budget limit"
        case .runFailed: "Run failed"
        case .complete: "Complete"
        }
    }

    /// The goal chip's badge glyph, the same as the inbox row's badge for that state.
    static func glyph(_ status: FfiOpenGoalStatus) -> String {
        switch status {
        case .checking, .active: "circle-dashed-dot"
        case .paused: "pause"
        case .usageLimited, .budgetLimited: "warning"
        case .blocked, .runFailed: "error-circle"
        case .complete: "check-circle"
        }
    }

    /// The activity's words; idle says nothing.
    var activityLabel: String? {
        switch activity {
        case .disconnected: "Disconnected"
        case .working: "Working"
        case .waiting: "Waiting"
        case .failed: "Failed"
        case .idle: nil
        }
    }

    /// What the thread asks when the composer has no card for it: a child asks, or the
    /// timeline has not caught up with the request (`actionable` is the core's).
    var requestLabel: String? {
        guard let request, request.child || !request.actionable else { return nil }
        switch (request.kind, request.child) {
        case (.approval, false): return "Waiting on your approval"
        case (.question, false): return "Waiting on your answer"
        case (.approval, true): return "A subagent waits on your approval"
        case (.question, true): return "A subagent waits on your answer"
        }
    }

    private static func usage(tokens: Int64?, budget: Int64?, seconds: Int64?) -> String? {
        var parts: [String] = []
        if let tokens, tokens > 0 {
            let used = tokens >= 1_000 ? String(format: "%.1fk", Double(tokens) / 1_000) : "\(tokens)"
            let of = budget.flatMap { $0 > 0 ? " of \($0 / 1_000)k" : nil } ?? ""
            parts.append("\(used)\(of) tokens")
        }
        if let seconds, seconds > 0 {
            parts.append(seconds >= 60 ? "\(seconds / 60)m \(seconds % 60)s" : "\(seconds)s")
        }
        return parts.isEmpty ? nil : parts.joined(separator: " · ")
    }
}

/// The open thread's goal objective with its state, and its activity, above the composer.
struct OpenThreadStripView: View {
    let presentation: OpenThreadPresentation
    @Environment(\.connTheme) private var theme

    private func tone(_ status: FfiOpenGoalStatus) -> Color {
        switch status {
        case .checking, .active, .paused, .usageLimited, .budgetLimited: theme.goal
        case .blocked, .runFailed: theme.destructive
        case .complete: theme.success
        }
    }

    private var activityTone: Color {
        switch presentation.activity {
        case .disconnected, .failed: theme.destructive
        case .working: theme.info
        case .waiting, .idle: theme.mutedForeground
        }
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 4) {
            if let goal = presentation.goal {
                HStack(alignment: .firstTextBaseline, spacing: 6) {
                    Image("badge-" + OpenThreadPresentation.glyph(goal.status))
                        .resizable()
                        .renderingMode(.template)
                        .frame(width: 12, height: 12)
                        .foregroundStyle(tone(goal.status))
                        .accessibilityHidden(true)
                    Text(goal.objective)
                        .font(.system(size: 13, weight: .medium))
                        .foregroundStyle(theme.foreground)
                        .lineLimit(2)
                        .accessibilityIdentifier("thread.goal.objective")
                    Spacer(minLength: 4)
                    Text(OpenThreadPresentation.label(goal.status))
                        .font(.system(size: 11, weight: .semibold))
                        .foregroundStyle(tone(goal.status))
                        .accessibilityIdentifier("thread.goal.status")
                }
                if let usage = goal.usage {
                    Text(usage)
                        .font(.system(size: 11).monospacedDigit())
                        .foregroundStyle(theme.mutedForeground)
                }
            }
            if let request = presentation.requestLabel {
                Text(request)
                    .font(.system(size: 11, weight: .semibold))
                    .foregroundStyle(theme.warning)
                    .accessibilityIdentifier("thread.request")
            }
            if let activity = presentation.activityLabel {
                Text(activity)
                    .font(.system(size: 11, weight: .semibold))
                    .foregroundStyle(activityTone)
                    .accessibilityIdentifier("thread.activity")
            }
        }
        .padding(.horizontal, 12)
        .padding(.vertical, 8)
        .frame(maxWidth: .infinity, alignment: .leading)
        .glassEffect(.regular, in: .rect(cornerRadius: 14))
        .accessibilityElement(children: .combine)
        .accessibilityIdentifier("thread.openState")
    }
}
