import AppKit
import SwiftUI

/// Minimal inlined design tokens, motion curves, toolbar chrome, status spinner, and Heroicons
/// (20 pt solid) used by `OrbitApp`, matching `DesignKit` so `apps/macos` builds cleanly without
/// any external local package dependency.
///
/// Heroicons paths are MIT-licensed — Copyright (c) Tailwind Labs, Inc.
enum Kit {
    enum Motion {
        static let fast = Animation.timingCurve(0.23, 1, 0.32, 1, duration: 0.12)
        static let base = Animation.timingCurve(0.23, 1, 0.32, 1, duration: 0.18)
        static let slow = Animation.timingCurve(0.23, 1, 0.32, 1, duration: 0.24)
    }

    static let toolbarGroupHeight: CGFloat = 30
}

extension Font {
    /// 13 pt medium: text in buttons.
    static var kitButton: Font { .system(size: 13, weight: .medium) }
}

extension Color {
    static var kitContent: Color { .kitDynamic(light: 0xF5F5F7, dark: 0x1E1E1F) }
    static var kitSurface: Color { .kitDynamic(light: 0xFFFFFF, dark: 0x2A2A2C) }
    static var kitSeparator: Color { .kitDynamic(light: 0x000000, lightAlpha: 0.08, dark: 0xFFFFFF, darkAlpha: 0.08) }
    static var kitHover: Color { .kitDynamic(light: 0x000000, lightAlpha: 0.045, dark: 0xFFFFFF, darkAlpha: 0.06) }
    static var kitTile: Color { .kitDynamic(light: 0x000000, lightAlpha: 0.055, dark: 0xFFFFFF, darkAlpha: 0.08) }
    static var kitInk: Color { .kitDynamic(light: 0x1D1D1F, dark: 0xECECEE) }
    static var kitOnInk: Color { .kitDynamic(light: 0xFFFFFF, dark: 0x1D1D1F) }
    static var kitRaised: Color { .kitDynamic(light: 0xFFFFFF, dark: 0x353538) }
    static var kitBorder: Color { .kitDynamic(light: 0x000000, lightAlpha: 0.13, dark: 0xFFFFFF, darkAlpha: 0.14) }
    static var kitErrorText: Color { .kitDynamic(light: 0xC4271C, dark: 0xFF6B61) }
    static var kitWarningIcon: Color { .kitDynamic(light: 0xF2A900, dark: 0xFFD60A) }

    static func kitDynamic(light: UInt32, lightAlpha: Double = 1, dark: UInt32, darkAlpha: Double = 1) -> Color {
        func components(_ isDark: Bool) -> (CGFloat, CGFloat, CGFloat, CGFloat) {
            let hex = isDark ? dark : light
            return (
                CGFloat((hex >> 16) & 0xFF) / 255,
                CGFloat((hex >> 8) & 0xFF) / 255,
                CGFloat(hex & 0xFF) / 255,
                isDark ? darkAlpha : lightAlpha
            )
        }
        return Color(nsColor: NSColor(name: nil) { appearance in
            let (r, g, b, a) = components(appearance.bestMatch(from: [.aqua, .darkAqua]) == .darkAqua)
            return NSColor(srgbRed: r, green: g, blue: b, alpha: a)
        })
    }
}

// MARK: - Toolbar Chrome

struct KitToolbarGroup<Content: View>: View {
    let content: Content
    let showsSeparators: Bool

    init(showsSeparators: Bool = true, @ViewBuilder content: () -> Content) {
        self.showsSeparators = showsSeparators
        self.content = content()
    }

    var body: some View {
        Group(subviews: content) { subviews in
            HStack(spacing: 0) {
                ForEach(subviews) { subview in
                    if showsSeparators && subview.id != subviews.first?.id {
                        Rectangle().fill(Color.kitSeparator).frame(width: 0.5, height: 14)
                    }
                    subview
                }
            }
        }
        .padding(2)
        .glassEffect(.regular.interactive(), in: Capsule())
    }
}

struct KitToolbarMenu<Items: View>: View {
    let icon: KitIcon
    let help: String
    let items: Items
    @State private var hovering = false

    init(icon: KitIcon = .more, help: String = "More", @ViewBuilder items: () -> Items) {
        self.icon = icon
        self.help = help
        self.items = items()
    }

    var body: some View {
        Menu { items } label: { KitToolbarLabel(content: .icon(icon), hovering: hovering) }
            .menuStyle(.button)
            .buttonStyle(.plain)
            .menuIndicator(.hidden)
            .fixedSize()
            .onHover { hovering = $0 }
            .help(help)
    }
}

struct KitToolbarLabel: View {
    enum Content { case icon(KitIcon), text(String) }
    let content: Content
    let hovering: Bool

    @Environment(\.kitToolbarHeight) private var height

    var body: some View {
        Group {
            switch content {
            case .icon(let icon):
                KitIconImage(icon, size: height * 0.43, weight: .medium).frame(width: height - 4)
            case .text(let title):
                Text(title).font(.kitButton).padding(.horizontal, 11)
            }
        }
        .frame(height: height - 4)
        .foregroundStyle(.primary)
        .background(hovering ? Color.kitHover : .clear, in: Capsule())
        .contentShape(Capsule())
    }
}

