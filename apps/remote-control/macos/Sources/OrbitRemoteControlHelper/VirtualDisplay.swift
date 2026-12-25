import CGVirtualDisplayPrivate
import CoreGraphics
import Foundation

/// Captures each physical display's mode once before a virtual display is created or mirrored,
/// ignores further captures while a virtual display is active, and returns the saved modes once
/// on release.
struct SavedDisplayModes<Mode> {
    struct Entry {
        let id: CGDirectDisplayID
        let mode: Mode
    }

    private(set) var entries: [Entry] = []
    private(set) var isCaptured = false

    /// Records the modes of `displays` if none are currently captured. Calling again while
    /// active (before `take()` or `clear()`) is a no-op so mirrored modes cannot overwrite the
    /// original physical modes.
    mutating func captureIfNeeded(
        displays: [CGDirectDisplayID],
        modeOf: (CGDirectDisplayID) -> Mode?
    ) {
        guard !isCaptured else { return }
        entries = displays.compactMap { id in
            modeOf(id).map { Entry(id: id, mode: $0) }
        }
        isCaptured = true
    }

    /// Returns the saved entries and resets the store for the next virtual display lifecycle.
    mutating func take() -> [Entry] {
        let saved = entries
        clear()
        return saved
    }

    /// Drops any saved entries without restoring them.
    mutating func clear() {
        entries = []
        isCaptured = false
    }
}

/// What `VideoPipeline` needs from the virtual display controller: the real one, or a test
/// double that never touches the window server.
protocol VirtualDisplays: AnyObject {
    func acquire(
        owner: Int,
        width: Int,
        height: Int,
        completion: @escaping (Result<VirtualDisplayController.Ready, VirtualDisplayController.Failure>) -> Void
    )
    func release(owner: Int, completion: (() -> Void)?)
    /// Removes the virtual display whoever owns it, for a helper that is exiting.
    func releaseAll(completion: @escaping () -> Void)
    func whenIdle(_ body: @escaping () -> Void)
}

/// The dynamic mode's display: one `CGVirtualDisplay`, sized to the client's view at 2x and
/// made the Mac's main display, so macOS lays its desktop out for exactly that view.
///
/// One per process, since there is one desktop. Every change runs on the controller's own
/// serial queue, never on the main thread: there `applySettings` blocks for about 290 ms, on
/// another thread it takes 20 to 35 ms. Each call waits until the window server reports the
/// new geometry before it completes, so a caller that captures next sees the new size.
///
/// The arrangement: the virtual display sits at (0, 0), which makes it the main display, and
/// it is never a mirror. Every other display mirrors it, so the whole desktop (every window
/// already open, the menu bar, the Dock) moves onto the display that is captured. Releasing it
/// ends the mirroring, and the main display gets its own mode back.
///
/// Calls carry an owner (a session id). A session that ends releases the display only while it
/// is still the owner, so it cannot take the display from the session that replaced it.
final class VirtualDisplayController: VirtualDisplays, @unchecked Sendable {
    static let shared = VirtualDisplayController()

    /// The view sizes served, in points: up to a 6K Pro Display XDR panel in landscape
    /// (3008x1692 pt) and a Studio Display panel in portrait (1440x2560 pt). Commander's
    /// `DYNAMIC_WIDTH` and `DYNAMIC_HEIGHT` ask for the same range.
    ///
    /// Measured on macOS 27.2 (studio-vm, 24 Dec 2026) with a 6144x5120 descriptor: new displays
    /// of 1644x1500, 3008x1692, 1440x2560, 2560x2560, 3072x1728 and 3072x2560 pt each settled at
    /// exact 2x as the main display, in 0.4 to 0.8 s. The whole box is served; no lower
    /// single-axis or area ceiling showed. A view this large needs HEVC to stay at exact 2x:
    /// `StreamRequest.dynamicSize` shrinks it for H.264.
    static let widthRange = 480...3072
    static let heightRange = 480...2560
    /// The 2x pixels of the largest size. A HiDPI mode above these falls back to 1x.
    static let maxPixelsWide: UInt32 = 6144
    static let maxPixelsHigh: UInt32 = 5120
    /// How long a change may take to show in the display's bounds and mode.
    static let settleTimeout: TimeInterval = 1.5
    static let pollInterval: TimeInterval = 0.004
    /// macOS keeps a display's arrangement per vendor, product and serial number: stable values
    /// make every run the same display to it.
    static let vendorID: UInt32 = 0x434E // "CN"
    static let productID: UInt32 = 0x5343 // "SC"
    static let serialNumber: UInt32 = 1

