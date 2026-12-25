import SwiftUI
import UIKit

/// Minimal inlined design tokens, motion curves, status spinner, notice/card chrome, and
/// Heroicons (20 pt solid) used by the Conn iOS app so `conn/apps/ios` builds cleanly without
/// any external package dependency.
///
/// Heroicons paths are MIT-licensed — Copyright (c) Tailwind Labs, Inc.
enum Kit {
    enum Motion {
        static let fast = Animation.timingCurve(0.23, 1, 0.32, 1, duration: 0.12)
        static let base = Animation.timingCurve(0.23, 1, 0.32, 1, duration: 0.18)
    }

    enum Space {
        static let xxs: CGFloat = 2
        static let xs: CGFloat = 4
        static let s: CGFloat = 8
        static let m: CGFloat = 12
        static let l: CGFloat = 16
    }

    enum Radius {
        static let group: CGFloat = 14
    }

    static let rowInset: CGFloat = 16
    static let labelTextSize: CGFloat = 15

    static func capHeight(_ pointSize: CGFloat) -> CGFloat {
        UIFont.systemFont(ofSize: pointSize).capHeight
    }
}

extension View {
    func kitAppearance() -> some View {
        tint(Color.kitInk)
    }

    func kitCentredOnFirstLine(textSize: CGFloat = Kit.labelTextSize) -> some View {
        alignmentGuide(.firstTextBaseline) { dimensions in
            dimensions[VerticalAlignment.center] + Kit.capHeight(textSize) / 2
        }
    }
}

extension Font {
    static var kitLabel: Font { .system(size: Kit.labelTextSize) }
    static var kitDetail: Font { .system(size: 13) }
    static var kitMono: Font { .system(size: 12, design: .monospaced) }
}

extension Color {
    static var kitSurface: Color { .kitDynamic(light: 0xFFFFFF, dark: 0x2A2A2C) }
    static var kitSeparator: Color { .kitDynamic(light: 0x000000, lightAlpha: 0.08, dark: 0xFFFFFF, darkAlpha: 0.08) }
    static var kitHover: Color { .kitDynamic(light: 0x000000, lightAlpha: 0.045, dark: 0xFFFFFF, darkAlpha: 0.06) }
    static var kitTile: Color { .kitDynamic(light: 0x000000, lightAlpha: 0.055, dark: 0xFFFFFF, darkAlpha: 0.08) }
    static var kitInk: Color { .kitDynamic(light: 0x1D1D1F, dark: 0xECECEE) }
    static var kitOnInk: Color { .kitDynamic(light: 0xFFFFFF, dark: 0x1D1D1F) }
    static var kitErrorText: Color { .kitDynamic(light: 0xC4271C, dark: 0xFF6B61) }
    static var kitWarningIcon: Color { .kitDynamic(light: 0xF2A900, dark: 0xFFD60A) }

    static func kitDynamic(light: UInt32, lightAlpha: Double = 1, dark: UInt32, darkAlpha: Double = 1) -> Color {
        Color(uiColor: UIColor { traits in
            let isDark = traits.userInterfaceStyle == .dark
            let hex = isDark ? dark : light
            return UIColor(
                red: CGFloat((hex >> 16) & 0xFF) / 255,
                green: CGFloat((hex >> 8) & 0xFF) / 255,
                blue: CGFloat(hex & 0xFF) / 255,
                alpha: isDark ? darkAlpha : lightAlpha
            )
        })
    }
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

private struct KitTurningArc: UIViewRepresentable {
    let width: CGFloat
    let color: CGColor
    let turning: Bool

    func makeUIView(context: Context) -> KitArcView { KitArcView() }

    func updateUIView(_ view: KitArcView, context: Context) {
        view.arc.lineWidth = width
        view.arc.strokeColor = color
        view.turning = turning
    }
}

private final class KitArcView: UIView {
    let arc = CAShapeLayer()
    var turning = true { didSet { turn() } }
    /// The arc rests while the app is not in front.
    private var active = UIApplication.shared.applicationState == .active