extension EnvironmentValues {
    @Entry var kitToolbarHeight: CGFloat = Kit.toolbarGroupHeight
}

// MARK: - Status Spinner & Morph Transition

struct KitStatusIcon: View {
    enum Status: Sendable { case ok, warning, error, pending, working }
    let status: Status
    let size: CGFloat
    let label: String?

    init(_ status: Status, size: CGFloat = 18, label: String? = nil) {
        self.status = status
        self.size = size
        self.label = label
    }

    var body: some View {
        ZStack {
            KitStatusMark(status: status, size: size).id(status).transition(.kitMorph)
        }
        .frame(width: size, height: size)
        .animation(Kit.Motion.base, value: status)
        .accessibilityElement()
        .accessibilityLabel(label ?? defaultLabel)
    }

    private var defaultLabel: String {
        switch status {
        case .ok: "Done"
        case .warning: "Warning"
        case .error: "Error"
        case .pending: "Pending"
        case .working: "Working"
        }
    }
}

private struct KitStatusMark: View {
    let status: KitStatusIcon.Status
    let size: CGFloat
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @Environment(\.self) private var environment

    var body: some View {
        switch status {
        case .ok: KitIconImage(.done, size: size).foregroundStyle(.primary)
        case .warning: KitIconImage(.alert, size: size).foregroundStyle(Color.kitWarningIcon)
        case .error: KitIconImage(.clear, size: size).foregroundStyle(Color.kitErrorText)
        case .pending: KitIconImage(.clock, size: size).foregroundStyle(.tertiary)
        case .working:
            let width = max(1.5, size * 0.1)
            ZStack {
                Circle().strokeBorder(Color.kitTile, lineWidth: width)
                KitTurningArc(width: width, color: Color.primary.resolve(in: environment).cgColor, turning: !reduceMotion)
            }
        }
    }
}

private struct KitTurningArc: NSViewRepresentable {
    let width: CGFloat
    let color: CGColor
    let turning: Bool

    func makeNSView(context: Context) -> KitArcView { KitArcView() }

    func updateNSView(_ view: KitArcView, context: Context) {
        view.arc.lineWidth = width
        view.arc.strokeColor = color
        view.turning = turning
    }
}

private final class KitArcView: NSView {
    let arc = CAShapeLayer()
    var turning = true { didSet { turn() } }

    init() {
        super.init(frame: .zero)
        wantsLayer = true
        arc.fillColor = nil
        arc.lineCap = .round
        arc.strokeEnd = 0.28
        layer?.addSublayer(arc)
    }

    required init?(coder: NSCoder) { fatalError("init(coder:) is not used") }

    override func layout() {
        super.layout()
        CATransaction.begin()
        CATransaction.setDisableActions(true)
        arc.frame = bounds
        let inset = arc.lineWidth / 2
        arc.path = CGPath(ellipseIn: bounds.insetBy(dx: inset, dy: inset), transform: nil)
        CATransaction.commit()
    }

    override func viewDidMoveToWindow() {
        super.viewDidMoveToWindow()
        turn()
    }

    private func turn() {
        let key = "kitTurn"
        guard turning && window != nil else {
            arc.removeAnimation(forKey: key)
            return
        }
        guard arc.animation(forKey: key) == nil else { return }
        let anim = CABasicAnimation(keyPath: "transform.rotation.z")
        anim.fromValue = 0
        anim.toValue = -2 * CGFloat.pi
        anim.duration = 0.9
        anim.repeatCount = .infinity
        anim.isRemovedOnCompletion = false
        arc.add(anim, forKey: key)
    }
}

private struct KitMorphEffect: ViewModifier {
    let hidden: Bool

    func body(content: Content) -> some View {
        content
            .opacity(hidden ? 0 : 1)
            .scaleEffect(hidden ? 0.5 : 1)
            .blur(radius: hidden ? 2 : 0)
    }
}

extension AnyTransition {
    static var kitMorph: AnyTransition {
        .modifier(active: KitMorphEffect(hidden: true), identity: KitMorphEffect(hidden: false))
    }
}

// MARK: - Heroicons (20×20 mini solid vector glyphs)

enum KitIcon: String, CaseIterable, Sendable {
    case database, lock, globe, server
    case desktop, info, sync, stop, play
    case clear, search, done, copy, warning, alert, clock, more

    var heroicon: String {
        switch self {
        case .database: "circle-stack"
        case .lock: "lock-closed"
        case .globe: "globe-alt"
        case .server: "server"
        case .desktop: "computer-desktop"
        case .info: "information-circle"
        case .sync: "arrow-path"
        case .stop: "stop"
        case .play: "play"
        case .clear: "x-circle"
        case .search: "magnifying-glass"
        case .done: "check-circle"
        case .copy: "document-duplicate"
        case .warning: "exclamation-triangle"
        case .alert: "exclamation-circle"
        case .clock: "clock"
        case .more: "ellipsis-horizontal"
        }
    }

    var heroScale: CGFloat {
        switch self {
        case .more: 1.3
        default: 1.2
        }
    }
}

struct KitIconImage: View {
    private let heroName: String
    private let size: CGFloat
    private let scale: CGFloat
    private let spinning: Bool