    enum Failure: Error, CustomStringConvertible {
        case unavailable
        case applyFailed(width: Int, height: Int)
        case notSettled(String)

        var description: String {
            switch self {
            case .unavailable:
                return "this Mac could not create a virtual display"
            case let .applyFailed(width, height):
                return "the virtual display refused \(width)x\(height) at 2x"
            case let .notSettled(detail):
                return "the virtual display did not settle: \(detail)"
            }
        }
    }

    /// A ready virtual display.
    struct Ready {
        let displayID: CGDirectDisplayID
        /// How long the change took, creation or resize included.
        let elapsed: TimeInterval
    }

    private let queue = DispatchQueue(label: "dev.hardimpact.orbit.remote-control.helper.virtual-display", qos: .userInteractive)

    // Guarded by `queue`.
    private var display: CGVirtualDisplay?
    private var owner: Int?
    private var size: (width: Int, height: Int)?
    /// Each physical display's mode captured before the virtual display is created or mirrored,
    /// restored when the virtual display goes.
    private var savedModes = SavedDisplayModes<CGDisplayMode>()

    /// `width` by `height` points, clamped to the served range, in even numbers.
    static func clamp(width: UInt32, height: UInt32) -> (width: Int, height: Int) {
        func fit(_ value: UInt32, _ range: ClosedRange<Int>) -> Int {
            let clamped = min(max(Int(value), range.lowerBound), range.upperBound)
            return clamped & ~1
        }
        return (fit(width, widthRange), fit(height, heightRange))
    }

    /// Makes `owner`'s view-sized display ready: created and arranged the first time, resized
    /// after. A change that fails, a resize included, removes the display, so no display is
    /// ever left at an unverified mode. `completion` runs on the controller's queue.
    func acquire(owner: Int, width: Int, height: Int, completion: @escaping (Result<Ready, Failure>) -> Void) {
        queue.async { [self] in
            let started = Date()
            let result = ensure(width: width, height: height)
            switch result {
            case let .success(id):
                self.owner = owner
                let elapsed = Date().timeIntervalSince(started)
                connLog("virtual display \(id): \(width)x\(height) at 2x in \(Int(elapsed * 1000)) ms")
                completion(.success(Ready(displayID: id, elapsed: elapsed)))
            case let .failure(failure):
                connLog("virtual display: \(failure)")
                completion(.failure(failure))
            }
        }
    }

    /// Removes the virtual display if `owner` still holds it, and waits until the main display
    /// is back. `completion` runs on the controller's queue, also when there was nothing to do.
    func release(owner: Int, completion: (() -> Void)? = nil) {
        queue.async { [self] in
            if self.owner == owner || self.owner == nil {
                tearDown()
            }
            completion?()
        }
    }

    /// Removes the virtual display whoever holds it, after every change queued before, and
    /// waits until the main display is back. `completion` runs on the controller's queue.
    func releaseAll(completion: @escaping () -> Void) {
        queue.async { [self] in
            tearDown()
            completion()
        }
    }

    /// Runs `body` on the controller's queue once the changes queued before it are done.
    func whenIdle(_ body: @escaping () -> Void) {
        queue.async(execute: body)
    }

    // MARK: On `queue`

