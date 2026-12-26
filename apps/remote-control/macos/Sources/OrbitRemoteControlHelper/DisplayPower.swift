import Foundation
import IOKit.pwr_mgt

/// The power assertions the helper takes. macOS drops them when the process ends; nothing here
/// changes a saved power, lock or screen saver setting.
protocol PowerAssertions: AnyObject {
    /// Reports user activity, which turns a sleeping display on. Nil when macOS refused.
    func declareUserActivity() -> IOPMAssertionID?
    /// Takes an assertion of this `kIOPMAssert…` type until released. Nil when macOS refused.
    func take(_ type: String) -> IOPMAssertionID?
    func release(_ id: IOPMAssertionID)
}

final class SystemPowerAssertions: PowerAssertions {
    private static let name = "Remote Control: a viewer is watching" as CFString

    func declareUserActivity() -> IOPMAssertionID? {
        var id = IOPMAssertionID(kIOPMNullAssertionID)
        // `Local`, not `Remote`: for a remote user macOS may leave the display off.
        return created(IOPMAssertionDeclareUserActivity(Self.name, kIOPMUserActiveLocal, &id), id, "wake the display")
    }

    func take(_ type: String) -> IOPMAssertionID? {
        var id = IOPMAssertionID(kIOPMNullAssertionID)
        let result = IOPMAssertionCreateWithName(
            type as CFString,
            IOPMAssertionLevel(kIOPMAssertionLevelOn),
            Self.name,
            &id
        )
        return created(result, id, "take \(type)")
    }

    func release(_ id: IOPMAssertionID) {
        // A user activity assertion may have ended by itself; there is nothing left to do then.
        _ = IOPMAssertionRelease(id)
    }

    private func created(_ result: IOReturn, _ id: IOPMAssertionID, _ what: String) -> IOPMAssertionID? {
        guard result == kIOReturnSuccess else {
            connLog("could not \(what) (IOReturn \(result))")
            return nil
        }
        return id
    }
}

/// Wakes the display and holds it awake while one session's viewer watches. Not thread-safe:
/// the session uses it on its queue.
final class DisplayPower {
    private let assertions: PowerAssertions
    private var held: [IOPMAssertionID]?

    init(_ assertions: PowerAssertions) {
        self.assertions = assertions
    }

    /// Does nothing while already held. The second assertion does not turn a display on, so
    /// the first is needed too. Never one against system sleep: that is not this helper's call.
    func hold() {
        guard held == nil else { return }
        held = [
            assertions.declareUserActivity(),
            assertions.take(kIOPMAssertPreventUserIdleDisplaySleep),
        ].compactMap { $0 }
    }

    /// Gives the display back to the Mac's own sleep timer. Does nothing unless held.
    func release() {
        held?.forEach(assertions.release)
        held = nil
    }
}
