import CoreGraphics
import Foundation

/// One served connection: its socket, video pipeline and input.
///
/// State lives on `queue`. The reader thread decodes messages and hands them to `queue`, at
/// most `maxPendingMessages` at a time, so a fast peer waits on the socket instead of growing
/// a backlog. Ending the session releases all input, stops capture and closes the socket.
final class Session: VideoSink, @unchecked Sendable {
    static let maxPendingMessages = 64
    static let minStaleErrorGapNanos: UInt64 = 500_000_000

    let id: Int
    let queue: DispatchQueue
    private let pipeline: VideoPipeline
    private let onEnd: (Session) -> Void
    private let pending = DispatchSemaphore(value: Session.maxPendingMessages)
    /// Set once in `init`, then only read.
    private var connection: Connection?

    // Guarded by `queue`.
    private let input = InputInjector()
    private var ended = false
    private var lastStaleError: UInt64?
    private var checkedPostEvents = false

    init(fd: Int32, id: Int, onEnd: @escaping (Session) -> Void) {
        self.id = id
        self.queue = DispatchQueue(label: "dev.hardimpact.orbit.remote-control.helper.session.\(id)", qos: .userInteractive)
        self.pipeline = VideoPipeline(queue: queue, owner: id)
        self.onEnd = onEnd
        pipeline.sink = self
        connection = Connection(
            fd: fd,
            id: id,
            onFrame: { [weak self] frame in self?.received(frame) },
            onClose: { [weak self] reason in
                guard let self else { return }
                self.queue.async { self.end(reason: reason) }
            },
            onBackpressure: { [weak self] in
                guard let self else { return }
                self.queue.async { self.pipeline.requestKeyframe() }
            }
        )
    }

    /// Starts the socket threads, then sends `hello`, `config`, `avcC` and an IDR.
    func start() {
        connection?.start()
        queue.async { [self] in
            guard !ended else { return }
            send(helloMessage())
            let captureAllowed = CGPreflightScreenCaptureAccess()
            pipeline.start(captureAllowed: captureAllowed)
            if !captureAllowed {
                connLog("connection #\(id): Screen Recording is not granted; serving input and clipboard only")
                send(.error(
                    code: "screen_capture_denied",
                    message: "Screen Recording is not granted to Remote Control"
                ))
            }
        }
    }

    /// Ends the session and waits until its input is released. Never call it on `queue`.
    func terminateNow(reason: String) {
        queue.sync { end(reason: reason) }
    }

    // MARK: VideoSink

    func pipelineSend(_ message: HelperMessage) {
        // Pointer coordinates are normalized to the display this epoch captures.
        if case let .config(config) = message {
            input.displayID = config.displayID
        }
        connection?.sendJSON(message)
    }

    func pipelineSend(_ kind: Connection.Kind, frame: Data) {
        connection?.send(kind, frame: frame)
    }

    func pipelineFailed(_ reason: String) {
        // Not inside the pipeline's own call: ending the session stops the pipeline.
        queue.async { [self] in end(reason: "video failed: \(reason)") }
    }

    func pipelineDisplayWillChange() {
        // Nothing stays held across a layout change: a drag or key aimed at the old display
        // would otherwise finish on the new one.
        input.releaseAll()
    }

    // MARK: Messages

    /// On the reader thread.
    private func received(_ frame: FrameDecoder.Frame) {
        guard frame.tag == .json else {
            // The server sends only JSON; video tags are known but meaningless here.
            return
        }
        let message: ClientMessage
        do {
            message = try JSONDecoder().decode(ClientMessage.self, from: frame.payload)
        } catch {
            // Do not echo the payload: it may hold typed text or clipboard contents.
            send(.error(code: "bad_message", message: "could not decode a message"))
            return
        }
        pending.wait()
        queue.async { [self] in
            defer { pending.signal() }
            handle(message)
        }
    }

    private func handle(_ message: ClientMessage) {
        guard !ended else { return }
        switch message {
        case let .configure(request):
            input.releaseAll()
            pipeline.reconfigure(request)
        case .requestKeyframe:
            pipeline.requestKeyframe()
        case let .pointer(event):
            guard acceptEpoch(event.epoch) else { return }
            perform { try input.pointer(event) }
        case let .key(event):
            guard acceptEpoch(event.epoch) else { return }
            perform { try input.key(event) }
        case let .rawKey(event):
            guard acceptEpoch(event.epoch) else { return }
            perform { try input.rawKey(event) }
        case let .text(epoch, text):
            guard acceptEpoch(epoch) else { return }
            perform { try input.text(text) }
        case .releaseAll:
            input.releaseAll()
        case let .setClipboard(text):
            Clipboard.set(text) { [weak self] error in
                if let error {
                    self?.send(.error(code: error.code, message: error.message))
                } else {
                    self?.send(.clipboardAck)
                }
            }
        case .getClipboard:
            Clipboard.get { [weak self] text in
                self?.send(.clipboard(text: text))
            }
        case .claimControl:
            break // Legacy no-op: Remote Control's one viewer always controls.
        case let .ping(ts):
            send(.pong(ts: ts))
        case .pause:
            // Nothing stays held while nobody watches.
            input.releaseAll()
            pipeline.pause()
        case .resume:
            pipeline.resume()
        }
    }

    /// Input from another epoch was aimed at another geometry: release everything, drop it,
    /// and say so (at most each 500 ms, since a burst usually follows). While the display
    /// changes, every epoch is about to be stale: input is dropped quietly until the new
    /// `config` is out, and while video is paused.
    private func acceptEpoch(_ epoch: UInt64) -> Bool {
        guard pipeline.admitsInput else {
            input.releaseAll()
            return false
        }
        guard epoch != pipeline.epoch else { return true }
        input.releaseAll()
        let now = DispatchTime.now().uptimeNanoseconds
        if lastStaleError.map({ now &- $0 >= Self.minStaleErrorGapNanos }) ?? true {
            lastStaleError = now
            send(.error(
                code: "stale_epoch",
                message: "input for epoch \(epoch); the current epoch is \(pipeline.epoch)"
            ))
        }
        return false
    }

    private func perform(_ body: () throws -> Void) {
        if !checkedPostEvents {
            checkedPostEvents = true
            if !CGPreflightPostEventAccess() {
                send(.error(
                    code: "post_events_denied",
                    message: "Remote Control may not post events; grant Accessibility in System Settings"
                ))
            }
        }
        do {
            try body()
        } catch let error as InputError {
            input.releaseAll()
            send(.error(code: error.code, message: error.message))
        } catch {
            input.releaseAll()
            send(.error(code: "input_failed", message: String(describing: error)))
        }
    }

    // MARK: Lifecycle

    private func end(reason: String) {
        guard !ended else { return }
        ended = true
        input.releaseAll()
        pipeline.stop()
        connection?.close(reason: reason)
        connLog("connection #\(id) ended: \(reason)")
        onEnd(self)
    }

    private func send(_ message: HelperMessage) {
        connection?.sendJSON(message)
    }

    private func helloMessage() -> HelperMessage {
        .hello(
            tcc: Permissions.tcc(),
            screenLocked: Permissions.screenLocked(),
            secureInput: Permissions.secureInput(),
            controlGranted: false,
            display: DisplayGeometry.main()?.info
        )
    }
}