    private func ensure(width: Int, height: Int) -> Result<CGDirectDisplayID, Failure> {
        let created = display == nil
        if created {
            // Capture physical display modes before creating the virtual display: macOS
            // remembers the mirror arrangement for our vendor/product/serial and can mirror
            // onto the new display as soon as it comes online, before `arrange` runs.
            savedModes.captureIfNeeded(displays: Self.onlineDisplays(), modeOf: CGDisplayCopyDisplayMode)
            guard let next = makeDisplay() else {
                savedModes.clear()
                return .failure(.unavailable)
            }
            display = next
        }
        // No local strong reference to the display: `tearDown` must be able to drop the last one.
        guard let id = display?.displayID else { return .failure(.unavailable) }
        if created || size.map({ $0 != (width, height) }) ?? true {
            let applied = autoreleasepool { () -> Bool in
                let settings = CGVirtualDisplaySettings()
                settings.hiDPI = 1
                settings.modes = [CGVirtualDisplayMode(width: UInt(width), height: UInt(height), refreshRate: 60)]
                return display?.apply(settings) ?? false
            }
            guard applied else {
                tearDown()
                return .failure(.applyFailed(width: width, height: height))
            }
            size = (width, height)
        }
        if created {
            guard waitUntil({ Self.isOnline(id) }) else {
                tearDown()
                return .failure(.notSettled("display \(id) never came online"))
            }
            arrange(id)
        }
        // A HiDPI display offers its size at 1x and at 2x, and starts at 1x: pick 2x.
        var requested = false
        let settled = waitUntil {
            if !requested, Self.isRetina(id, width: width, height: height) == false {
                requested = Self.selectRetinaMode(id, width: width, height: height)
            }
            let bounds = CGDisplayBounds(id)
            return Int(bounds.width.rounded()) == width && Int(bounds.height.rounded()) == height
                && CGMainDisplayID() == id
                && Self.isRetina(id, width: width, height: height) == true
        }
        guard settled else {
            let bounds = CGDisplayBounds(id)
            let pixels = CGDisplayCopyDisplayMode(id).map { "\($0.pixelWidth)x\($0.pixelHeight)" } ?? "none"
            let detail = "display \(id) is \(Int(bounds.width))x\(Int(bounds.height)) pt, \(pixels) px, "
                + "main display \(CGMainDisplayID()); modes \(Self.modeList(id))"
            // Also a resize: the display may be left at 1x or between sizes, and nothing may
            // capture it until it is verified at 2x again.
            tearDown()
            return .failure(.notSettled(detail))
        }
        return .success(id)
    }

    /// Whether the display's current mode is `width` by `height` points at 2x; nil without a mode.
    private static func isRetina(_ id: CGDirectDisplayID, width: Int, height: Int) -> Bool? {
        guard let mode = CGDisplayCopyDisplayMode(id) else { return nil }
        return mode.width == width && mode.height == height
            && mode.pixelWidth == width * 2 && mode.pixelHeight == height * 2
    }

    private static func allModes(_ id: CGDirectDisplayID) -> [CGDisplayMode] {
        let options = [kCGDisplayShowDuplicateLowResolutionModes: kCFBooleanTrue] as CFDictionary
        return (CGDisplayCopyAllDisplayModes(id, options) as? [CGDisplayMode]) ?? []
    }

    /// Switches to the 2x mode of `width` by `height` points. False while the display does not
    /// list it yet.
    private static func selectRetinaMode(_ id: CGDirectDisplayID, width: Int, height: Int) -> Bool {
        guard let mode = allModes(id).first(where: {
            $0.width == width && $0.height == height && $0.pixelWidth == width * 2 && $0.pixelHeight == height * 2
        }) else { return false }
        let status = CGDisplaySetDisplayMode(id, mode, nil)
        if status != .success { connLog("virtual display \(id): setting the 2x mode failed (CGError \(status.rawValue))") }
        return status == .success
    }

    private static func modeList(_ id: CGDirectDisplayID) -> String {
        allModes(id).map { "\($0.width)x\($0.height)@\($0.pixelWidth)x\($0.pixelHeight)" }.joined(separator: " ")
    }

