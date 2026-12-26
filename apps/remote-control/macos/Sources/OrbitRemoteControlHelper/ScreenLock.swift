import Foundation

/// Where the lock state comes from.
protocol ScreenLockSource: AnyObject {
    /// Whether the login session shows the lock screen now.
    func isLocked() -> Bool
    /// Calls `onChange`, on any thread, when macOS says the screen locked or unlocked, until
    /// the returned token goes away.
    func observe(_ onChange: @escaping () -> Void) -> AnyObject
}

final class SystemScreenLock: ScreenLockSource {
    func isLocked() -> Bool { Permissions.screenLocked() }

    func observe(_ onChange: @escaping () -> Void) -> AnyObject { Observer(onChange) }

    /// Any process may post these notifications, so they only say when to read the state.
    private final class Observer: NSObject {
        private let onChange: () -> Void

        init(_ onChange: @escaping () -> Void) {
            self.onChange = onChange
            super.init()
            for name in ["com.apple.screenIsLocked", "com.apple.screenIsUnlocked"] {
                // The other behaviors may hold notifications back from an app in the background,
                // where the helper always is.
                DistributedNotificationCenter.default().addObserver(
                    self,
                    selector: #selector(changed),
                    name: Notification.Name(name),
                    object: nil,
                    suspensionBehavior: .deliverImmediately
                )
            }
        }

        deinit { DistributedNotificationCenter.default().removeObserver(self) }

        @objc private func changed() { onChange() }
    }
}

/// Decides which lock state one session reports, on the session's queue.
///
/// A sleeping display raises macOS's lock shield even when no password is required, and the
/// shield clears a moment after the display wakes. So a locked state counts only once it lasts
/// `settleTime` past the wake (`start`, `resume`), and not while paused, when the display may
/// sleep. An unlocked state is always true and is reported at once.
final class ScreenLockReporter {
    static let settleTime: DispatchTimeInterval = .seconds(2)
    /// The state is read again this long after a notification, in case it changed late.
    static let rereadDelay: DispatchTimeInterval = .milliseconds(250)

    private let queue: DispatchQueue
    private let source: ScreenLockSource
    private let settleTime: DispatchTimeInterval
    private var report: ((Bool) -> Void)?
    private var observer: AnyObject?
    private var reported: Bool?
    private var settling = false
    private var paused = false
    /// Tells the newest wake's timer from an earlier one's.
    private var wake = 0

    init(queue: DispatchQueue, source: ScreenLockSource, settleTime: DispatchTimeInterval = ScreenLockReporter.settleTime) {
        self.queue = queue
        self.source = source
        self.settleTime = settleTime
    }

    /// Call right after waking the display. `report` gets the first state, then each change.
    func start(_ report: @escaping (Bool) -> Void) {
        self.report = report
        observer = source.observe { [weak self] in
            guard let self else { return }
            self.queue.async { self.check() }
            self.queue.asyncAfter(deadline: .now() + Self.rereadDelay) { [weak self] in self?.check() }
        }
        settle()
    }

    func pause() { paused = true }

    /// Call right after waking the display again.
    func resume() {
        guard paused else { return }
        paused = false
        settle()
    }

    func stop() {
        report = nil
        observer = nil
    }

    private func settle() {
        settling = true
        wake += 1
        let current = wake
        check()
        guard settling else { return }
        queue.asyncAfter(deadline: .now() + settleTime) { [weak self] in
            guard let self, self.wake == current else { return }
            self.settling = false
            self.check()
        }
    }

    private func check() {
        guard let report else { return }
        let locked = source.isLocked()
        if locked {
            guard !settling, !paused else { return }
        } else {
            settling = false
        }
        guard locked != reported else { return }
        reported = locked
        report(locked)
    }
}