    init(_ icon: KitIcon, size: CGFloat, weight: Font.Weight = .regular, spinning: Bool = false) {
        _ = weight
        self.heroName = icon.heroicon
        self.size = size
        self.scale = icon.heroScale
        self.spinning = spinning
    }

    init(named name: String, size: CGFloat, scale: CGFloat = 1.2, spinning: Bool = false) {
        #if DEBUG
        assert(HeroiconGlyphs.paths(named: name) != nil, "KitIconImage(named:): '\(name)' not found in HeroiconGlyphs")
        #endif
        self.heroName = name
        self.size = size
        self.scale = scale
        self.spinning = spinning
    }

    var body: some View {
        let layers = HeroiconGlyphs.paths(named: heroName) ?? []
        ZStack {
            ForEach(Array(layers.enumerated()), id: \.offset) { _, layer in
                HeroiconPathShape(pathData: layer.data)
                    .fill(style: FillStyle(eoFill: layer.evenOdd))
            }
        }
        .frame(width: size * scale, height: size * scale)
        .modifier(KitSpin(active: spinning))
    }
}

private struct KitSpin: ViewModifier {
    let active: Bool
    @State private var angle = 0.0

    func body(content: Content) -> some View {
        content
            .rotationEffect(.degrees(angle))
            .onChange(of: active, initial: true) { _, active in
                if active {
                    withAnimation(.linear(duration: 1).repeatForever(autoreverses: false)) { angle = 360 }
                } else {
                    withAnimation(Kit.Motion.fast) { angle = 0 }
                }
            }
    }
}

enum HeroiconGlyphs {
    struct Layer: Sendable {
        let data: String
        let evenOdd: Bool
    }

