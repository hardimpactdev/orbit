import SwiftUI

/// The Project a thread, task or picker row shows: its name and its icon face, both resolved by
/// the shared core. A thread's come from its `FfiThreadSummary` (the session's confirmed Hub
/// Project identity where it covers the thread, else Station's filing); a bare title's from
/// `orbitProjectIconFace`, the same rule Desktop's `render_project_monogram` uses.
struct ProjectIdentity: Hashable, Sendable {
    let label: String?
    let icon: ProjectIconGlyph

    static let general = ProjectIdentity(label: nil, icon: .none)

    /// A thread row's Project: the Hub label and icon when the summary carries them, else the
    /// Conn project's title and its shared monogram.
    static func thread(_ thread: FfiThreadSummary, project: FfiProject?) -> ProjectIdentity {
        let label = ProjectIconStyle.label(thread.orbitProjectLabel, thread.orbitProjectSlug, project?.title)
        if let face = thread.orbitProjectIcon {
            return ProjectIdentity(label: label, icon: ProjectIconGlyph(face))
        }
        return title(label)
    }

    /// A Hub Project known by its name and slug, without its icon (a task's Project): the shared
    /// fallback face of its name, else its slug.
    static func hub(name: String, slug: String) -> ProjectIdentity {
        guard let label = ProjectIconStyle.label(name, slug) else { return .general }
        return ProjectIdentity(label: label, icon: ProjectIconGlyph(orbitProjectIconFace(name: name, slug: slug, icon: nil)))
    }

    /// A Project known only by a title (a Station project, a pull request's Project): the shared
    /// monogram of that title, or General when it is blank.
    static func title(_ title: String?) -> ProjectIdentity {
        guard let label = ProjectIconStyle.label(title) else { return .general }
        return ProjectIdentity(label: label, icon: ProjectIconGlyph(orbitProjectIconFace(name: label, slug: "", icon: nil)))
    }
}

extension ProjectIconTone {
    init(_ color: FfiOrbitProjectIconColor) {
        self = switch color {
        case .gray: .gray
        case .red: .red
        case .orange: .orange
        case .amber: .amber
        case .yellow: .yellow
        case .lime: .lime
        case .green: .green
        case .emerald: .emerald
        case .teal: .teal
        case .cyan: .cyan
        case .sky: .sky
        case .blue: .blue
        case .indigo: .indigo
        case .violet: .violet
        case .purple: .purple
        case .fuchsia: .fuchsia
        case .pink: .pink
        case .rose: .rose
        }
    }

    func color(dark: Bool) -> Color {
        let hex = hexColor(dark: dark)
        return Color(
            .sRGB,
            red: Double((hex >> 16) & 0xFF) / 255.0,
            green: Double((hex >> 8) & 0xFF) / 255.0,
            blue: Double(hex & 0xFF) / 255.0,
            opacity: 1.0
        )
    }
}

extension ProjectIconGlyph {
    init(_ face: FfiOrbitProjectIconFace) {
        self = switch face {
        case let .lucide(name, color): .symbol(ProjectIconStyle.symbol(lucide: name), ProjectIconTone(color))
        case let .emoji(emoji): .emoji(emoji)
        case let .monogram(text, color): .monogram(text, ProjectIconTone(color))
        }
    }
}

// MARK: - ProjectFaviconView (ProjectFavicon.tsx; Desktop `render_icon_face`)

/// A Project's icon: a Hub Lucide icon in its color, a Hub emoji, or a monogram tile.
struct ProjectFaviconView: View {
    let identity: ProjectIdentity
    let size: CGFloat
    @Environment(\.connTheme) private var theme
    @Environment(\.colorScheme) private var colorScheme

