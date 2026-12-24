import AppKit
import SwiftUI

/// Exact text & semantic colors matching `tools/design-labs/lab-macos/src/index.css` and `DesignKit`.
extension Color {
    static var orbitPrimary: Color {
        .kitDynamic(light: 0x000000, lightAlpha: 0.85, dark: 0xFFFFFF, darkAlpha: 0.88)
    }
    static var orbitSecondary: Color {
        .kitDynamic(light: 0x000000, lightAlpha: 0.50, dark: 0xFFFFFF, darkAlpha: 0.55)
    }
    static var orbitTertiary: Color {
        .kitDynamic(light: 0x000000, lightAlpha: 0.26, dark: 0xFFFFFF, darkAlpha: 0.28)
    }
    static var orbitMeter: Color {
        .kitDynamic(light: 0x32ADE6, dark: 0x64D2FF)
    }
    static var orbitSuccess: Color {
        .kitDynamic(light: 0x28CD41, dark: 0x30D158)
    }
    static var orbitWarning: Color {
        .kitDynamic(light: 0xF2A900, dark: 0xFFD60A)
    }
}

/// 26 × 26 neutral icon tile matching `Tile` in `lab-macos/src/components/flyout/kit.tsx`.
struct OrbitTile: View {
    enum Source {
        case kit(KitIcon)
        case hero(String)
        case orbit
    }

    let source: Source
    var color: Color = .orbitSecondary
    var size: CGFloat = 12

    var body: some View {
        ZStack {
            RoundedRectangle(cornerRadius: 6, style: .continuous)
                .fill(Color.kitTile)
                .frame(width: 26, height: 26)
            switch source {
            case .kit(let icon):
                KitIconImage(icon, size: size)
                    .foregroundStyle(color)
            case .hero(let name):
                KitIconImage(named: name, size: size)
                    .foregroundStyle(color)
            case .orbit:
                OrbitMark(width: 15, height: 8.4)
                    .foregroundStyle(color)
            }
        }
    }
}

/// 26 × 26 brand-colored icon tile for known daemons/processes (matching `icons.tsx`).
struct BrandProcessTile: View {
    let name: String

    var body: some View {
        let lower = name.lowercased()
        if lower == "orbit-agent" {
            gradientTile(from: 0x3A3A40, to: 0x17171B) {
                OrbitMark(width: 15, height: 8.4).foregroundStyle(.white)
            }
        } else if lower.hasPrefix("postgresql") || lower.hasPrefix("postgres") {
            gradientTile(from: 0x4A82B8, to: 0x2F6191) {
                KitIconImage(.database, size: 12).foregroundStyle(.white)
            }
        } else if lower.hasPrefix("redis") {
            gradientTile(from: 0xEC4B3F, to: 0xC62A20) {
                KitIconImage(named: "server-stack", size: 12).foregroundStyle(.white)
            }
        } else if lower.hasPrefix("php") {
            gradientTile(from: 0x8C90C8, to: 0x6267A6) {
                Text("php")
                    .font(.system(size: 9, weight: .bold))
                    .italic()
                    .foregroundStyle(.white)
            }
        } else if lower.hasPrefix("caddy") {
            gradientTile(from: 0x2FB36C, to: 0x1A8A4D) {
                KitIconImage(.lock, size: 12).foregroundStyle(.white)
            }
        } else if lower.hasPrefix("tailscale") {
            gradientTile(from: 0x2D2D2D, to: 0x141414) {
                KitIconImage(.globe, size: 12).foregroundStyle(.white)
            }
        } else {
            OrbitTile(source: .kit(.server))
        }
    }

    private func gradientTile<Content: View>(from: UInt32, to: UInt32, @ViewBuilder content: () -> Content) -> some View {
        ZStack {
            RoundedRectangle(cornerRadius: 6, style: .continuous)
                .fill(
                    LinearGradient(
                        colors: [rgb(from), rgb(to)],
                        startPoint: .top,
                        endPoint: .bottom
                    )
                )
                .overlay(
                    RoundedRectangle(cornerRadius: 6, style: .continuous)
                        .strokeBorder(Color.white.opacity(0.14), lineWidth: 0.5)
                )
                .frame(width: 26, height: 26)
            content()
        }
    }

    private func rgb(_ hex: UInt32) -> Color {
        Color(
            red: Double((hex >> 16) & 0xFF) / 255,
            green: Double((hex >> 8) & 0xFF) / 255,
            blue: Double(hex & 0xFF) / 255
        )
    }
}

/// Resolves real macOS `.app` icons for Homebrew casks, Mac App Store apps and Orbit's own apps from `/Applications`, falling back to a neutral tile.
struct ToolIconTile: View {
    let name: String
    let kind: String
    /// False while no version is installed: a missing icon is remembered, so it is looked up only once the app is there.
    var installed = true

    @MainActor private static var iconCache: [String: NSImage?] = [:]

    var body: some View {
        if name == "orbit-agent" {
            BrandProcessTile(name: "orbit-agent")
        } else if installed, ["cask", "mas", "orbit"].contains(kind), let img = Self.lookupAppIcon(appName: name) {
            Image(nsImage: img)
                .resizable()
                .interpolation(.high)
                .scaledToFit()
                .scaleEffect(1.16)
                .frame(width: 26, height: 26)
        } else {
            OrbitTile(source: .hero("command-line"))
        }
    }

    @MainActor
    private static func lookupAppIcon(appName: String) -> NSImage? {
        if let cached = iconCache[appName] { return cached }
        let normalized = appName
            .lowercased()
            .replacingOccurrences(of: " ", with: "")
            .replacingOccurrences(of: "-", with: "")
        let fm = FileManager.default
        var found: NSImage?
        var exact = false
        for dir in ["/Applications", NSHomeDirectory() + "/Applications"] where !exact {
            guard let items = try? fm.contentsOfDirectory(atPath: dir) else { continue }
            for item in items where item.hasSuffix(".app") {
                let stem = String(item.dropLast(4))
                    .lowercased()
                    .replacingOccurrences(of: " ", with: "")
                    .replacingOccurrences(of: "-", with: "")
                // The exact name wins: "Orbit" must not take the icon of "Orbit Remote Control".
                exact = stem == normalized
                if exact || (found == nil && stem.hasPrefix(normalized)) {
                    found = NSWorkspace.shared.icon(forFile: "\(dir)/\(item)")
                }
                if exact { break }
            }
        }
        iconCache[appName] = found
        return found
    }
}

/// 28 × 28 circular trailing icon button matching `IconButton` in `kit.tsx`.
struct OrbitIconButton: View {
    enum Icon {
        case kit(KitIcon)
        case hero(String)
    }

    let icon: Icon
    let help: String
    var color: Color = .orbitSecondary
    var disabled: Bool = false
    let action: () -> Void
    @State private var hovering = false

    var body: some View {
        Button(action: action) {
            Group {
                switch icon {
                case .kit(let k): KitIconImage(k, size: 13)
                case .hero(let name): KitIconImage(named: name, size: 13)
                }
            }
            .foregroundStyle(hovering ? Color.orbitPrimary : color)
            .frame(width: 28, height: 28)
            .background(hovering ? Color.kitHover : .clear, in: Circle())
            .contentShape(Circle())
        }
        .buttonStyle(.plain)
        .disabled(disabled)
        .opacity(disabled ? 0.35 : 1)
        .onHover { hovering = $0 }
        .help(help)
    }
}