    static let catalog: [String: [Layer]] = [
        "circle-stack": [
            Layer(
                data: "M10 1c3.866 0 7 1.79 7 4s-3.134 4-7 4-7-1.79-7-4 3.134-4 7-4Zm5.694 8.13c.464-.264.91-.583 1.306-.952V10c0 2.21-3.134 4-7 4s-7-1.79-7-4V8.178c.396.37.842.688 1.306.953C5.838 10.006 7.854 10.5 10 10.5s4.162-.494 5.694-1.37ZM3 13.179V15c0 2.21 3.134 4 7 4s7-1.79 7-4v-1.822c-.396.37-.842.688-1.306.953-1.532.875-3.548 1.369-5.694 1.369s-4.162-.494-5.694-1.37A7.009 7.009 0 0 1 3 13.179Z",
                evenOdd: true
            ),
        ],
        "lock-closed": [
            Layer(
                data: "M10 1a4.5 4.5 0 0 0-4.5 4.5V9H5a2 2 0 0 0-2 2v6a2 2 0 0 0 2 2h10a2 2 0 0 0 2-2v-6a2 2 0 0 0-2-2h-.5V5.5A4.5 4.5 0 0 0 10 1Zm3 8V5.5a3 3 0 1 0-6 0V9h6Z",
                evenOdd: true
            ),
        ],
        "globe-alt": [
            Layer(
                data: "M16.555 5.412a8.028 8.028 0 0 0-3.503-2.81 14.899 14.899 0 0 1 1.663 4.472 8.547 8.547 0 0 0 1.84-1.662ZM13.326 7.825a13.43 13.43 0 0 0-2.413-5.773 8.087 8.087 0 0 0-1.826 0 13.43 13.43 0 0 0-2.413 5.773A8.473 8.473 0 0 0 10 8.5c1.18 0 2.304-.24 3.326-.675ZM6.514 9.376A9.98 9.98 0 0 0 10 10c1.226 0 2.4-.22 3.486-.624a13.54 13.54 0 0 1-.351 3.759A13.54 13.54 0 0 1 10 13.5c-1.079 0-2.128-.127-3.134-.366a13.538 13.538 0 0 1-.352-3.758ZM5.285 7.074a14.9 14.9 0 0 1 1.663-4.471 8.028 8.028 0 0 0-3.503 2.81c.529.638 1.149 1.199 1.84 1.66ZM17.334 6.798a7.973 7.973 0 0 1 .614 4.115 13.47 13.47 0 0 1-3.178 1.72 15.093 15.093 0 0 0 .174-3.939 10.043 10.043 0 0 0 2.39-1.896ZM2.666 6.798a10.042 10.042 0 0 0 2.39 1.896 15.196 15.196 0 0 0 .174 3.94 13.472 13.472 0 0 1-3.178-1.72 7.973 7.973 0 0 1 .615-4.115ZM10 15c.898 0 1.778-.079 2.633-.23a13.473 13.473 0 0 1-1.72 3.178 8.099 8.099 0 0 1-1.826 0 13.47 13.47 0 0 1-1.72-3.178c.855.151 1.735.23 2.633.23ZM14.357 14.357a14.912 14.912 0 0 1-1.305 3.04 8.027 8.027 0 0 0 4.345-4.345c-.953.542-1.971.981-3.04 1.305ZM6.948 17.397a8.027 8.027 0 0 1-4.345-4.345c.953.542 1.971.981 3.04 1.305a14.912 14.912 0 0 0 1.305 3.04Z",
                evenOdd: false
            ),
        ],
        "server": [
            Layer(
                data: "M4.632 3.533A2 2 0 0 1 6.577 2h6.846a2 2 0 0 1 1.945 1.533l1.976 8.234A3.489 3.489 0 0 0 16 11.5H4c-.476 0-.93.095-1.344.267l1.976-8.234Z",
                evenOdd: false
            ),
            Layer(
                data: "M4 13a2 2 0 1 0 0 4h12a2 2 0 1 0 0-4H4Zm11.24 2a.75.75 0 0 1 .75-.75H16a.75.75 0 0 1 .75.75v.01a.75.75 0 0 1-.75.75h-.01a.75.75 0 0 1-.75-.75V15Zm-2.25-.75a.75.75 0 0 0-.75.75v.01c0 .414.336.75.75.75H13a.75.75 0 0 0 .75-.75V15a.75.75 0 0 0-.75-.75h-.01Z",
                evenOdd: true
            ),
        ],
        "computer-desktop": [
            Layer(
                data: "M2 4.25A2.25 2.25 0 0 1 4.25 2h11.5A2.25 2.25 0 0 1 18 4.25v8.5A2.25 2.25 0 0 1 15.75 15h-3.105a3.501 3.501 0 0 0 1.1 1.677A.75.75 0 0 1 13.26 18H6.74a.75.75 0 0 1-.484-1.323A3.501 3.501 0 0 0 7.355 15H4.25A2.25 2.25 0 0 1 2 12.75v-8.5Zm1.5 0a.75.75 0 0 1 .75-.75h11.5a.75.75 0 0 1 .75.75v7.5a.75.75 0 0 1-.75.75H4.25a.75.75 0 0 1-.75-.75v-7.5Z",
                evenOdd: true
            ),
        ],
        "information-circle": [
            Layer(
                data: "M18 10a8 8 0 1 1-16 0 8 8 0 0 1 16 0Zm-7-4a1 1 0 1 1-2 0 1 1 0 0 1 2 0ZM9 9a.75.75 0 0 0 0 1.5h.253a.25.25 0 0 1 .244.304l-.459 2.066A1.75 1.75 0 0 0 10.747 15H11a.75.75 0 0 0 0-1.5h-.253a.25.25 0 0 1-.244-.304l.459-2.066A1.75 1.75 0 0 0 9.253 9H9Z",
                evenOdd: true
            ),
        ],
        "arrow-path": [
            Layer(
                data: "M15.312 11.424a5.5 5.5 0 0 1-9.201 2.466l-.312-.311h2.433a.75.75 0 0 0 0-1.5H3.989a.75.75 0 0 0-.75.75v4.242a.75.75 0 0 0 1.5 0v-2.43l.31.31a7 7 0 0 0 11.712-3.138.75.75 0 0 0-1.449-.39Zm1.23-3.723a.75.75 0 0 0 .219-.53V2.929a.75.75 0 0 0-1.5 0V5.36l-.31-.31A7 7 0 0 0 3.239 8.188a.75.75 0 1 0 1.448.389A5.5 5.5 0 0 1 13.89 6.11l.311.31h-2.432a.75.75 0 0 0 0 1.5h4.243a.75.75 0 0 0 .53-.219Z",
                evenOdd: true
            ),
        ],
        "stop": [
            Layer(
                data: "M5.25 3A2.25 2.25 0 0 0 3 5.25v9.5A2.25 2.25 0 0 0 5.25 17h9.5A2.25 2.25 0 0 0 17 14.75v-9.5A2.25 2.25 0 0 0 14.75 3h-9.5Z",
                evenOdd: false
            ),
        ],
        "play": [
            Layer(
                data: "M6.3 2.84A1.5 1.5 0 0 0 4 4.11v11.78a1.5 1.5 0 0 0 2.3 1.27l9.344-5.891a1.5 1.5 0 0 0 0-2.538L6.3 2.841Z",
                evenOdd: false
            ),
        ],
        "x-circle": [
            Layer(
                data: "M10 18a8 8 0 1 0 0-16 8 8 0 0 0 0 16ZM8.28 7.22a.75.75 0 0 0-1.06 1.06L8.94 10l-1.72 1.72a.75.75 0 1 0 1.06 1.06L10 11.06l1.72 1.72a.75.75 0 1 0 1.06-1.06L11.06 10l1.72-1.72a.75.75 0 0 0-1.06-1.06L10 8.94 8.28 7.22Z",
                evenOdd: true
            ),
        ],
        "magnifying-glass": [
            Layer(
                data: "M9 3.5a5.5 5.5 0 1 0 0 11 5.5 5.5 0 0 0 0-11ZM2 9a7 7 0 1 1 12.452 4.391l3.328 3.329a.75.75 0 1 1-1.06 1.06l-3.329-3.328A7 7 0 0 1 2 9Z",
                evenOdd: true
            ),
        ],
        "check-circle": [
            Layer(
                data: "M10 18a8 8 0 1 0 0-16 8 8 0 0 0 0 16Zm3.857-9.809a.75.75 0 0 0-1.214-.882l-3.483 4.79-1.88-1.88a.75.75 0 1 0-1.06 1.061l2.5 2.5a.75.75 0 0 0 1.137-.089l4-5.5Z",
                evenOdd: true
            ),
        ],
        "document-duplicate": [
            Layer(
                data: "M7 3.5A1.5 1.5 0 0 1 8.5 2h3.879a1.5 1.5 0 0 1 1.06.44l3.122 3.12A1.5 1.5 0 0 1 17 6.622V12.5a1.5 1.5 0 0 1-1.5 1.5h-1v-3.379a3 3 0 0 0-.879-2.121L10.5 5.379A3 3 0 0 0 8.379 4.5H7v-1Z",
                evenOdd: false
            ),
            Layer(
                data: "M4.5 6A1.5 1.5 0 0 0 3 7.5v9A1.5 1.5 0 0 0 4.5 18h7a1.5 1.5 0 0 0 1.5-1.5v-5.879a1.5 1.5 0 0 0-.44-1.06L9.44 6.439A1.5 1.5 0 0 0 8.378 6H4.5Z",
                evenOdd: false
            ),
        ],
        "exclamation-triangle": [
            Layer(
                data: "M8.485 2.495c.673-1.167 2.357-1.167 3.03 0l6.28 10.875c.673 1.167-.17 2.625-1.516 2.625H3.72c-1.347 0-2.189-1.458-1.515-2.625L8.485 2.495ZM10 5a.75.75 0 0 1 .75.75v3.5a.75.75 0 0 1-1.5 0v-3.5A.75.75 0 0 1 10 5Zm0 9a1 1 0 1 0 0-2 1 1 0 0 0 0 2Z",
                evenOdd: true
            ),
        ],
        "exclamation-circle": [
            Layer(
                data: "M18 10a8 8 0 1 1-16 0 8 8 0 0 1 16 0Zm-8-5a.75.75 0 0 1 .75.75v4.5a.75.75 0 0 1-1.5 0v-4.5A.75.75 0 0 1 10 5Zm0 10a1 1 0 1 0 0-2 1 1 0 0 0 0 2Z",
                evenOdd: true
            ),
        ],
        "clock": [
            Layer(
                data: "M10 18a8 8 0 1 0 0-16 8 8 0 0 0 0 16Zm.75-13a.75.75 0 0 0-1.5 0v5c0 .414.336.75.75.75h4a.75.75 0 0 0 0-1.5h-3.25V5Z",
                evenOdd: true
            ),
        ],
        "ellipsis-horizontal": [
            Layer(
                data: "M3 10a1.5 1.5 0 1 1 3 0 1.5 1.5 0 0 1-3 0ZM8.5 10a1.5 1.5 0 1 1 3 0 1.5 1.5 0 0 1-3 0ZM15.5 8.5a1.5 1.5 0 1 0 0 3 1.5 1.5 0 0 0 0-3Z",
                evenOdd: false
            ),
        ],
        "server-stack": [
            Layer(
                data: "M4.464 3.162A2 2 0 0 1 6.28 2h7.44a2 2 0 0 1 1.816 1.162l1.154 2.5c.067.145.115.291.145.438A3.508 3.508 0 0 0 16 6H4c-.288 0-.568.035-.835.1.03-.147.078-.293.145-.438l1.154-2.5Z",
                evenOdd: false
            ),
            Layer(
                data: "M2 9.5a2 2 0 0 1 2-2h12a2 2 0 1 1 0 4H4a2 2 0 0 1-2-2Zm13.24 0a.75.75 0 0 1 .75-.75H16a.75.75 0 0 1 .75.75v.01a.75.75 0 0 1-.75.75h-.01a.75.75 0 0 1-.75-.75V9.5Zm-2.25-.75a.75.75 0 0 0-.75.75v.01c0 .414.336.75.75.75H13a.75.75 0 0 0 .75-.75V9.5a.75.75 0 0 0-.75-.75h-.01ZM2 15a2 2 0 0 1 2-2h12a2 2 0 1 1 0 4H4a2 2 0 0 1-2-2Zm13.24 0a.75.75 0 0 1 .75-.75H16a.75.75 0 0 1 .75.75v.01a.75.75 0 0 1-.75.75h-.01a.75.75 0 0 1-.75-.75V15Zm-2.25-.75a.75.75 0 0 0-.75.75v.01c0 .414.336.75.75.75H13a.75.75 0 0 0 .75-.75V15a.75.75 0 0 0-.75-.75h-.01Z",
                evenOdd: true
            ),
        ],
        "command-line": [
            Layer(
                data: "M3.25 3A2.25 2.25 0 0 0 1 5.25v9.5A2.25 2.25 0 0 0 3.25 17h13.5A2.25 2.25 0 0 0 19 14.75v-9.5A2.25 2.25 0 0 0 16.75 3H3.25Zm.943 8.752a.75.75 0 0 1 .055-1.06L6.128 9l-1.88-1.693a.75.75 0 1 1 1.004-1.114l2.5 2.25a.75.75 0 0 1 0 1.114l-2.5 2.25a.75.75 0 0 1-1.06-.055ZM9.75 10.25a.75.75 0 0 0 0 1.5h2.5a.75.75 0 0 0 0-1.5h-2.5Z",
                evenOdd: true
            ),
        ],
        "wrench-screwdriver": [
            Layer(
                data: "M14.5 10a4.5 4.5 0 0 0 4.284-5.882c-.105-.324-.51-.391-.752-.15L15.34 6.66a.454.454 0 0 1-.493.11 3.01 3.01 0 0 1-1.618-1.616.455.455 0 0 1 .11-.494l2.694-2.692c.24-.241.174-.647-.15-.752a4.5 4.5 0 0 0-5.873 4.575c.055.873-.128 1.808-.8 2.368l-7.23 6.024a2.724 2.724 0 1 0 3.837 3.837l6.024-7.23c.56-.672 1.495-.855 2.368-.8.096.007.193.01.291.01ZM5 16a1 1 0 1 1-2 0 1 1 0 0 1 2 0Z",
                evenOdd: true
            ),
            Layer(
                data: "M14.5 11.5c.173 0 .345-.007.514-.022l3.754 3.754a2.5 2.5 0 0 1-3.536 3.536l-4.41-4.41 2.172-2.607c.052-.063.147-.138.342-.196.202-.06.469-.087.777-.067.128.008.257.012.387.012ZM6 4.586l2.33 2.33a.452.452 0 0 1-.08.09L6.8 8.214 4.586 6H3.309a.5.5 0 0 1-.447-.276l-1.7-3.402a.5.5 0 0 1 .093-.577l.49-.49a.5.5 0 0 1 .577-.094l3.402 1.7A.5.5 0 0 1 6 3.31v1.277Z",
                evenOdd: false
            ),
        ],
        "arrow-down-circle": [
            Layer(
                data: "M10 18a8 8 0 1 0 0-16 8 8 0 0 0 0 16Zm.75-11.25a.75.75 0 0 0-1.5 0v4.59L7.3 9.24a.75.75 0 0 0-1.1 1.02l3.25 3.5a.75.75 0 0 0 1.1 0l3.25-3.5a.75.75 0 1 0-1.1-1.02l-1.95 2.1V6.75Z",
                evenOdd: true
            ),
        ],
    ]

