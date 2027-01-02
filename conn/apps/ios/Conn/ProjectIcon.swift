import SwiftUI

/// An Orbit Project's icon in a round slot: its Lucide icon, emoji or monogram, by the shared
/// rules in `conn-orbit`. Without a Project it shows a plain thread glyph, never a made-up one.
struct ProjectIcon: View {
    let face: FfiOrbitProjectIconFace?
    let size: CGFloat
    @Environment(\.connTheme) private var theme

    var body: some View {
        let accent = accent
        ZStack {
            Circle().fill(accent.opacity(0.14))
            switch face {
            case let .lucide(name, _):
                Image("project-" + Self.glyph(name))
                    .resizable()
                    .renderingMode(.template)
                    .frame(width: size * 0.56, height: size * 0.56)
            case let .emoji(emoji):
                Text(emoji).font(.system(size: size * 0.56))
            case let .monogram(text, _):
                Text(text).font(.system(size: size * 0.4, weight: .bold, design: .monospaced))
            case nil:
                ThreadGlyph(name: "thread", size: size * 0.56)
            }
        }
        .foregroundStyle(accent)
        .frame(width: size, height: size)
        .accessibilityHidden(true)
    }

    private var accent: Color {
        switch face {
        case let .lucide(_, color), let .monogram(_, color): theme.projectColor(color)
        case .emoji, nil: theme.mutedForeground
        }
    }

    /// Desktop's `project_lucide_concept`: the glyph a Lucide name draws with.
    static func glyph(_ lucide: String) -> String {
        switch lucide.lowercased() {
        case "lightbulb", "idea": "idea"
        case "code", "code-2": "code"
        case "terminal": "terminal"
        case "rocket": "rocket"
        case "server": "server"
        case "database": "database"
        case "smartphone": "phone"
        case "globe": "globe"
        case "book", "book-open": "book"
        case "flask-conical", "flask": "tests"
        case "palette": "theme"
        case "users": "users"
        case "building": "building"
        case "house", "home": "home"
        case "star": "star"
        case "heart": "heart"
        case "zap": "fast"
        case "coffee": "coffee"
        case "briefcase": "briefcase"
        case "folder-code": "folder-code"
        case "folder-git", "folder-git-2": "folder-git"
        default: "folder"
        }
    }
}

extension ConnTheme {
    /// Desktop's `project_icon_color`: theme colours and sRGB mixes between them.
    func projectColor(_ color: FfiOrbitProjectIconColor) -> Color {
        func mix(_ first: FfiColor, _ share: Double, _ second: FfiColor) -> Color {
            Color(ffi: first).mix(with: Color(ffi: second), by: 1 - share, in: .device)
        }
        let (red, blue, green) = (tokens.destructive, tokens.infoForeground, tokens.successForeground)
        return switch color {
        case .gray: Color(ffi: tokens.sidebarMutedForeground)
        case .red: Color(ffi: red)
        case .rose: mix(red, 0.78, tokens.foreground)
        case .pink: mix(red, 0.70, blue)
        case .orange: mix(tokens.warning, 0.65, red)
        case .amber: Color(ffi: tokens.warning)
        case .yellow: Color(ffi: tokens.warningForeground)
        case .lime: mix(green, 0.60, tokens.warningForeground)
        case .green, .emerald: Color(ffi: green)
        case .teal: mix(green, 0.55, blue)
        case .cyan: mix(blue, 0.65, green)
        case .sky, .blue: Color(ffi: blue)
        case .indigo: mix(blue, 0.72, red)
        case .violet, .purple: mix(blue, 0.52, red)
        case .fuchsia: mix(red, 0.60, blue)
        }
    }
}
