import CoreGraphics
import Testing
@testable import OrbitApp

@Test
func allKitIconsAndNamedHeroiconsParseWithinViewBox() {
    let requiredNamed = [
        "server-stack",
        "command-line",
        "wrench-screwdriver",
        "arrow-down-circle",
    ]
    let allNames = Set(KitIcon.allCases.map(\.heroicon)).union(requiredNamed)
    #expect(allNames.count == 21)

    for name in allNames.sorted() {
        let layers = HeroiconGlyphs.paths(named: name)
        #expect(layers != nil, "Missing Heroicon '\(name)'")
        guard let layers else { continue }
        #expect(!layers.isEmpty, "Empty layer list for '\(name)'")

        for layer in layers {
            let parsed = SVGPathParser.parse(layer.data)
            let bounds = parsed.boundingRect
            #expect(!bounds.isEmpty, "Parsed path empty for '\(name)'")
            #expect(bounds.minX >= -0.5 && bounds.maxX <= 20.5, "X bounds out of viewBox for '\(name)': \(bounds)")
            #expect(bounds.minY >= -0.5 && bounds.maxY <= 20.5, "Y bounds out of viewBox for '\(name)': \(bounds)")
        }
    }
}

@Test
func malformedAndNonFiniteSvgPathsTerminateWithoutTrapping() {
    let malformedInputs = [
        "M10 10?",
        "M10 10-",
        "M10 10.",
        "X10",
        "A 1 1 0 2 0 5 5",
        "M 1e400 0 A 1 1 0 0 1 2 2",
        "M 0 0 A 1e308 1e308 0 0 1 1e308 0",
    ]
    for input in malformedInputs {
        let parsed = SVGPathParser.parse(input)
        let bounds = parsed.boundingRect
        #expect(bounds.origin.x.isFinite || bounds.isNull, "Non-finite origin.x for '\(input)'")
        #expect(bounds.origin.y.isFinite || bounds.isNull, "Non-finite origin.y for '\(input)'")
    }
}