    static func paths(named name: String) -> [Layer]? {
        catalog[name]
    }
}

struct HeroiconPathShape: Shape {
    let pathData: String

    func path(in rect: CGRect) -> Path {
        let parsed = SVGPathParser.parse(pathData)
        let sx = rect.width / 20.0
        let sy = rect.height / 20.0
        var transform = CGAffineTransform(translationX: rect.minX, y: rect.minY)
        transform = transform.scaledBy(x: sx, y: sy)
        return parsed.applying(transform)
    }
}

/// W3C SVG 1.1 path data parser (`M/m`, `L/l`, `H/h`, `V/v`, `C/c`, `S/s`, `Q/q`, `T/t`, `A/a`, `Z/z`).
enum SVGPathParser {
    static func parse(_ data: String) -> Path {
        let bytes = Array(data.utf8)
        var i = 0
        let n = bytes.count
        var path = Path()
        var current = CGPoint.zero
        var subpathStart = CGPoint.zero
        var lastCubicControl: CGPoint?
        var lastQuadControl: CGPoint?
        var command: UInt8 = 0

        func skipSeparators() {
            while i < n {
                let b = bytes[i]
                if b == 0x20 || b == 0x09 || b == 0x0A || b == 0x0D || b == 0x2C {
                    i += 1
                } else {
                    break
                }
            }
        }

        func isLetter(_ b: UInt8) -> Bool {
            (b >= 0x41 && b <= 0x5A) || (b >= 0x61 && b <= 0x7A)
        }

        func hasMoreNumbers() -> Bool {
            skipSeparators()
            guard i < n else { return false }
            let b = bytes[i]
            return (b >= 0x30 && b <= 0x39) || b == 0x2E || b == 0x2B || b == 0x2D
        }

        func readFlag() -> Bool? {
            skipSeparators()
            guard i < n else { return nil }
            let b = bytes[i]
            if b == 0x30 {
                i += 1
                return false
            }
            if b == 0x31 {
                i += 1
                return true
            }
            return nil
        }

        func readNumber() -> CGFloat? {
            skipSeparators()
            guard i < n else { return nil }
            let start = i
            if bytes[i] == 0x2B || bytes[i] == 0x2D { i += 1 }
            var sawDigit = false
            while i < n && bytes[i] >= 0x30 && bytes[i] <= 0x39 {
                sawDigit = true
                i += 1
            }
            if i < n && bytes[i] == 0x2E {
                i += 1
                while i < n && bytes[i] >= 0x30 && bytes[i] <= 0x39 {
                    sawDigit = true
                    i += 1
                }
            }
            if !sawDigit {
                i = start
                return nil
            }
            if i < n && (bytes[i] == 0x65 || bytes[i] == 0x45) {
                let expStart = i
                i += 1
                if i < n && (bytes[i] == 0x2B || bytes[i] == 0x2D) { i += 1 }
                var expDigit = false
                while i < n && bytes[i] >= 0x30 && bytes[i] <= 0x39 {
                    expDigit = true
                    i += 1
                }
                if !expDigit { i = expStart }
            }
            guard let str = String(bytes: bytes[start..<i], encoding: .ascii),
                  let val = Double(str),
                  val.isFinite
            else {
                i = start
                return nil
            }
            return CGFloat(val)
        }

        while true {
            skipSeparators()
            if i >= n { break }
            let iterStart = i
            if isLetter(bytes[i]) {
                command = bytes[i]
                i += 1
            } else if command == 0 {
                break
            }

            switch command {
            case 0x4D, 0x6D: // M, m
                let rel = command == 0x6D
                var first = true
                while hasMoreNumbers() {
                    guard let x = readNumber(), let y = readNumber() else { break }
                    let pt = rel ? CGPoint(x: current.x + x, y: current.y + y) : CGPoint(x: x, y: y)
                    if first {
                        path.move(to: pt)
                        subpathStart = pt
                        first = false
                    } else {
                        path.addLine(to: pt)
                    }
                    current = pt
                    lastCubicControl = nil
                    lastQuadControl = nil
                }
                command = rel ? 0x6C : 0x4C

            case 0x4C, 0x6C: // L, l
                let rel = command == 0x6C
                while hasMoreNumbers() {
                    guard let x = readNumber(), let y = readNumber() else { break }
                    let pt = rel ? CGPoint(x: current.x + x, y: current.y + y) : CGPoint(x: x, y: y)
                    path.addLine(to: pt)
                    current = pt
                    lastCubicControl = nil
                    lastQuadControl = nil
                }

            case 0x48, 0x68: // H, h
                let rel = command == 0x68
                while hasMoreNumbers() {
                    guard let x = readNumber() else { break }
                    let pt = CGPoint(x: rel ? current.x + x : x, y: current.y)
                    path.addLine(to: pt)
                    current = pt
                    lastCubicControl = nil
                    lastQuadControl = nil
                }

            case 0x56, 0x76: // V, v
                let rel = command == 0x76
                while hasMoreNumbers() {
                    guard let y = readNumber() else { break }
                    let pt = CGPoint(x: current.x, y: rel ? current.y + y : y)
                    path.addLine(to: pt)
                    current = pt
                    lastCubicControl = nil
                    lastQuadControl = nil
                }

            case 0x43, 0x63: // C, c
                let rel = command == 0x63
                while hasMoreNumbers() {
                    guard let x1 = readNumber(), let y1 = readNumber(),
                          let x2 = readNumber(), let y2 = readNumber(),
                          let x = readNumber(), let y = readNumber()
                    else { break }
                    let c1 = rel ? CGPoint(x: current.x + x1, y: current.y + y1) : CGPoint(x: x1, y: y1)
                    let c2 = rel ? CGPoint(x: current.x + x2, y: current.y + y2) : CGPoint(x: x2, y: y2)
                    let to = rel ? CGPoint(x: current.x + x, y: current.y + y) : CGPoint(x: x, y: y)
                    path.addCurve(to: to, control1: c1, control2: c2)
                    current = to
                    lastCubicControl = c2
                    lastQuadControl = nil
                }

            case 0x53, 0x73: // S, s
                let rel = command == 0x73
                while hasMoreNumbers() {
                    guard let x2 = readNumber(), let y2 = readNumber(),
                          let x = readNumber(), let y = readNumber()
                    else { break }
                    let c1: CGPoint
                    if let prev = lastCubicControl {
                        c1 = CGPoint(x: 2 * current.x - prev.x, y: 2 * current.y - prev.y)
                    } else {
                        c1 = current
                    }
                    let c2 = rel ? CGPoint(x: current.x + x2, y: current.y + y2) : CGPoint(x: x2, y: y2)
                    let to = rel ? CGPoint(x: current.x + x, y: current.y + y) : CGPoint(x: x, y: y)
                    path.addCurve(to: to, control1: c1, control2: c2)
                    current = to
                    lastCubicControl = c2
                    lastQuadControl = nil
                }

            case 0x51, 0x71: // Q, q
                let rel = command == 0x71
                while hasMoreNumbers() {
                    guard let x1 = readNumber(), let y1 = readNumber(),
                          let x = readNumber(), let y = readNumber()
                    else { break }
                    let c = rel ? CGPoint(x: current.x + x1, y: current.y + y1) : CGPoint(x: x1, y: y1)
                    let to = rel ? CGPoint(x: current.x + x, y: current.y + y) : CGPoint(x: x, y: y)
                    path.addQuadCurve(to: to, control: c)
                    current = to
                    lastQuadControl = c
                    lastCubicControl = nil
                }

            case 0x54, 0x74: // T, t
                let rel = command == 0x74
                while hasMoreNumbers() {
                    guard let x = readNumber(), let y = readNumber() else { break }
                    let c: CGPoint
                    if let prev = lastQuadControl {
                        c = CGPoint(x: 2 * current.x - prev.x, y: 2 * current.y - prev.y)
                    } else {
                        c = current
                    }
                    let to = rel ? CGPoint(x: current.x + x, y: current.y + y) : CGPoint(x: x, y: y)
                    path.addQuadCurve(to: to, control: c)
                    current = to
                    lastQuadControl = c
                    lastCubicControl = nil
                }

            case 0x41, 0x61: // A, a
                let rel = command == 0x61
                while hasMoreNumbers() {
                    guard let rx = readNumber(), let ry = readNumber(),
                          let xAxisRotation = readNumber(),
                          let largeArc = readFlag(), let sweep = readFlag(),
                          let x = readNumber(), let y = readNumber()
                    else { break }
                    let to = rel ? CGPoint(x: current.x + x, y: current.y + y) : CGPoint(x: x, y: y)
                    addSvgArc(
                        to: &path,
                        from: current,
                        toPoint: to,
                        rxIn: rx,
                        ryIn: ry,
                        xAxisRotationDeg: xAxisRotation,
                        largeArc: largeArc,
                        sweep: sweep
                    )
                    current = to
                    lastCubicControl = nil
                    lastQuadControl = nil
                }

            case 0x5A, 0x7A: // Z, z
                path.closeSubpath()
                current = subpathStart
                lastCubicControl = nil
                lastQuadControl = nil
                command = 0

            default:
                return path
            }
            if i == iterStart { break }
        }
        return path
    }

