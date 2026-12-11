import Darwin
import Foundation

/// Process-wide exclusive advisory lock preventing two copies of `Orbit.app` from running
/// simultaneously for the same user, even when launched from different `.app` bundle paths.
public final class SingleInstanceLock: @unchecked Sendable {
    public static let defaultBundleIdentifier = "dev.hardimpact.orbit"

    private let guardLock = NSLock()
    private var fd: Int32

    private init(fd: Int32) {
        self.fd = fd
    }

    deinit {
        release()
    }

    /// Per-user lock file shared across all `Orbit.app` bundle locations.
    public static var defaultPath: String {
        let base = FileManager.default
            .urls(for: .applicationSupportDirectory, in: .userDomainMask)
            .first?
            .appendingPathComponent("Orbit", isDirectory: true)
            ?? URL(fileURLWithPath: NSTemporaryDirectory(), isDirectory: true)
        return base.appendingPathComponent("app.lock").path
    }

    /// Attempts to acquire an exclusive non-blocking lock at `path`.
    ///
    /// Returns `nil` when another process already holds the lock. Throws only on filesystem errors.
    public static func tryAcquire(at path: String = defaultPath) throws -> SingleInstanceLock? {
        let parent = URL(fileURLWithPath: path).deletingLastPathComponent()
        try FileManager.default.createDirectory(at: parent, withIntermediateDirectories: true)

        let fd = Darwin.open(path, O_CREAT | O_RDWR | O_CLOEXEC | O_EXLOCK | O_NONBLOCK, 0o600)
        if fd < 0 {
            let err = errno
            if err == EWOULDBLOCK || err == EAGAIN {
                return nil
            }
            throw POSIXError(POSIXErrorCode(rawValue: err) ?? .EIO)
        }

        let pidLine = "\(Darwin.getpid())\n"
        _ = Darwin.ftruncate(fd, 0)
        _ = pidLine.withCString { ptr in
            Darwin.pwrite(fd, ptr, strlen(ptr), 0)
        }

        return SingleInstanceLock(fd: fd)
    }

    /// Releases the lock immediately. Safe to call more than once; also called on `deinit`.
    public func release() {
        guardLock.lock()
        defer { guardLock.unlock() }
        guard fd >= 0 else { return }
        Darwin.close(fd)
        fd = -1
    }
}