    var body: some View {
        switch identity.icon {
        case .none:
            ConnIcon("text.bubble")
                .font(.system(size: size * 0.85))
                .foregroundStyle(theme.mutedForeground)
                .frame(width: size, height: size)
        case let .symbol(name, tone):
            ConnIcon(name)
                .font(.system(size: size * 0.8))
                .foregroundStyle(tone.color(dark: colorScheme == .dark))
                .frame(width: size, height: size)
        case let .emoji(emoji):
            Text(emoji)
                .font(.system(size: max(size * 0.8, 10)))
                .lineLimit(1)
                .minimumScaleFactor(0.5)
                .frame(width: size, height: size)
        case let .monogram(text, tone):
            let accent = tone.color(dark: colorScheme == .dark)
            ZStack {
                RoundedRectangle(cornerRadius: size * 0.25, style: .continuous)
                    .fill(accent.opacity(0.16))
                Text(text)
                    .font(.system(size: size * 0.515, weight: .bold, design: .monospaced))
                    .foregroundStyle(accent)
                    .lineLimit(1)
            }
            .frame(width: size, height: size)
        }
    }
}

// MARK: - Hub Project icon edits (ProjectIconEditor.swift)

extension FfiOrbitProjectIconColor {
    init(_ tone: ProjectIconTone) {
        self = switch tone {
        case .gray: .gray
        case .red: .red
        case .orange: .orange
        case .amber: .amber
        case .yellow: .yellow
        case .lime: .lime
        case .green: .green
        case .emerald: .emerald
        case .teal: .teal
        case .cyan: .cyan
        case .sky: .sky
        case .blue: .blue
        case .indigo: .indigo
        case .violet: .violet
        case .purple: .purple
        case .fuchsia: .fuchsia
        case .pink: .pink
        case .rose: .rose
        }
    }
}

extension ProjectIconChoice {
    init(_ icon: FfiOrbitProjectIcon) {
        self = switch icon {
        case let .lucide(name, color): .lucide(name: name, tone: ProjectIconTone(color))
        case let .emoji(emoji): .emoji(emoji)
        case let .monogram(text, color): .monogram(text, tone: ProjectIconTone(color))
        }
    }

    /// The icon as conn-ffi writes it.
    var ffi: FfiOrbitProjectIcon {
        switch self {
        case let .lucide(name, tone): .lucide(name: name, color: FfiOrbitProjectIconColor(tone))
        case let .emoji(emoji): .emoji(emoji: emoji)
        case let .monogram(text, tone): .monogram(text: text, color: FfiOrbitProjectIconColor(tone))
        }
    }
}

extension ProjectIconTarget {
    init(_ project: FfiOrbitSyncProject) {
        self.init(
            slug: project.slug, name: project.name, icon: project.icon.map(ProjectIconChoice.init),
            revision: project.iconRevision)
    }

    /// The face the Project falls back to with no icon: the shared monogram of its name.
    var defaultIdentity: ProjectIdentity {
        ProjectIdentity(
            label: ProjectIconStyle.label(name, slug),
            icon: ProjectIconGlyph(orbitProjectIconFace(name: name, slug: slug, icon: nil)))
    }

    /// How the editor's draft looks once saved, by the shared rules.
    func identity(_ icon: ProjectIconChoice?) -> ProjectIdentity {
        ProjectIdentity(
            label: ProjectIconStyle.label(name, slug),
            icon: ProjectIconGlyph(orbitProjectIconFace(name: name, slug: slug, icon: icon?.ffi)))
    }
}

extension ProjectIconEditorModel {
    /// An editor for `target` whose draft starts from the tone and letters the shared rules give
    /// the Project's name, so a first edit starts from its default face.
    convenience init(_ target: ProjectIconTarget, writer: any ProjectIconWriting) {
        var tone = ProjectIconTone.blue
        var letters = ""
        if case let .monogram(text, color) = orbitProjectIconFace(name: target.name, slug: target.slug, icon: nil) {
            tone = ProjectIconTone(color)
            letters = text
        }
        self.init(target, writer: writer, fallbackTone: tone, fallbackMonogram: letters)
    }
}
