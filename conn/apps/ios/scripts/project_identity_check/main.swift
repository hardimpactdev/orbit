// Exercises Conn/ProjectIconStyle.swift on its own, without DesignKit, the app target or the
// generated bindings:
//
//     xcrun swiftc -swift-version 6 ../../Conn/ProjectIconStyle.swift main.swift -o project-identity-check
//
// test_project_identity.py builds and runs it; it exits non-zero on the first failing case.
// With `--symbols name…` it prints each Lucide name's symbol instead, one `name=symbol` per line,
// so the test can compare them with Desktop's `project_lucide_concept`.
import Foundation

let arguments = Array(CommandLine.arguments.dropFirst())
if arguments.first == "--symbols" {
    for name in arguments.dropFirst() {
        print("\(name)=\(ProjectIconStyle.symbol(lucide: name))")
    }
    exit(0)
}

var failures: [String] = []
@MainActor func expect<T: Equatable>(_ actual: T, _ expected: T, _ what: String) {
    if actual != expected { failures.append("\(what): got \(actual), want \(expected)") }
}

// The label is the first non-blank candidate: Hub label, then Station's slug, then the project.
expect(ProjectIconStyle.label("Acme", "acme", "Old title"), "Acme", "Hub label wins")
expect(ProjectIconStyle.label(nil, "acme", "Old title"), "acme", "slug without a Hub label")
expect(ProjectIconStyle.label("  ", "", "Old title"), "Old title", "blank candidates are skipped")
expect(ProjectIconStyle.label(nil, nil, nil), nil, "no candidate")
expect(ProjectIconStyle.label(" \n"), nil, "whitespace only")

// Lucide names map to Conn/SF symbols case-insensitively, folder for unknown ones.
expect(ProjectIconStyle.symbol(lucide: "rocket"), "paperplane", "rocket")
expect(ProjectIconStyle.symbol(lucide: "Code-2"), "chevron.left.forwardslash.chevron.right", "code-2")
expect(ProjectIconStyle.symbol(lucide: "home"), "house", "home alias")
expect(ProjectIconStyle.symbol(lucide: "not-an-icon"), "folder", "unknown name")
expect(ProjectIconStyle.symbol(lucide: ""), "folder", "empty name")

// The palette has one entry per Project icon color, in `FfiOrbitProjectIconColor` order.
expect(ProjectIconTone.allCases.count, 18, "tone count")
expect(ProjectIconTone.gray.hexColor(dark: true), 0x9ca3af, "gray dark")
expect(ProjectIconTone.gray.hexColor(dark: false), 0x4b5563, "gray light")
expect(ProjectIconTone.sky.hexColor(dark: true), 0x38bdf8, "sky dark")
expect(ProjectIconTone.rose.hexColor(dark: false), 0xe11d48, "rose light")
expect(Set(ProjectIconTone.allCases.map { $0.hexColor(dark: true) }).count, 18, "dark tones distinct")
expect(Set(ProjectIconTone.allCases.map { $0.hexColor(dark: false) }).count, 18, "light tones distinct")

// Glyphs compare by value, so a changed Hub icon redraws (and re-keys cached tiles).
expect(ProjectIconGlyph.monogram("AC", .sky) == .monogram("AC", .sky), true, "equal monograms")
expect(ProjectIconGlyph.monogram("AC", .sky) == .monogram("AC", .rose), false, "color changes the glyph")
expect(ProjectIconGlyph.emoji("🚀") == .symbol("paperplane", .sky), false, "faces differ")

// Station's placeholder titles show as General.
for title in [nil, "", "  ", "No project", "general", "Scratch"] as [String?] {
    expect(isScratchProjectTitle(title), true, "scratch title \(String(describing: title))")
}
expect(isScratchProjectTitle("Acme"), false, "a real title")

if failures.isEmpty {
    print("project-identity-check: ok")
} else {
    for failure in failures { print("FAIL \(failure)") }
    exit(1)
}
