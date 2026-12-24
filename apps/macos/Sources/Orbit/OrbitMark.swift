import AppKit
import SwiftUI

/// The Orbit ring mark (exact path from `docs/logo/favicon.svg`, `viewBox="0 22 100 56"`).
struct OrbitRingShape: Shape {
    func path(in rect: CGRect) -> Path {
        let sx = rect.width / 100.0
        let sy = rect.height / 56.0
        func pt(_ x: CGFloat, _ y: CGFloat) -> CGPoint {
            CGPoint(x: rect.minX + x * sx, y: rect.minY + (y - 22.0) * sy)
        }
        var p = Path()
        // Outer ellipse
        p.move(to: pt(50, 25))
        p.addCurve(to: pt(100, 50), control1: pt(77.6143, 25), control2: pt(100, 36.1929))
        p.addCurve(to: pt(50, 75), control1: pt(99.9996, 63.8069), control2: pt(77.614, 75))
        p.addCurve(to: pt(0, 50), control1: pt(22.386, 75), control2: pt(0.000367, 63.8069))
        p.addCurve(to: pt(50, 25), control1: pt(0, 36.1929), control2: pt(22.3858, 25))
        p.closeSubpath()

        // Inner cutout (counter-clockwise / even-odd)
        p.move(to: pt(49.7764, 32.0107))
        p.addCurve(to: pt(15.7344, 46.9102), control1: pt(32.7857, 32.0108), control2: pt(15.7344, 38.9923))
        p.addCurve(to: pt(49.5654, 61.2461), control1: pt(15.7346, 54.8279), control2: pt(28.3485, 61.2461))
        p.addCurve(to: pt(83.3965, 46.9102), control1: pt(70.7823, 61.2461), control2: pt(83.3962, 54.8279))
        p.addCurve(to: pt(49.7764, 32.0107), control1: pt(83.3965, 38.9923), control2: pt(66.7672, 32.0107))
        p.closeSubpath()
        return p
    }
}

struct OrbitMark: View {
    var width: CGFloat = 17
    var height: CGFloat = 9.5

    var body: some View {
        OrbitRingShape()
            .fill(style: FillStyle(eoFill: true))
            .frame(width: width, height: height)
    }
}

/// The menu bar ring uses a template image unless a colored status badge is visible.
enum OrbitMenuBarImage {
    enum Badge {
        case none
        case warning
        case updating
        case viewing
    }

    @MainActor
    static func render(badge: Badge) -> NSImage {
        let size = NSSize(width: 22, height: 18)
        let img = NSImage(size: size, flipped: true) { _ in
            let ringRect = CGRect(x: 1, y: 3.5, width: 20, height: 11.2)
            let cgPath = OrbitRingShape().path(in: ringRect).cgPath
            if let ctx = NSGraphicsContext.current?.cgContext {
                ctx.addPath(cgPath)
                if badge == .none {
                    NSColor.black.setFill()
                } else {
                    NSColor.labelColor.setFill()
                }
                ctx.fillPath(using: .evenOdd)

                let dotColor: NSColor? = switch badge {
                case .none: nil
                case .warning: .systemOrange
                case .updating: .systemCyan
                case .viewing: .systemRed
                }
                if let dotColor {
                    let dotRect = CGRect(x: 16, y: 1, width: 6, height: 6)
                    dotColor.setFill()
                    ctx.fillEllipse(in: dotRect)
                }
            }
            return true
        }
        // Template image adapts automatically to light/dark menu bars when there is no coloured badge.
        img.isTemplate = (badge == .none)
        return img
    }
}
