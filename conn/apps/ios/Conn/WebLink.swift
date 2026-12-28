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
            // `git+https://` and `xhttps://` are other schemes; Chinese or Korean prose needs no space.
            if scheme.lowerBound > text.startIndex {
                let before = text[text.index(before: scheme.lowerBound)]
                if before.isASCII, before.isLetter || before.isNumber || "+-".contains(before) { continue }
            }
            let end = addressEnd(in: text, of: scheme)
            guard let url = url(String(text[scheme.lowerBound..<end])), isWeb(url) else { continue }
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
              let url = url(text), isWeb(url) else { return nil }
        return url
    }

    /// A message's inline Markdown with its addresses linked, or nil when it does not parse.
    /// A written link (`[label](target)`, `<target>`) keeps its own target, and code is a link
    /// only when all of it is one address. Characters and styles stay as parsed.
    static func markdown(_ source: String) -> AttributedString? {
        // The parser reads a CRLF as one line feed and counts it as one in its source positions.
        let source = source.replacingOccurrences(of: "\r\n", with: "\n")
        let options = AttributedString.MarkdownParsingOptions(
            interpretedSyntax: .inlineOnlyPreservingWhitespace, appliesSourcePositionAttributes: true
        )
        guard var text = try? AttributedString(markdown: source, options: options) else { return nil }
        for (link, range) in text.runs[\.link] {
            if let link, isGuess(link, over: text[range], in: source) { text[range].link = nil }
        }
        // Positions split runs of one style.
        text.markdownSourcePosition = nil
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

    /// The URL `address` spells. `URL(string:)` escapes an address with a character that needs it
    /// as a whole, its `%20` to `%2520` too, so past the host only what is not escaped yet is.
    private static func url(_ address: String) -> URL? {
        if let url = URL(string: address, encodingInvalidCharacters: false) { return url }
        guard let host = address.range(of: "^[a-z]+://[^/?#]*", options: [.regularExpression, .caseInsensitive]) else {
            return URL(string: address)
        }
        let rest = address[host.upperBound...]
            .replacingOccurrences(of: "%(?![0-9A-Fa-f]{2})", with: "%25", options: .regularExpression)
            .addingPercentEncoding(withAllowedCharacters: .urlQueryAllowed.union(CharacterSet(charactersIn: "#%")))
        return rest.flatMap { URL(string: address[host] + $0) }
    }

    /// Whether the Markdown parser made this link from bare text. It also links `www.` hosts, mail
    /// and `ftp:` addresses, and takes a closing quote or bracket into an address, so
    /// ``matches(in:)`` alone decides what bare text links to. What follows the label in the source
    /// tells: a written link goes on with `](`, or stands in `<` and `>`.
    private static func isGuess(_ url: URL, over label: AttributedSubstring, in source: String) -> Bool {
        let text = String(label.characters)
        guard ["", "http://", "mailto:"].contains(where: { self.url($0 + text) == url }) else { return false }
        // The parser gives no position to an address it finds at the start of a piece of text.
        guard let last = label.runs.reversed().first?.markdownSourcePosition else { return true }
        let bytes = source.utf8
        guard let end = bytes.index(bytes.startIndex, offsetBy: last.endColumn, limitedBy: bytes.endIndex) else { return true }
        // A styled label (`[**label**](target)`) closes its style first.
        if bytes[end...].drop(while: { "*_~` ".utf8.contains($0) }).starts(with: "](".utf8) { return false }
        return !(bytes[end...].first == UInt8(ascii: ">") && bytes[..<end].reversed().starts(with: ("<" + text).utf8.reversed()))
    }

    /// Where an address ends: at a space, a quote or an unbalanced closing bracket, less trailing
    /// sentence punctuation and the closing half of a style mark opened before it.
    private static func addressEnd(in text: String, of scheme: Range<String.Index>) -> String.Index {
        let start = scheme.upperBound
        let line = text[..<scheme.lowerBound].lastIndex(where: \.isNewline).map(text.index(after:)) ?? text.startIndex
        let before = text[line..<scheme.lowerBound]
        let closingQuote = opensQuote(before) ? closingQuote(in: text, from: start) : nil
        var end = start
        var parens = 0
        var brackets = 0
        scan: while end < text.endIndex, end != closingQuote {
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
            // Chinese and Japanese sentences go on without a space.
            case "。", "，", "、", "；", "：", "！", "？", "（", "）", "「", "」", "『", "』", "【", "】", "《", "》": break scan
            default:
                if character.isWhitespace { break scan }
            }
            end = text.index(after: end)
        }
        var closed: Set<Character> = []
        while end > start {
            let last = text[text.index(before: end)]
            if ".,;:!?…’".contains(last) {
                end = text.index(before: end)
            } else if "*_~".contains(last), closed.insert(last).inserted, let length = openMark(last, in: before),
                      text[start..<end].reversed().prefix(while: { $0 == last }).count >= length {
                end = text.index(end, offsetBy: -length)
            } else {
                break
            }
        }
        return end
    }

    /// Whether a single quote is still open at the end of `line`, where an address starts:
    /// `URL='`, `CMD='curl `. An apostrophe inside a word (`don't`) is no quote, unless the word is
    /// a string prefix (`f'`).
    private static func opensQuote(_ line: Substring) -> Bool {
        var open = false
        for index in line.indices where line[index] == "'" {
            let next = line.index(after: index)
            // A quote right before the address holds it.
            if next == line.endIndex { return true }
            let word = line[..<index].reversed().prefix { $0.isLetter || $0.isNumber }
            let inWord = !word.isEmpty && wordGoesOn(line[next...])
            let prefixed = word.count == 1 && "bfruBFRU".contains(word.first!)
            if !inWord || (prefixed && !open) { open.toggle() }
        }
        return open
    }

    /// The quote that closes one opened before an address that starts at `start`; any other
    /// apostrophe is the address's own (`O'Brien`). It is the first with no word after it. Failing
    /// that, a suffix is written onto it (Turkish `'…/docs'u`): the last one before a space, unless
    /// the quote closes further along the line (`'see …/O'Brien now'`).
    private static func closingQuote(in text: String, from start: String.Index) -> String.Index? {
        let token = text[start...].prefix { !$0.isWhitespace }
        let quotes = token.indices.filter { token[$0] == "'" }
        if let first = quotes.first(where: { !wordGoesOn(text[text.index(after: $0)...]) }) { return first }
        let rest = text[token.endIndex...].prefix { !$0.isNewline }
        let next = rest.indices.first { index in
            guard rest[index] == "'" else { return false }
            let before = rest[rest.index(before: index)]
            return !((before.isLetter || before.isNumber) && wordGoesOn(rest[rest.index(after: index)...]))
        }
        if let next, !rest[rest.index(before: next)].isWhitespace { return nil }
        return quotes.last
    }

    /// Whether `rest`, the text after an apostrophe, continues its word: `O'Brien`, `Guns_N'_Roses`,
    /// `L'%C3%89cole`. Chinese, Japanese and Korean words have no apostrophe: there it closed a quote.
    private static func wordGoesOn(_ rest: Substring) -> Bool {
        guard let next = rest.first else { return false }
        if next == "%" {
            let escape = rest.dropFirst().prefix(2)
            return escape.count == 2 && escape.allSatisfy(\.isHexDigit)
        }
        let script = "[\\p{Han}\\p{Hiragana}\\p{Katakana}\\p{Hangul}]"
        return (next.isLetter || next.isNumber || next == "_")
            && String(next).range(of: script, options: .regularExpression) == nil
    }

    /// The length of the `mark` (`**` is 2) still open at the end of `line`, where an address
    /// starts. Without one, a mark that ends the address is its own: `…/item_`, `…#object.__init__`.
    private static func openMark(_ mark: Character, in line: Substring) -> Int? {
        var open: [Int] = []
        var at = line.startIndex
        while let first = line[at...].firstIndex(of: mark) {
            let after = line[first...].firstIndex { $0 != mark } ?? line.endIndex
            let length = line.distance(from: first, to: after)
            let before = first > line.startIndex ? line[line.index(before: first)] : " "
            at = after
            if after == line.endIndex {
                // Right before the address, the mark wraps it.
                return before.isLetter || before.isNumber ? open.last : length
            }
            // Names start with these (`_id`, `__dirname`, `~user`): further away they open nothing.
            if mark == "_" || (mark == "~" && length == 1) { continue }
            let next = line[after]
            let word = next.isLetter || next.isNumber
            if !before.isWhitespace, !word, let match = open.lastIndex(of: length) {
                open.removeSubrange(match...)
            } else if before.isWhitespace || "([{\"'“‘*_~".contains(before), word || "([{\"'“‘*_~`".contains(next) {
                open.append(length)
            }
        }
        return open.last
    }
}
