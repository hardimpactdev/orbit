import Foundation

/// Writes one line to stderr with the `Agent Station Screen:` prefix.
///
/// Never pass clipboard contents or typed text: launchd may keep stderr in a log file.
func connLog(_ message: String) {
    FileHandle.standardError.write(Data("Agent Station Screen: \(message)\n".utf8))
}
