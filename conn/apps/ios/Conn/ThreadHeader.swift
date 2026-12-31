import SwiftUI

/// What the title pill says about a thread, from its owner's own list: the same thread id on
/// another machine is another thread. Nothing is made up for what is missing.
struct ThreadIdentity: Equatable {
    var title: String
    var project: String?
    var branch: String?
    var icon: FfiOrbitProjectIconFace?

    /// What the header needs of the open thread. A view that kept the snapshot itself would make every
    /// streamed word copy the thread's messages.
    struct OpenThread: Equatable {
        var title: String?
        var projectId: String?
        var branch: String?

        init(_ snapshot: FfiThreadSnapshot?) {
            (title, projectId, branch) = (snapshot?.title, snapshot?.projectId, snapshot?.branch)
        }
    }

    /// Project · branch, or the one there is.
    var subtitle: String? {
        let parts = [project, branch].compactMap(\.self).filter { !$0.isEmpty }
        return parts.isEmpty ? nil : parts.joined(separator: " · ")
    }

    /// `summary` is the thread's row in the list, which leaves out older settled threads; `open` is
    /// the open thread. `fallback` names it until either is there.
    init(summary: FfiThreadSummary?, open: OpenThread, projects: [FfiProject], fallback: String) {
        title = [open.title, summary?.title, fallback].compactMap(\.self).first { !$0.isEmpty } ?? "Thread"
        let projectId = summary?.projectId ?? open.projectId
        project = summary?.orbitProjectLabel ?? summary?.orbitProjectSlug
            ?? projects.first { $0.id == projectId }?.title
        branch = open.branch ?? summary?.branch
        icon = summary?.orbitProjectIcon
    }
}

/// The thread's header: Back, right beside it the title pill in its own glass, and on the other side
/// the phone of a Codex thread.
struct ThreadHeader: View {
    let store: CoreStore
    let threadId: String
    let fallbackTitle: String
    let open: ThreadIdentity.OpenThread
    let offersCall: Bool
    /// The screen's width.
    let width: CGFloat
    let onBack: () -> Void
    let onDetails: () -> Void
    @Environment(\.connTheme) private var theme

    static let button: CGFloat = 44
    static let gap: CGFloat = 8
    private static let icon: CGFloat = 32
    private static let margin: CGFloat = 16

    /// What the buttons and their gaps leave the pill, which truncates its text there.
    private var pillWidth: CGFloat {
        let buttons: CGFloat = offersCall ? 2 : 1
        return max(Self.button, width - 2 * Self.margin - buttons * (Self.button + Self.gap))
    }

    var body: some View {
        HStack(spacing: 0) {
            Button(action: onBack) {
                ThreadGlyph(name: "chevron-left", size: 22)
                    .flipsForRightToLeftLayoutDirection(true)
                    .foregroundStyle(theme.foreground)
                    .frame(width: Self.button, height: Self.button)
                    .glassEffect(.regular.interactive(), in: .circle)
            }
            .accessibilityLabel("Back")
            CappedWidth(limit: pillWidth) { pill }.padding(.leading, Self.gap)
            Spacer(minLength: 0)
            if offersCall { ThreadCallButton(store: store, threadId: threadId) }
        }
        .buttonStyle(.plain)
        .frame(width: width > 0 ? width - 2 * Self.margin : nil)
    }

    private var pill: some View {
        let identity = ThreadIdentity(
            summary: store.shell?.threads.first { $0.id == threadId }, open: open,
            projects: store.shell?.projects ?? [], fallback: fallbackTitle
        )
        return Button(action: onDetails) {
            HStack(spacing: 8) {
                ProjectIcon(face: identity.icon, size: Self.icon)
                VStack(alignment: .leading, spacing: 0) {
                    Text(identity.title).font(.system(size: 15, weight: .semibold)).lineHeight(.exact(points: 19))
                    if let subtitle = identity.subtitle {
                        Text(subtitle).font(.system(size: 12)).lineHeight(.exact(points: 15))
                            .foregroundStyle(theme.mutedForeground)
                    }
                }
                .lineLimit(1)
                .truncationMode(.tail)
                .foregroundStyle(theme.foreground)
            }
            .padding(.leading, (Self.button - Self.icon) / 2)
            .padding(.trailing, 16)
            .frame(height: Self.button)
            .contentShape(Capsule())
            .glassEffect(.regular.interactive(), in: .capsule)
        }
        .accessibilityElement(children: .combine)
        .accessibilityAddTraits([.isHeader, .isButton])
        .accessibilityHint("Shows the thread details")
        .accessibilityIdentifier("thread.titlePill")
    }
}

/// Its content's own width up to a limit, where the content truncates.
private struct CappedWidth: Layout {
    let limit: CGFloat

