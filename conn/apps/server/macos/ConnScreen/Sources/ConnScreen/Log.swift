import Foundation

/// Writes one line to stderr with the `Factory Portal:` prefix.
///
/// Never pass clipboard contents or typed text: launchd may keep stderr in a log file.
func connLog(_ message: String) {
    FileHandle.standardError.write(Data("Factory Portal: \(message)\n".utf8))
}
