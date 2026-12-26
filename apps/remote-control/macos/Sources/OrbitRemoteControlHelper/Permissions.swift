import ApplicationServices
import Carbon.HIToolbox
import CoreGraphics
import Foundation

/// The macOS privacy grants and session state `hello` reports.
enum Permissions {
    static func tcc() -> TccStatus {
        TccStatus(
            screenCapture: CGPreflightScreenCaptureAccess(),
            accessibility: AXIsProcessTrusted(),
            postEvents: CGPreflightPostEventAccess()
        )
    }

    /// Whether the login session shows the lock screen. Also true behind a sleeping display
    /// that needs no password: see `ScreenLockReporter`.
    static func screenLocked() -> Bool {
        guard let session = CGSessionCopyCurrentDictionary() as? [String: Any] else { return false }
        return (session["CGSSessionScreenIsLocked"] as? Bool) ?? false
    }

    /// Whether an app holds Secure Event Input (a password field): typed input is then hidden
    /// from other apps and may not arrive.
    static func secureInput() -> Bool {
        IsSecureEventInputEnabled()
    }

    /// `--request-permissions`: asks for each grant that is missing and prints the states.
    static func request() {
        let screen = CGRequestScreenCaptureAccess()
        let events = CGRequestPostEventAccess()
        // kAXTrustedCheckOptionPrompt's value; the string avoids a mutable C global.
        let options = ["AXTrustedCheckOptionPrompt": true] as CFDictionary
        let accessibility = AXIsProcessTrustedWithOptions(options)
        print("screen_capture: \(screen)")
        print("post_events: \(events)")
        print("accessibility: \(accessibility)")
        if !(screen && events && accessibility) {
            print("Grant the missing permissions in System Settings > Privacy & Security, then restart Remote Control.")
        }
    }
}