    /// Converts an SVG elliptical arc (W3C SVG 1.1 Appendix F.6.5/F.6.6) to cubic Bezier segments.
    private static func addSvgArc(
        to path: inout Path,
        from p1: CGPoint,
        toPoint p2: CGPoint,
        rxIn: CGFloat,
        ryIn: CGFloat,
        xAxisRotationDeg: CGFloat,
        largeArc: Bool,
        sweep: Bool
    ) {
        guard p1.x.isFinite, p1.y.isFinite, p2.x.isFinite, p2.y.isFinite,
              rxIn.isFinite, ryIn.isFinite, xAxisRotationDeg.isFinite
        else { return }
        if p1 == p2 { return }
        var rx = abs(rxIn)
        var ry = abs(ryIn)
        if rx == 0 || ry == 0 {
            path.addLine(to: p2)
            return
        }

        let phi = xAxisRotationDeg * .pi / 180.0
        let cosPhi = cos(phi)
        let sinPhi = sin(phi)

        let dx2 = (p1.x - p2.x) / 2.0
        let dy2 = (p1.y - p2.y) / 2.0
        let x1p = cosPhi * dx2 + sinPhi * dy2
        let y1p = -sinPhi * dx2 + cosPhi * dy2

        // Ensure radii are large enough (F.6.6.3)
        let lambda = (x1p * x1p) / (rx * rx) + (y1p * y1p) / (ry * ry)
        if lambda > 1.0 {
            let root = sqrt(lambda)
            rx *= root
            ry *= root
        }

        let rx2 = rx * rx
        let ry2 = ry * ry
        let x1p2 = x1p * x1p
        let y1p2 = y1p * y1p

        let num = max(0.0, rx2 * ry2 - rx2 * y1p2 - ry2 * x1p2)
        let den = rx2 * y1p2 + ry2 * x1p2
        let factor = (largeArc == sweep ? -1.0 : 1.0) * (den == 0 ? 0.0 : sqrt(num / den))

        let cxp = factor * (rx * y1p / ry)
        let cyp = factor * (-ry * x1p / rx)

        let cx = cosPhi * cxp - sinPhi * cyp + (p1.x + p2.x) / 2.0
        let cy = sinPhi * cxp + cosPhi * cyp + (p1.y + p2.y) / 2.0

        func angle(_ ux: CGFloat, _ uy: CGFloat, _ vx: CGFloat, _ vy: CGFloat) -> CGFloat {
            let dot = ux * vx + uy * vy
            let len = sqrt((ux * ux + uy * uy) * (vx * vx + vy * vy))
            let ratio = max(-1.0, min(1.0, len == 0 ? 1.0 : dot / len))
            let sign: CGFloat = (ux * vy - uy * vx) < 0 ? -1.0 : 1.0
            return sign * acos(ratio)
        }

        let vx1 = (x1p - cxp) / rx
        let vy1 = (y1p - cyp) / ry
        let vx2 = (-x1p - cxp) / rx
        let vy2 = (-y1p - cyp) / ry

        let theta1 = angle(1, 0, vx1, vy1)
        var dTheta = angle(vx1, vy1, vx2, vy2)
        if !sweep && dTheta > 0 {
            dTheta -= 2.0 * .pi
        } else if sweep && dTheta < 0 {
            dTheta += 2.0 * .pi
        }

        guard rx.isFinite, ry.isFinite, cx.isFinite, cy.isFinite,
              theta1.isFinite, dTheta.isFinite
        else { return }
        let segments = max(1, Int(ceil(abs(dTheta) / (.pi / 2.0))))
        let delta = dTheta / CGFloat(segments)
        let t = (4.0 / 3.0) * tan(delta / 4.0)

        func mapPoint(_ x: CGFloat, _ y: CGFloat) -> CGPoint {
            let ex = rx * x
            let ey = ry * y
            return CGPoint(
                x: cosPhi * ex - sinPhi * ey + cx,
                y: sinPhi * ex + cosPhi * ey + cy
            )
        }

        var a = theta1
        for _ in 0..<segments {
            let a2 = a + delta
            let cosA = cos(a), sinA = sin(a)
            let cosA2 = cos(a2), sinA2 = sin(a2)

            let c1 = mapPoint(cosA - t * sinA, sinA + t * cosA)
            let c2 = mapPoint(cosA2 + t * sinA2, sinA2 - t * cosA2)
            let end = mapPoint(cosA2, sinA2)
            path.addCurve(to: end, control1: c1, control2: c2)
            a = a2
        }
    }
}