    func sizeThatFits(proposal: ProposedViewSize, subviews: Subviews, cache: inout ()) -> CGSize {
        guard let content = subviews.first else { return .zero }
        let width = min(content.sizeThatFits(.unspecified).width, limit)
        return content.sizeThatFits(ProposedViewSize(width: width, height: nil))
    }

    func placeSubviews(in bounds: CGRect, proposal: ProposedViewSize, subviews: Subviews, cache: inout ()) {
        subviews.first?.place(at: bounds.origin, proposal: ProposedViewSize(bounds.size))
    }
}

/// The phone of a Codex thread: starts the call, or hangs up the one on this thread.
struct ThreadCallButton: View {
    let store: CoreStore
    let threadId: String
    @Environment(\.connTheme) private var theme
    @State private var tapped = ContinuousClock.now - .seconds(1)

    var body: some View {
        let live = store.voiceCall.isActive(on: threadId)
        let ready = store.voiceCallBlock(threadId) == nil
        Button {
            // Hang-up takes the phone's place: the rest of a double tap must not end the call.
            guard tapped.duration(to: .now) > .milliseconds(600) else { return }
            tapped = .now
            if live { store.voiceCall.hangUp() } else { store.startVoiceCall(threadId: threadId) }
        } label: {
            Image(systemName: live ? "phone.down.fill" : "phone.fill")
                .font(.system(size: 17, weight: .medium))
                .foregroundStyle(live ? .white : theme.foreground)
                .opacity(live || ready ? 1 : 0.35)
                .frame(width: ThreadHeader.button, height: ThreadHeader.button)
                .contentShape(Circle())
                .glassEffect(live ? .regular.tint(theme.destructive).interactive() : .regular.interactive(), in: .circle)
        }
        .buttonStyle(.plain)
        .disabled(!live && !ready)
        .accessibilityLabel(live ? "Hang up" : "Call Codex")
        .accessibilityHint(live ? "" : store.voiceCallBlock(threadId)?.hint ?? "")
        .accessibilityIdentifier(live ? "thread.hangUpButton" : "thread.callButton")
    }
}

/// What the call does, under the header: connecting, how long it is connected, or why it ended.
struct ThreadCallStatus: View {
    let store: CoreStore
    let threadId: String
    @Environment(\.connTheme) private var theme

    var body: some View {
        let call = store.voiceCall
        Group {
            if call.isActive(on: threadId) {
                live(call)
            } else if call.threadId == threadId, let notice = call.notice {
                HStack(spacing: 8) {
                    Text(notice).fixedSize(horizontal: false, vertical: true)
                    Button { call.dismissNotice() } label: {
                        ThreadGlyph(name: "close", size: 16)
                            .frame(width: 32, height: 32)
                            .contentShape(Rectangle())
                    }
                    .buttonStyle(.plain)
                    .accessibilityLabel("Dismiss")
                    .accessibilityIdentifier("thread.callNotice.dismiss")
                }
                .padding(.leading, 14)
                .padding(.trailing, 4)
                .padding(.vertical, 4)
                .glassEffect(.regular, in: .rect(cornerRadius: 19))
                .accessibilityElement(children: .contain)
                .accessibilityIdentifier("thread.callNotice")
            } else if call.isEnding(on: threadId) {
                status { progress("Ending call…") }
            }
        }
        .font(.system(size: 13, weight: .medium))
        .foregroundStyle(theme.foreground)
        .padding(.horizontal, 16)
        .padding(.top, 8)
        .animation(.easeOut(duration: 0.2), value: call.phase)
        .animation(.easeOut(duration: 0.2), value: call.notice)
        .animation(.easeOut(duration: 0.2), value: call.isEnding(on: threadId))
    }

    private func live(_ call: VoiceCallController) -> some View {
        status {
            switch call.phase {
            case .connected:
                Circle().fill(theme.success).frame(width: 7, height: 7)
                Text("Connected")
                if let since = call.connectedAt {
                    Text(since, style: .timer).monospacedDigit().foregroundStyle(theme.mutedForeground)
                }
            case .reconnecting:
                progress("Reconnecting…")
            case .connecting, .idle:
                progress("Connecting…")
            }
        }
    }

    @ViewBuilder
    private func progress(_ text: String) -> some View {
        ProgressView().controlSize(.mini)
        Text(text)
    }

    private func status(@ViewBuilder _ content: () -> some View) -> some View {
        HStack(spacing: 6) { content() }
        .padding(.horizontal, 14)
        .frame(height: 32)
        .glassEffect(.regular, in: .capsule)
        .accessibilityElement(children: .combine)
        .accessibilityIdentifier("thread.callStatus")
    }
}
