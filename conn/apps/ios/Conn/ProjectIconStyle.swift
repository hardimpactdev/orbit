import Foundation

// What a Project's icon slot draws, without the generated bindings, so
// `scripts/project_identity_check` builds it with the host Swift compiler alone.
// `ProjectIdentity.swift` fills it from the shared `FfiOrbitProjectIconFace` (conn-ffi): the
// monogram text and its color are always Rust's (`conn_orbit::project_icon_face`), never derived here.

/// The 18 Project icon colors, in `FfiOrbitProjectIconColor` order.
enum ProjectIconTone: Int, CaseIterable, Hashable, Sendable {
    case gray, red, orange, amber, yellow, lime, green, emerald, teal, cyan, sky, blue, indigo, violet,
         purple, fuchsia, pink, rose

    private static let dark: [UInt32] = [
        0x9ca3af, 0xf87171, 0xfb923c, 0xfbbf24, 0xfacc15, 0xa3e635,
        0x4ade80, 0x34d399, 0x2dd4bf, 0x22d3ee, 0x38bdf8, 0x60a5fa,
        0x818cf8, 0xa78bfa, 0xc084fc, 0xe879f9, 0xf472b6, 0xfb7185,
    ]
    private static let light: [UInt32] = [
        0x4b5563, 0xdc2626, 0xea580c, 0xd97706, 0xca8a04, 0x65a30d,
        0x16a34a, 0x059669, 0x0d9488, 0x0891b2, 0x0284c7, 0x2563eb,
        0x4f46e5, 0x7c3aed, 0x9333ea, 0xc026d3, 0xdb2777, 0xe11d48,
    ]

    /// The tone as `0xRRGGBB`: Tailwind 400 on dark themes, 600 on light ones.
    func hexColor(dark isDark: Bool) -> UInt32 {
        (isDark ? Self.dark : Self.light)[rawValue]
    }
}

/// One Project icon face, as drawn.
enum ProjectIconGlyph: Hashable, Sendable {
    /// No Project (General): the chat bubble.
    case none
    /// A Hub Lucide icon, already mapped to a Conn/SF symbol name (`ProjectIconStyle.symbol`).
    case symbol(String, ProjectIconTone)
    case emoji(String)
    case monogram(String, ProjectIconTone)
}

enum ProjectIconStyle {
    /// The Conn/SF symbol for a Hub Lucide icon name. Mirrors Desktop's
    /// `conn_ui::icons::project_lucide_concept`, folder for any name it does not know.
    static func symbol(lucide name: String) -> String {
        switch name.lowercased() {
        case "lightbulb", "idea": "lightbulb"
        case "code", "code-2": "chevron.left.forwardslash.chevron.right"
        case "terminal": "terminal"
        case "rocket": "paperplane"
        case "server": "server.rack"
        case "database": "internaldrive"
        case "smartphone": "smartphone"
        case "globe": "globe"
        case "book", "book-open": "book"
        case "flask-conical", "flask": "flask"
        case "palette": "paintbrush"
        case "users": "person.2"
        case "building": "building.2"
        case "house", "home": "house"
        case "star": "star"
        case "heart": "heart"
        case "zap": "bolt"
        case "coffee": "cup.and.saucer"
        case "briefcase": "briefcase"
        default: "folder"
        }
    }

    /// The name a thread's Project shows: the first non-blank candidate, in the order given
    /// (Hub label, then Station's Orbit slug, then the Conn project's title).
    static func label(_ candidates: String?...) -> String? {
        for candidate in candidates {
            if let candidate, !candidate.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
                return candidate
            }
        }
        return nil
    }
}

/// Station's placeholder titles for "no project", which show as General.
func isScratchProjectTitle(_ title: String?) -> Bool {
    guard let t = title?.trimmingCharacters(in: .whitespacesAndNewlines).lowercased() else { return true }
    return t.isEmpty || t == "no project" || t == "general" || t == "scratch"
}
