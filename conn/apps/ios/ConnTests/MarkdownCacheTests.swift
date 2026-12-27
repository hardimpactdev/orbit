import XCTest
@testable import Conn

final class MarkdownCacheTests: XCTestCase {
    private let sample = """
    Intro paragraph with `code` and **bold**.

    - first item
    - second item
    1. numbered

    | A | B |
    | --- | --- |
    | 1 | 2 |
    after the table

    ```swift
    let x = 1
    ```
    > quoted
    ## Heading
    closing words
    """

    /// Streaming one character at a time gives the same blocks as parsing the whole text.
    @MainActor
    func testStreamedTextParsesLikeTheWholeText() {
        let id = "stream-" + UUID().uuidString
        var text = ""
        for character in sample {
            text.append(character)
            let streamed = MarkdownCache.blocks(text, id: id)
            let whole = parseBlocks(text).map(\.block)
            XCTAssertEqual(String(describing: streamed), String(describing: whole), "after \(text.count) characters")
        }
    }

    @MainActor
    func testAnEditedTextParsesAgain() {
        let id = "edit-" + UUID().uuidString
        _ = MarkdownCache.blocks("- one\n- two", id: id)
        let edited = MarkdownCache.blocks("Para\n\n- two", id: id)
        XCTAssertEqual(String(describing: edited), String(describing: parseBlocks("Para\n\n- two").map(\.block)))
    }

    /// Another spelling of equal text is other text: its blocks are its own, and as its bytes sit
    /// elsewhere, nothing is reused from the first at the wrong place.
    @MainActor
    func testAnotherSpellingOfTheSameTextParsesAgain() {
        for (first, second) in [("\u{212b}", "A\u{30a}"), ("\u{e9}", "e\u{301}")] {
            let id = "spelling-" + UUID().uuidString
            func text(_ letter: String) -> String { "\(letter)\(letter)\n\n- \(letter)\n\n> \(letter)\n\nlast \(letter)" }
            XCTAssertEqual(text(first), text(second), "equal as String")
            for source in [text(first), text(second), text(first) + " more", text(second) + " more\n\nand more"] {
                XCTAssertEqual(MarkdownCache.blocks(source, id: id), parseBlocks(source).map(\.block), source)
                XCTAssertEqual(MarkdownCache.blocks(source, id: nil), parseBlocks(source).map(\.block), source)
            }
            XCTAssertNotEqual(parseBlocks(text(first)).map(\.block), parseBlocks(text(second)).map(\.block))
        }
    }
}
