import SwiftUI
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

    // MARK: Web links

    /// Each linked piece of `text` and its target.
    private func links(_ text: AttributedString?) throws -> [String] {
        let text = try XCTUnwrap(text)
        return text.runs.compactMap { run in
            run.link.map { "\(String(text[run.range].characters)) -> \($0.absoluteString)" }
        }
    }

    func testBareWebAddressesInMarkdownLink() throws {
        for (source, address) in [
            ("https://menbasic.test", "https://menbasic.test"),
            ("Open http://localhost:3000/app.", "http://localhost:3000/app"),
            ("(https://example.com)", "https://example.com"),
            ("[see https://example.com/a]; then", "https://example.com/a"),
            ("(https://example.com/x_(y)).", "https://example.com/x_(y)"),
            ("https://example.com/(m)]", "https://example.com/(m)"),
            ("**https://example.com/b**, ok", "https://example.com/b"),
            ("“https://example.com/q”!", "https://example.com/q"),
            (#"{"url":"https://example.com/j"}"#, "https://example.com/j"),
            ("see https://example.com/src/__init__.py?a=1&b=2#top: here", "https://example.com/src/__init__.py?a=1&b=2#top"),
            ("http://[::1]:3000/x", "http://[::1]:3000/x"),
        ] {
            XCTAssertEqual(try links(WebLink.markdown(source)), ["\(address) -> \(address)"], source)
        }
        for end in [".", ",", ";", ":", "!", "?", ")", "]", "?!", ").", "]:"] {
            XCTAssertEqual(try links(WebLink.markdown("Go to https://menbasic.test/a\(end) Then")),
                           ["https://menbasic.test/a -> https://menbasic.test/a"], end)
        }
        XCTAssertEqual(try links(WebLink.markdown("https://a.test and\nhttp://b.test")),
                       ["https://a.test -> https://a.test", "http://b.test -> http://b.test"])
    }

    func testInlineCodeLinksOnlyWhenItIsOneWebAddress() throws {
        let text = try XCTUnwrap(WebLink.markdown("Open `https://menbasic.test` now"))
        XCTAssertEqual(try links(text), ["https://menbasic.test -> https://menbasic.test"])
        let run = try XCTUnwrap(text.runs.first { $0.link != nil })
        XCTAssertTrue(run.inlinePresentationIntent?.contains(.code) == true, "still a code chip")
        for code in ["curl https://menbasic.test", "src/app.swift", "javascript:alert(1)", "menbasic.test", "https://",
                     "https://a.test https://b.test", "conn://thread/env/one"] {
            XCTAssertEqual(try links(WebLink.markdown("Run `\(code)` now")), [], code)
        }
    }

    func testOtherSchemesAndBareHostsStayText() throws {
        for source in ["javascript:alert(1)", "data:text/html,hi", "file:///etc/hosts", "ftp://a.test/x", "git+https://a.test/x",
                       "menbasic.test", "www.menbasic.test", "someone@menbasic.test", "conn://thread/env/one", "http://", "https://."] {
            XCTAssertEqual(try links(WebLink.markdown("See \(source) here")), [], source)
            XCTAssertEqual(try links(WebLink.verbatim("See \(source) here")), [], source)
        }
    }

    func testWrittenMarkdownLinksKeepTheirTargets() throws {
        for (source, link) in [
            ("[label](https://a.test)", "label -> https://a.test"),
            ("[https://a.test](https://b.test)", "https://a.test -> https://b.test"),
            ("[https://a.test/Inc.](https://a.test/Inc.)", "https://a.test/Inc. -> https://a.test/Inc."),
            ("<https://a.test/x.>", "https://a.test/x. -> https://a.test/x."),
            ("[www.a.test](http://www.a.test)", "www.a.test -> http://www.a.test"),
            ("[mail](mailto:a@b.test)", "mail -> mailto:a@b.test"),
            ("<a@b.test>", "a@b.test -> mailto:a@b.test"),
            ("[One](conn://thread/env/one)", "One -> conn://thread/env/one"),
            ("[One](orbit://thread/env/one?taskId=4)", "One -> orbit://thread/env/one?taskId=4"),
        ] {
            XCTAssertEqual(try links(WebLink.markdown(source)), [link], source)
        }
    }

    func testUserTextLinksAddressesAndKeepsItsCharacters() throws {
        let source = "**See** `https://menbasic.test`, [x](http://localhost:3000)\n_not_ *Markdown*  "
        let text = WebLink.verbatim(source)
        XCTAssertEqual(String(text.characters), source)
        XCTAssertEqual(try links(text), ["https://menbasic.test -> https://menbasic.test",
                                         "http://localhost:3000 -> http://localhost:3000"])
        XCTAssertTrue(text.runs.allSatisfy { $0.inlinePresentationIntent == nil })
        let plain = "Just **text**, no address"
        XCTAssertEqual(WebLink.verbatim(plain), AttributedString(plain))
    }

    /// Where each link sits in `text`, by characters, and its target.
    private func places(_ text: AttributedString?) throws -> [String] {
        let text = try XCTUnwrap(text)
        return text.runs[\.link].compactMap { link, range in
            link.map {
                let start = text.characters.distance(from: text.startIndex, to: range.lowerBound)
                return "\(start)+\(text[range].characters.count) \($0.absoluteString)"
            }
        }
    }

    /// A word written straight onto the closing quote is not the address's.
    func testWordsAfterAQuotedAddressStayText() throws {
        let docs = "https://example.test/docs"
        let korean = "'\(docs)'에서 확인하세요"
        XCTAssertEqual(String(WebLink.verbatim(korean).characters), korean)
        XCTAssertEqual(try places(WebLink.verbatim(korean)), ["1+\(docs.count) \(docs)"])
        for address in [docs, "https://example.test/people/O'Brien", "http://localhost:3000/app"] {
            for source in ["'\(address)'에서 확인하세요", "'\(address)'에서 'x'를 확인하세요", "주소는'\(address)'입니다", "URL='\(address)'로 설정",
                           "'\(address)'を開く", "'\(address)'是", "'\(address)'u aç", "'\(address)'u 'x' ile aç", "'\(address)'u don't",
                           "'see \(address) now'", "'\(address) is here'"] {
                for text in [WebLink.verbatim(source), WebLink.markdown(source)] {
                    XCTAssertEqual(try links(text), ["\(address) -> \(address)"], source)
                }
            }
        }
        XCTAssertEqual(try links(WebLink.verbatim("'\(docs)'와'https://b.test/x'를")), ["\(docs) -> \(docs)", "https://b.test/x -> https://b.test/x"])
    }

    /// Chinese and Japanese prose has no spaces around an address, and its own punctuation.
    func testAddressesInProseWithoutSpaces() throws {
        let address = "https://example.test/docs"
        for source in ["请打开\(address)。", "请打开\(address)，然后登录", "（\(address)）", "「\(address)」を開く", "주소는\(address) 입니다"] {
            for text in [WebLink.verbatim(source), WebLink.markdown(source)] {
                XCTAssertEqual(try links(text), ["\(address) -> \(address)"], source)
            }
        }
    }

    /// An address keeps the escapes it has; only characters that need one get one.
    func testAddressesKeepTheirEscapes() throws {
        for (address, target) in [("https://a.test/a%20b", "https://a.test/a%20b"), ("https://a.test/é", "https://a.test/%C3%A9"),
                                  ("https://a.test/a%20b/é?q=%26ü#ö", "https://a.test/a%20b/%C3%A9?q=%26%C3%BC#%C3%B6"),
                                  ("https://a.test/a%20b/{id}", "https://a.test/a%20b/%7Bid%7D"),
                                  ("https://a.test/100%/é", "https://a.test/100%25/%C3%A9"),
                                  ("https://é.test/a%20b/é", "https://xn--9ca.test/a%20b/%C3%A9")] {
            for text in [WebLink.verbatim(address), WebLink.markdown(address), WebLink.markdown("`\(address)`")] {
                XCTAssertEqual(try links(text), ["\(address) -> \(target)"], address)
            }
        }
    }

    /// A mark at the end of an address is part of it unless one opened before the address.
    func testAddressesKeepTheirOwnTrailingMarks() throws {
        for address in ["https://a.test/item_", "https://docs.test/api#object.__init__", "https://a.test/g*", "https://a.test/x~"] {
            for source in [address, "See \(address)", "See \(address) now", "some_name, *note* \(address)", "https://a.test/_x \(address)",
                           "URL=\(address)"] {
                for end in ["", ".", ",", "?!", ")", "].", ")."] {
                    for text in [WebLink.markdown(source + end), WebLink.verbatim(source + end)] {
                        XCTAssertEqual(try links(text).last, "\(address) -> \(address)", source + end)
                    }
                }
            }
            // In the user's own text a name's underscore opens nothing; in Markdown it is emphasis.
            let names = "_private, __dirname and ~user: \(address)"
            XCTAssertEqual(try links(WebLink.verbatim(names)), ["\(address) -> \(address)"], names)
        }
        for (source, address) in [("**https://a.test/x**.", "https://a.test/x"), ("*https://a.test/item_*", "https://a.test/item_"),
                                  ("_https://a.test/x_", "https://a.test/x"), ("**see https://a.test/x**!", "https://a.test/x"),
                                  ("~~https://a.test/x~~", "https://a.test/x"), ("'https://a.test/x',", "https://a.test/x")] {
            XCTAssertEqual(try links(WebLink.markdown(source)), ["\(address) -> \(address)"], source)
            XCTAssertEqual(try links(WebLink.verbatim(source)), ["\(address) -> \(address)"], source)
        }
    }

    /// A single quote opened before an address ends it; other apostrophes are the address's own.
    func testQuotedAddressesEndAtTheirQuote() throws {
        let address = "http://localhost:3000/app"
        for source in ["URL='\(address)'", "export URL='\(address)';", "URL='\(address)';export X='1'", "url:'\(address)', then",
                       "CMD='curl \(address)'", "curl -H 'X: 1' '\(address)'", "{'url':'\(address)','b':'c'}", "fetch('\(address)')",
                       "f'\(address)'", "print(f'Open \(address)')", "don't open '\(address)'.", "'\(address)'", "'--url=\(address)'"] {
            let text = WebLink.verbatim(source)
            XCTAssertEqual(String(text.characters), source)
            XCTAssertEqual(try links(text), ["\(address) -> \(address)"], source)
            XCTAssertEqual(try links(WebLink.markdown(source)), ["\(address) -> \(address)"], source)
        }
        XCTAssertEqual(try links(WebLink.verbatim("A='https://a.test/item_' B='https://docs.test/api#object.__init__'")),
                       ["https://a.test/item_ -> https://a.test/item_",
                        "https://docs.test/api#object.__init__ -> https://docs.test/api#object.__init__"])
        let name = "https://example.test/people/O'Brien"
        let sentence = "See '\(name)'."
        XCTAssertEqual(String(WebLink.verbatim(sentence).characters), sentence)
        XCTAssertEqual(try places(WebLink.verbatim(sentence)), ["5+\(name.count) \(name)"])
        for address in [name, "https://a.test/Guns_N'_Roses", "https://a.test/L'%C3%89cole", "https://a.test/Rock_'n'_roll"] {
            for source in ["'\(address)'", "See '\(address)'.", "URL='\(address)'", "CMD='curl \(address)'", "{'url':'\(address)','b':'c'}",
                           "('\(address)')", "'\(address)'?", "See \(address)."] {
                for text in [WebLink.verbatim(source), WebLink.markdown(source)] {
                    XCTAssertEqual(try links(text), ["\(address) -> \(address)"], source)
                }
            }
        }
        XCTAssertEqual(try links(WebLink.verbatim("'\(name)' and '\(address)'")),
                       ["\(name) -> \(name)", "\(address) -> \(address)"])
        for own in ["https://a.test/foldl'", "https://a.test/it's"] {
            for source in [own, "See \(own).", "I don't know \(own)", "'x' is \(own), ok"] {
                XCTAssertEqual(try links(WebLink.verbatim(source)), ["\(own) -> \(own)"], source)
            }
        }
    }

    /// The same label written as a link and left bare: only the written one links.
    func testEachWrittenLinkIsKeptBesideBareText() throws {
        for (label, target) in [("www.a.test", "http://www.a.test"), ("a@b.test", "mailto:a@b.test"), ("ftp://a.test/x", "ftp://a.test/x")] {
            let length = label.count
            for written in ["[\(label)](<\(target)>)", "[\(label)](\(target))", "[\(label)]( <\(target)> \"title\")",
                            "[**\(label)**](<\(target)>)", "[`\(label)`](<\(target)>)"] {
                XCTAssertEqual(try places(WebLink.markdown(written)), ["0+\(length) \(target)"], written)
                XCTAssertEqual(try places(WebLink.markdown("\(label) \(written) \(label)")), ["\(length + 1)+\(length) \(target)"], written)
                XCTAssertEqual(try places(WebLink.markdown("\(written), \(label)")), ["0+\(length) \(target)"], written)
                XCTAssertEqual(try places(WebLink.markdown("“é” \(label)\r\n\(written)\n**\(label)**")),
                               ["\(length + 5)+\(length) \(target)"], written)
            }
            XCTAssertEqual(try places(WebLink.markdown("\(label), **\(label)** (\(label))")), [], label)
        }
        XCTAssertEqual(try places(WebLink.markdown("a@b.test <a@b.test> a@b.test")), ["9+8 mailto:a@b.test"])
    }

    @MainActor
    private func image(_ view: some View) throws -> UIImage {
        try XCTUnwrap(ImageRenderer(content: view.frame(width: 350, alignment: .leading)).uiImage)
    }

    /// Linking moves nothing: a linked chip and a linked user message are the size of plain ones.
    @MainActor
    func testLinksKeepTheMessageGeometry() throws {
        func message(_ text: String, _ style: MarkdownView.MessageStyle) throws -> UIImage {
            try image(MarkdownView(source: text, messageStyle: style).fixedSize())
        }
        let linked = try message("Open `https://menbasic.test` now", .assistant)
        let chip = try message("Open `xttps://menbasic.test` now", .assistant)
        XCTAssertEqual(linked.size, chip.size)
        XCTAssertNotEqual(linked.pngData(), chip.pngData())

        func plain(_ text: String) throws -> UIImage {
            let theme = EnvironmentValues().connTheme
            return try image(Text(verbatim: text).font(.system(size: ThreadText.size)).foregroundStyle(theme.messageForeground)
                .lineHeight(.exact(points: ThreadText.size * 1.6)).frame(maxWidth: .infinity, alignment: .leading).fixedSize())
        }
        let address = "Look at https://menbasic.test\nand http://localhost:3000"
        XCTAssertEqual(try message(address, .user).size, try plain(address).size)
        XCTAssertNotEqual(try message(address, .user).pngData(), try plain(address).pngData(), "underlined")
        let text = "Look **here**\nand `there`"
        XCTAssertEqual(try message(text, .user).pngData(), try plain(text).pngData())
    }
}