    init() {
        super.init(frame: .zero)
        // Selector observers end with the view; no removal is needed.
        let center = NotificationCenter.default
        center.addObserver(self, selector: #selector(becameActive), name: UIApplication.didBecomeActiveNotification, object: nil)
        center.addObserver(self, selector: #selector(resignedActive), name: UIApplication.willResignActiveNotification, object: nil)
        isOpaque = false
        backgroundColor = .clear
        arc.fillColor = nil
        arc.lineCap = .round
        arc.strokeEnd = 0.28
        layer.addSublayer(arc)
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) { fatalError("init(coder:) is not used") }

    override func layoutSubviews() {
        super.layoutSubviews()
        CATransaction.begin()
        CATransaction.setDisableActions(true)
        arc.frame = bounds
        let inset = arc.lineWidth / 2
        arc.path = CGPath(ellipseIn: bounds.insetBy(dx: inset, dy: inset), transform: nil)
        CATransaction.commit()
    }

    override func didMoveToWindow() {
        super.didMoveToWindow()
        turn()
    }

    @objc private func becameActive() {
        active = true
        turn()
    }

    @objc private func resignedActive() {
        active = false
        turn()
    }

    private func turn() {
        let key = "kitTurn"
        guard turning && active && window != nil else {
            arc.removeAnimation(forKey: key)
            return
        }
        guard arc.animation(forKey: key) == nil else { return }
        let anim = CABasicAnimation(keyPath: "transform.rotation.z")
        anim.fromValue = 0
        anim.toValue = 2 * CGFloat.pi
        anim.duration = 0.9
        anim.repeatCount = .infinity
        anim.isRemovedOnCompletion = false
        // 30 frames a second turn a small arc smoothly at half the compositor's work.
        anim.preferredFrameRateRange = CAFrameRateRange(minimum: 24, maximum: 30, preferred: 30)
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

// MARK: - Badge, Collapsible Card & Notice

struct KitBadge: View {
    let text: String

    init(_ text: String) {
        self.text = text
    }

    var body: some View {
        Text(text)
            .font(.kitDetail)
            .foregroundStyle(.secondary)
            .padding(.horizontal, Kit.Space.s)
            .padding(.vertical, Kit.Space.xxs)
            .background(Color.kitTile, in: Capsule())
    }
}

struct KitCollapsibleCard<Leading: View, Trailing: View, Content: View>: View {
    let title: String
    let expandable: Bool
    let leading: Leading
    let trailing: Trailing
    let content: Content

    @State private var expanded = false

    init(
        _ title: String,
        expandable: Bool = true,
        @ViewBuilder leading: () -> Leading,
        @ViewBuilder trailing: () -> Trailing,
        @ViewBuilder content: () -> Content
    ) {
        self.title = title
        self.expandable = expandable
        self.leading = leading()
        self.trailing = trailing()
        self.content = content()
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            header
            if expanded && expandable {
                Rectangle()
                    .fill(Color.kitSeparator)
                    .frame(height: 0.5)
                content
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .padding(.horizontal, Kit.rowInset)
                    .padding(.vertical, Kit.Space.m)
            }
        }
        .background(Color.kitSurface, in: RoundedRectangle(cornerRadius: Kit.Radius.group, style: .continuous))
        .overlay(
            RoundedRectangle(cornerRadius: Kit.Radius.group, style: .continuous)
                .strokeBorder(Color.kitSeparator, lineWidth: 0.5)
        )
    }

    @ViewBuilder
    private var header: some View {
        let row = HStack(alignment: .firstTextBaseline, spacing: Kit.Space.s) {
            leading
                .kitCentredOnFirstLine()
            Text(title)
                .font(.kitLabel)
                .foregroundStyle(.primary)
                .multilineTextAlignment(.leading)
                .frame(maxWidth: .infinity, alignment: .leading)
            trailing
            if expandable {
                KitIconImage(.chevronRight, size: 13)
                    .foregroundStyle(.tertiary)
                    .rotationEffect(.degrees(expanded ? 90 : 0))
                    .kitCentredOnFirstLine()
            }
        }
        .padding(.horizontal, Kit.rowInset)
        .padding(.vertical, Kit.Space.m)
        .contentShape(Rectangle())

        if expandable {
            Button {
                withAnimation(Kit.Motion.fast) {
                    expanded.toggle()
                }
            } label: {
                row
            }
            .buttonStyle(.plain)
        } else {
            row
        }
    }
}

struct KitTrailingDetail: View {
    let text: String?

    var body: some View {
        if let text, !text.isEmpty {
            Text(text)
                .font(.kitDetail)
                .foregroundStyle(.secondary)
        }
    }
}

extension KitCollapsibleCard where Leading == KitStatusIcon, Trailing == KitTrailingDetail {
    init(
        _ title: String,
        status: KitStatusIcon.Status,
        statusLabel: String? = nil,
        trailingText: String? = nil,
        expandable: Bool = true,
        @ViewBuilder content: () -> Content
    ) {
        self.init(
            title,
            expandable: expandable,
            leading: { KitStatusIcon(status, size: 15, label: statusLabel) },
            trailing: { KitTrailingDetail(text: trailingText) },
            content: content
        )
    }
}

struct KitNotice: View {
    enum Tone: Sendable { case info, warning, error }

    let message: String
    let icon: KitIcon
    let tone: Tone

    init(_ message: String, icon: KitIcon = .alert, tone: Tone = .error) {
        self.message = message
        self.icon = icon
        self.tone = tone
    }

    var body: some View {
        HStack(alignment: .firstTextBaseline, spacing: Kit.Space.s) {
            KitIconImage(icon, size: 15)
                .foregroundStyle(iconColor)
                .kitCentredOnFirstLine(textSize: 13)
            Text(message)
                .font(.kitDetail)
                .foregroundStyle(textColor)
                .multilineTextAlignment(.leading)
                .frame(maxWidth: .infinity, alignment: .leading)
        }
        .padding(.horizontal, Kit.rowInset)
        .padding(.vertical, Kit.Space.m)
        .background(Color.kitSurface, in: RoundedRectangle(cornerRadius: Kit.Radius.group, style: .continuous))
        .overlay(
            RoundedRectangle(cornerRadius: Kit.Radius.group, style: .continuous)
                .strokeBorder(Color.kitSeparator, lineWidth: 0.5)
        )
    }

    private var iconColor: Color {
        switch tone {
        case .info: .secondary
        case .warning: .kitWarningIcon
        case .error: .kitErrorText
        }
    }

    private var textColor: Color {
        switch tone {
        case .info: .secondary
        case .warning: .primary
        case .error: .kitErrorText
        }
    }
}

// MARK: - Heroicons (20×20 mini solid vector glyphs)

enum KitIcon: String, CaseIterable, Sendable {
    case chevronRight
    case done
    case alert
    case warning
    case clear
    case clock

    var heroicon: String {
        switch self {
        case .chevronRight: "chevron-right"
        case .done: "check-circle"
        case .alert: "exclamation-circle"
        case .warning: "exclamation-triangle"
        case .clear: "x-circle"
        case .clock: "clock"
        }
    }
}

struct KitIconImage: View {
    private let heroName: String
    private let size: CGFloat

    init(_ icon: KitIcon, size: CGFloat) {
        self.heroName = icon.heroicon
        self.size = size
    }

    var body: some View {
        let layers = HeroiconGlyphs.paths(named: heroName) ?? []
        ZStack {
            ForEach(Array(layers.enumerated()), id: \.offset) { _, layer in
                HeroiconPathShape(pathData: layer.data)
                    .fill(style: FillStyle(eoFill: layer.evenOdd))
            }
        }
        .frame(width: size * 1.2, height: size * 1.2)
    }
}

enum HeroiconGlyphs {
    struct Layer: Sendable {
        let data: String
        let evenOdd: Bool
    }

    static let catalog: [String: [Layer]] = [
        "chevron-right": [
            Layer(
                data: "M8.22 5.22a.75.75 0 0 1 1.06 0l4.25 4.25a.75.75 0 0 1 0 1.06l-4.25 4.25a.75.75 0 0 1-1.06-1.06L11.94 10 8.22 6.28a.75.75 0 0 1 0-1.06Z",
                evenOdd: true
            ),
        ],
        "check-circle": [
            Layer(
                data: "M10 18a8 8 0 1 0 0-16 8 8 0 0 0 0 16Zm3.857-9.809a.75.75 0 0 0-1.214-.882l-3.483 4.79-1.88-1.88a.75.75 0 1 0-1.06 1.061l2.5 2.5a.75.75 0 0 0 1.137-.089l4-5.5Z",
                evenOdd: true
            ),
        ],
        "exclamation-circle": [
            Layer(
                data: "M18 10a8 8 0 1 1-16 0 8 8 0 0 1 16 0Zm-8-5a.75.75 0 0 1 .75.75v4.5a.75.75 0 0 1-1.5 0v-4.5A.75.75 0 0 1 10 5Zm0 10a1 1 0 1 0 0-2 1 1 0 0 0 0 2Z",
                evenOdd: true
            ),
        ],
        "exclamation-triangle": [
            Layer(
                data: "M8.485 2.495c.673-1.167 2.357-1.167 3.03 0l6.28 10.875c.673 1.167-.17 2.625-1.516 2.625H3.72c-1.347 0-2.189-1.458-1.515-2.625L8.485 2.495ZM10 5a.75.75 0 0 1 .75.75v3.5a.75.75 0 0 1-1.5 0v-3.5A.75.75 0 0 1 10 5Zm0 9a1 1 0 1 0 0-2 1 1 0 0 0 0 2Z",
                evenOdd: true
            ),
        ],
        "x-circle": [
            Layer(
                data: "M10 18a8 8 0 1 0 0-16 8 8 0 0 0 0 16ZM8.28 7.22a.75.75 0 0 0-1.06 1.06L8.94 10l-1.72 1.72a.75.75 0 1 0 1.06 1.06L10 11.06l1.72 1.72a.75.75 0 1 0 1.06-1.06L11.06 10l1.72-1.72a.75.75 0 0 0-1.06-1.06L10 8.94 8.28 7.22Z",
                evenOdd: true
            ),
        ],
        "clock": [
            Layer(
                data: "M10 18a8 8 0 1 0 0-16 8 8 0 0 0 0 16Zm.75-13a.75.75 0 0 0-1.5 0v5c0 .414.336.75.75.75h4a.75.75 0 0 0 0-1.5h-3.25V5Z",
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
