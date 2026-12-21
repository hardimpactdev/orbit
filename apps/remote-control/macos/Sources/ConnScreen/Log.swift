import Foundation

/// Writes one line to stderr with the `Remote Control:` prefix.
///
/// Never pass clipboard contents or typed text: launchd may keep stderr in a log file.
func connLog(_ message: String) {
    FileHandle.standardError.write(Data("Remote Control: \(message)\n".utf8))
}
