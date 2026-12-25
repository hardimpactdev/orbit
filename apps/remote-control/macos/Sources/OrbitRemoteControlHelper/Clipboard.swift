import AppKit
import Foundation

/// The general pasteboard's plain text. NSPasteboard runs on the main thread; completions
/// run there too. Never log the text.
enum Clipboard {
    private static let skippedTypes: Set<NSPasteboard.PasteboardType> = [
        NSPasteboard.PasteboardType("org.nspasteboard.ConcealedType"),
        NSPasteboard.PasteboardType("org.nspasteboard.TransientType"),
    ]

    /// Writes `text`, or fails with `clipboard_too_large` above 1 MiB of UTF-8.
    static func set(_ text: String, completion: @escaping (InputError?) -> Void) {
        guard text.utf8.count <= ScreenProtocol.maxClipboardBytes else {
            completion(InputError(code: "clipboard_too_large", message: "clipboard text is above 1 MiB"))
            return
        }
        DispatchQueue.main.async {
            let pasteboard = NSPasteboard.general
            pasteboard.clearContents()
            if pasteboard.setString(text, forType: .string) {
                completion(nil)
            } else {
                completion(InputError(code: "clipboard_failed", message: "the pasteboard refused the text"))
            }
        }
    }

    /// Reads the text, empty when the pasteboard holds a password manager's concealed or
    /// transient item, truncated to 1 MiB of UTF-8 on a character boundary.
    static func get(completion: @escaping (String) -> Void) {
        DispatchQueue.main.async {
            let pasteboard = NSPasteboard.general
            if let types = pasteboard.types, types.contains(where: { skippedTypes.contains($0) }) {
                completion("")
                return
            }
            let text = pasteboard.string(forType: .string) ?? ""
            completion(truncated(text, maxBytes: ScreenProtocol.maxClipboardBytes))
        }
    }

    /// `text` cut to at most `maxBytes` of UTF-8, at a character boundary.
    static func truncated(_ text: String, maxBytes: Int) -> String {
        let utf8 = text.utf8
        guard utf8.count > maxBytes else { return text }
        var end = utf8.index(utf8.startIndex, offsetBy: maxBytes)
        while end > utf8.startIndex, end.samePosition(in: text) == nil {
            end = utf8.index(before: end)
        }
        return String(text[..<end])
    }
}
