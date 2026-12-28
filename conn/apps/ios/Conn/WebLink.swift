import Foundation

/// The `http://` and `https://` addresses a message's text names without Markdown link syntax.
/// A bare host (`example.com`) stays text: only an explicit scheme makes a link.
enum WebLink {
    /// Whether `url` is a web page: `http` or `https`, with a host. Only these may open in the
    /// in-app browser, which refuses other schemes with an exception.
    static func isWeb(_ url: URL) -> Bool {
        guard let scheme = url.scheme?.lowercased(), scheme == "http" || scheme == "https" else { return false }
        return url.host()?.isEmpty == false
    }

    /// The addresses in running text, without the punctuation of the sentence around them.
    static func matches(in text: String) -> [(range: Range<String.Index>, url: URL)] {
        var found: [(range: Range<String.Index>, url: URL)] = []
        var from = text.startIndex
        while let scheme = text.range(of: "https?://", options: [.regularExpression, .caseInsensitive],
                                      range: from..<text.endIndex) {
            from = scheme.upperBound
            // `git+https://` and `xhttps://` are other schemes.
            if scheme.lowerBound > text.startIndex {
                let before = text[text.index(before: scheme.lowerBound)]
                if before.isLetter || before.isNumber || "+-_".contains(before) { continue }
            }
            let end = addressEnd(in: text, from: scheme.upperBound)
            guard let url = URL(string: String(text[scheme.lowerBound..<end])), isWeb(url) else { continue }
            found.append((scheme.lowerBound..<end, url))
            from = end
        }
        return found
    }

    /// The address a piece of inline code is, when it is nothing else. The code marks where the
    /// address ends, so its last character belongs to it.
    static func whole(_ code: String) -> URL? {
        let text = code.trimmingCharacters(in: .whitespacesAndNewlines)
        guard text.range(of: "^https?://[^\\s<>\"`]+$", options: [.regularExpression, .caseInsensitive]) != nil,
              let url = URL(string: text), isWeb(url) else { return nil }
        return url
    }

    /// A message's inline Markdown with its addresses linked, or nil when it does not parse.
    /// A written link (`[label](target)`, `<target>`) keeps its own target, and code is a link
    /// only when all of it is one address. Characters and styles stay as parsed.
    static func markdown(_ source: String) -> AttributedString? {
        let options = AttributedString.MarkdownParsingOptions(interpretedSyntax: .inlineOnlyPreservingWhitespace)
        guard var text = try? AttributedString(markdown: source, options: options) else { return nil }
        for run in text.runs {
            if let url = run.link, isGuess(url, for: String(text[run.range].characters), in: source) {
                text[run.range].link = nil
            }
        }
        let characters = String(text.characters)
        guard characters.contains("://") else { return text }
        var plain: [Range<AttributedString.Index>] = []
        for run in text.runs where run.link == nil {
            if run.inlinePresentationIntent?.contains(.code) != true {
                plain.append(run.range)
            } else if let url = whole(String(text[run.range].characters)) {
                text[run.range].link = url
            }
        }
        for match in matches(in: characters) {
            guard let range = Range(match.range, in: text),
                  // An address that runs into a link, code or other styling is not all there.
                  plain.contains(where: { $0.lowerBound <= range.lowerBound && range.upperBound <= $0.upperBound })
            else { continue }
            text[range].link = match.url
        }
        return text
    }

    /// The user's own text, as typed, with its addresses linked. Markdown in it stays as characters.
    static func verbatim(_ source: String) -> AttributedString {
        var text = AttributedString(source)
        for match in matches(in: source) {
            if let range = Range(match.range, in: text) { text[range].link = match.url }
        }
        return text
    }

    /// Whether the Markdown parser made this link from bare text. It also links `www.` hosts, mail
    /// and `ftp:` addresses, and takes a closing quote or bracket into an address, so
    /// ``matches(in:)`` alone decides what bare text links to.
    private static func isGuess(_ url: URL, for text: String, in source: String) -> Bool {
        guard ["", "http://", "mailto:"].contains(where: { URL(string: $0 + text) == url }) else { return false }
        return !["<\(text)>", "](\(text)", "](\(url.absoluteString)"].contains(where: source.contains)
    }

    /// Where the address starting before `start` ends: at a space, a quote or an unbalanced
    /// closing bracket, less trailing sentence punctuation.
    private static func addressEnd(in text: String, from start: String.Index) -> String.Index {
        var end = start
        var parens = 0
        var brackets = 0
        scan: while end < text.endIndex {
            let character = text[end]
            switch character {
            case "(": parens += 1
            case ")":
                if parens == 0 { break scan }
                parens -= 1
            case "[": brackets += 1
            case "]":
                if brackets == 0 { break scan }
                brackets -= 1
            case "<", ">", "\"", "`", "“", "”": break scan
            default:
                if character.isWhitespace { break scan }
            }
            end = text.index(after: end)
        }
        while end > start {
            let last = text.index(before: end)
            guard ".,;:!?…'’*_~".contains(text[last]) else { break }
            end = last
        }
        return end
    }
}
