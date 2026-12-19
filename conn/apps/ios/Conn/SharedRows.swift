import SwiftUI

// Rows, record views, colours and Orbit's pull request notices shared by the Pull requests tab,
// the Inbox and the Panels tab.

// MARK: - Orbit realtime follower

/// Follows Orbit's realtime notices while a workspace list that needs them is on screen. It reads
/// nothing on a task notice: the hosted Tasks panel reads its own board. A pull request notice
/// goes out as `.orbitPullRequestsChanged`; a profile change goes to `onProfileChanged`.
@MainActor
final class OrbitRealtimeFollower {
    private var orbit: OrbitCore?
    private var listener: OrbitRealtimeListener?
    private let profileChanged: @MainActor @Sendable () -> Void

    init(onProfileChanged: @escaping @MainActor @Sendable () -> Void = {}) {
        profileChanged = onProfileChanged
    }

    var isFollowing: Bool { listener != nil }

    func start() {
        guard listener == nil, let orbit = orbitCore() else { return }
        let listener = OrbitRealtimeListener(profileChanged: profileChanged)
        self.listener = listener
        orbit.startRealtime(listener: listener)
    }

    func stop() {
        guard listener != nil else { return }
        orbit?.stopRealtime()
        listener = nil
    }

    private func orbitCore() -> OrbitCore? {
        if let orbit { return orbit }
        #if DEBUG && targetEnvironment(simulator)
        let gateway = ProcessInfo.processInfo.environment["CONN_TEST_TASK_GATEWAY"]
        #else
        let gateway: String? = nil
        #endif
        orbit = try? OrbitCore(gatewayUrl: gateway)
        return orbit
    }
}

/// Orbit's realtime notices, handed to the main actor.
private final class OrbitRealtimeListener: OrbitListener, @unchecked Sendable {
    private let profileChanged: @MainActor @Sendable () -> Void

    init(profileChanged: @escaping @MainActor @Sendable () -> Void) {
        self.profileChanged = profileChanged
    }

    func onTasksChanged(taskId: Int64?) {}

    func onRealtimeStatus(status: FfiTasksLiveStatus) {}

    func onFleetChanged() {}

    func onProfileChanged() {
        let changed = profileChanged
        Task { @MainActor in changed() }
    }

    func onPullRequestsChanged() {
        NotificationCenter.default.post(name: .orbitPullRequestsChanged, object: nil)
    }
}

extension Notification.Name {
    static let orbitPullRequestsChanged = Notification.Name("orbit.pullRequests.changed")
}

// MARK: - List rows

/// The lab's `ProjectListRow` (Pull requests): inset 8, padding 12/8/12/4, the
/// project favicon (status dot on its corner) and title on line 1, 13/17 details under the title.
struct ProjectListRow<Trailing: View, Meta: View>: View {
    let project: ProjectIdentity
    let status: ProjectListStatus
    let title: String
    var titleWeight: Font.Weight = .medium
    @ViewBuilder let trailing: Trailing
    @ViewBuilder let meta: Meta
    @Environment(\.connTheme) private var theme

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            HStack(alignment: .center, spacing: 12) {
                if case let .dot(state) = status {
                    ProjectFaviconView(identity: project, size: 20)
                        .overlay(alignment: .topTrailing) {
                            StatusDot(state: state).offset(x: 4, y: -4)
                        }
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

/// A list row's corner mark.
enum ProjectListStatus {
    case dot(StatusDotState)
}

/// The lab's `StatusDot` states and colours.
enum StatusDotState {
    case working, waiting, done, failed, limited, merged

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

// MARK: - Records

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

/// The lab's status indicators for subtasks and checks.
enum RecordStatus {
    case passed, failed, running, queued, todo
}

/// `check-circle` / `error-circle` glyphs, or the 18pt `StatusRing` (spinning while running).
struct RecordStatusIndicator: View {
    let status: RecordStatus
    var iconSize: CGFloat = 18
    /// A failed check is amber; a failed subtask keeps the text colour.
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