    private func makeDisplay() -> CGVirtualDisplay? {
        let descriptor = CGVirtualDisplayDescriptor()
        descriptor.queue = queue
        descriptor.name = "Remote Control"
        descriptor.maxPixelsWide = Self.maxPixelsWide
        descriptor.maxPixelsHigh = Self.maxPixelsHigh
        // About 110 points per inch, like a Retina laptop panel.
        let mmPerPoint = 25.4 / 110
        descriptor.sizeInMillimeters = CGSize(
            width: Double(Self.maxPixelsWide / 2) * mmPerPoint,
            height: Double(Self.maxPixelsHigh / 2) * mmPerPoint
        )
        descriptor.vendorID = Self.vendorID
        descriptor.productID = Self.productID
        descriptor.serialNum = Self.serialNumber
        descriptor.terminationHandler = { [weak self] _, _ in
            // On `queue`: the window server ended the display.
            connLog("virtual display terminated by the system")
            guard let self else { return }
            let restore = self.savedModes.take()
            self.forget()
            self.restoreModes(restore)
        }
        return CGVirtualDisplay(descriptor: descriptor)
    }

    /// Puts the virtual display at (0, 0), so it is the main display, keeps it out of any
    /// mirror set, and has every other display mirror it.
    private func arrange(_ id: CGDirectDisplayID) {
        let others = Self.onlineDisplays().filter { $0 != id }
        var config: CGDisplayConfigRef?
        guard CGBeginDisplayConfiguration(&config) == .success, let config else {
            connLog("virtual display: could not begin a display configuration")
            return
        }
        var status = CGConfigureDisplayMirrorOfDisplay(config, id, kCGNullDirectDisplay)
        if status == .success { status = CGConfigureDisplayOrigin(config, id, 0, 0) }
        for other in others where status == .success {
            status = CGConfigureDisplayMirrorOfDisplay(config, other, id)
        }
        guard status == .success else {
            connLog("virtual display: arranging failed (CGError \(status.rawValue))")
            CGCancelDisplayConfiguration(config)
            return
        }
        let completed = CGCompleteDisplayConfiguration(config, .forSession)
        if completed != .success {
            connLog("virtual display: arranging failed (CGError \(completed.rawValue))")
        }
    }

    private func tearDown() {
        guard let id = display?.displayID else {
            forget()
            return
        }
        let restore = savedModes.take()
        let started = Date()
        // Dropping the last reference removes the display from the window server.
        autoreleasepool { display = nil }
        forget()
        let gone = waitUntil { !Self.isOnline(id) && CGMainDisplayID() != id }
        let millis = Int(Date().timeIntervalSince(started) * 1000)
        if gone {
            connLog("virtual display \(id) released in \(millis) ms; main display \(CGMainDisplayID())")
        } else {
            connLog("virtual display \(id) is still online \(millis) ms after release")
        }
        restoreModes(restore)
    }

    /// Gives each display that mirrored the virtual one its mode back, if leaving the mirror
    /// set did not.
    private func restoreModes(_ displays: [SavedDisplayModes<CGDisplayMode>.Entry]) {
        for entry in displays {
            guard Self.isOnline(entry.id) else { continue }
            if let current = CGDisplayCopyDisplayMode(entry.id),
               current.pixelWidth == entry.mode.pixelWidth,
               current.pixelHeight == entry.mode.pixelHeight,
               current.width == entry.mode.width,
               current.height == entry.mode.height {
                continue
            }
            let status = CGDisplaySetDisplayMode(entry.id, entry.mode, nil)
            connLog("display \(entry.id): restored \(entry.mode.width)x\(entry.mode.height) pt (CGError \(status.rawValue))")
        }
    }

    private func forget() {
        display = nil
        owner = nil
        size = nil
        savedModes.clear()
    }

    /// Polls `condition` until it holds or `settleTimeout` passes.
    private func waitUntil(_ condition: () -> Bool) -> Bool {
        let deadline = Date().addingTimeInterval(Self.settleTimeout)
        while true {
            if condition() { return true }
            if Date() >= deadline { return false }
            Thread.sleep(forTimeInterval: Self.pollInterval)
        }
    }

    private static func onlineDisplays() -> [CGDirectDisplayID] {
        var count: UInt32 = 0
        guard CGGetOnlineDisplayList(0, nil, &count) == .success, count > 0 else { return [] }
        var ids = [CGDirectDisplayID](repeating: 0, count: Int(count))
        guard CGGetOnlineDisplayList(count, &ids, &count) == .success else { return [] }
        return Array(ids.prefix(Int(count)))
    }

    private static func isOnline(_ id: CGDirectDisplayID) -> Bool {
        onlineDisplays().contains(id)
    }
}
