import Foundation

/// Writes one line to stderr: `<UTC time to the millisecond> pid=<pid> Remote Control: <message>`,
/// the same prefix as the service's `orbit-remote-control.log` and Commander's `handover.log`, so a lag
/// or drop can be lined up across the three.
///
/// Never pass keycodes, clipboard contents or typed text: launchd keeps stderr in a log file.
func connLog(_ message: String) {
    FileHandle.standardError.write(Data((connLogLine(message) + "\n").utf8))
}

/// The commit `build-app.sh` stamped in the bundle's `OrbitSourceCommit`, or `unknown` for a
/// build outside it (such as `swift test`).
var connSourceCommit: String {
    let commit = Bundle.main.object(forInfoDictionaryKey: "OrbitSourceCommit") as? String
    return commit.flatMap { $0.isEmpty ? nil : $0 } ?? "unknown"
}

/// The first line a serving helper writes.
func connLogStarted() {
    let version = Bundle.main.object(forInfoDictionaryKey: "CFBundleShortVersionString") as? String
    connLog("starting version=\(version ?? "unknown") commit=\(connSourceCommit)")
}

func connLogLine(_ message: String, at date: Date = Date(), pid: Int32 = getpid()) -> String {
    "\(utcMillis(date)) pid=\(pid) Remote Control: \(message)"
}

/// `YYYY-MM-DDTHH:MM:SS.mmmZ`.
func utcMillis(_ date: Date) -> String {
    let millis = Int64((date.timeIntervalSince1970 * 1000).rounded())
    var seconds = time_t(millis / 1000)
    var parts = tm()
    gmtime_r(&seconds, &parts)
    return String(
        format: "%04d-%02d-%02dT%02d:%02d:%02d.%03dZ",
        parts.tm_year + 1900, parts.tm_mon + 1, parts.tm_mday,
        parts.tm_hour, parts.tm_min, parts.tm_sec, Int32(millis % 1000)
    )
}
