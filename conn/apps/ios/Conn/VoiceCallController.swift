import AVFoundation
import Foundation
import Observation

/// What a voice call reaches outside its thread. Tests replace the hardware.
@MainActor
struct VoiceCallEnvironment {
    var permission: () -> AVAudioApplication.recordPermission = { AVAudioApplication.shared.recordPermission }
    var requestPermission: () async -> Bool = { await AVAudioApplication.requestRecordPermission() }
    var microphone = MicrophoneAccess.shared
    var audio: () -> any VoiceAudio = { SystemVoiceAudio() }
    var media: (@escaping @Sendable () -> Void) throws -> any VoiceMedia = { try RealtimePeer(changed: $0) }
    /// The server refuses a call without an answer after 30 seconds; this is for a silent one.
    var answerLimit = Duration.seconds(45)
    var connectLimit = Duration.seconds(20)
    var reconnectLimit = Duration.seconds(8)
}

/// One store's live call with Codex on an existing thread, from the tap on the phone to the
/// released microphone. The store starts it on its own connection (`CoreStore.startVoiceCall`)
/// and ends it with the thread, the connection or the foreground.
///
/// Every way out goes through `finish`. It counts the call out first, so a late permission, offer,
/// answer or peer event of an ended call finds another generation and does nothing. The microphone
/// is free at once; the thread is free when the server has ended the call too (`isEnding`).
@MainActor @Observable
final class VoiceCallController {
    enum Phase: Equatable {
        case idle
        /// From the tap until audio can flow.
        case connecting
        case connected
        /// The peer stopped answering after it was connected.
        case reconnecting
    }

    private(set) var phase = Phase.idle
    /// The thread of the call, or of the notice it left.
    private(set) var threadId: String?
    /// Why the last call did not start or ended by itself.
    private(set) var notice: String?
    private(set) var connectedAt: Date?
    /// The connection whose server turned out to have no voice calls.
    private(set) var unsupportedConnection: UInt64?

    /// Calls that are over here while the server still closes them, by thread. Codex may need some
    /// seconds for the last words. Until then the server refuses messages and calls on the thread.
    private var ending: [String: Ending] = [:]

    private struct Ending {
        let call: VoiceCall
        let connection: UInt64?
    }

    func isEnding(on thread: String) -> Bool { ending[thread] != nil }

    var isActive: Bool { phase != .idle }
    func isActive(on thread: String) -> Bool { isActive && threadId == thread }

    @ObservationIgnored private let environment: VoiceCallEnvironment
    @ObservationIgnored private var generation = 0
    @ObservationIgnored private var connection: UInt64?
    @ObservationIgnored private var signaling: VoiceCall?
    @ObservationIgnored private var answered = false
    @ObservationIgnored private var media: (any VoiceMedia)?
    @ObservationIgnored private var audio: (any VoiceAudio)?
    @ObservationIgnored private var lease: MicrophoneLease?
    @ObservationIgnored private var deadline: Task<Void, Never>?
    @ObservationIgnored private var releasing: Task<Void, Never>?
    /// The audio session changes run here, in order: each takes a noticeable moment.
    private static let audioQueue = DispatchQueue(label: "dev.hardimpact.conn.ios.voice-call.audio", qos: .userInitiated)

    init(environment: VoiceCallEnvironment = VoiceCallEnvironment()) { self.environment = environment }

    /// Starts one call. `signal` sends the offer on the connection the call belongs to.
    func start(thread: String, connection: UInt64, signal: @escaping @MainActor (String) throws -> VoiceCall) {
        guard phase == .idle, !isEnding(on: thread), unsupportedConnection != connection else { return }
        generation += 1
        phase = .connecting
        threadId = thread
        notice = nil
        self.connection = connection
        let id = generation
        Task { await run(id, connection: connection, signal: signal) }
    }

    /// Hangs up. The thread keeps what was said.
    func hangUp() { finish(nil) }

    /// Ends the call on `thread`, or whatever call there is, with why.
    func end(on thread: String? = nil, because reason: String? = nil) {
        guard thread == nil || thread == threadId else { return }
        finish(reason)
        if reason == nil { notice = nil }
    }

    /// The store left its server: the thread ids of its calls mean nothing on the next one.
    func leaveServer() {
        end()
        ending = [:]
    }

    /// The store's connection changed: a call lives only on the one it started on.
    func connectionChanged(to current: UInt64?) {
        ending = ending.filter { $0.value.connection == current }
        guard isActive, connection != current else { return }
        // The server ended the call with the connection: there is nothing to stop.
        signaling = nil
        finish(Text.disconnected)
    }

    func dismissNotice() { notice = nil }

    /// Resolves once the last call gave the microphone back.
    func released() async { await releasing?.value }

    // MARK: The call

    private func run(_ id: Int, connection: UInt64, signal: @MainActor (String) throws -> VoiceCall) async {
        await releasing?.value
        guard generation == id else { return }
        let allowed = switch environment.permission() {
        case .granted: true
        case .undetermined: await environment.requestPermission()
        default: false
        }
        guard generation == id else { return }
        guard allowed else { return finish(Text.denied) }
        guard let lease = environment.microphone.take(.call) else { return finish(Text.microphoneInUse) }
        self.lease = lease
        let audio = environment.audio()
        self.audio = audio
        let heard: @Sendable (VoiceAudioEvent) -> Void = { [weak self] event in
            Task { @MainActor in self?.audioChanged(event, id) }
        }
        do {
            try await Self.onAudioQueue { try audio.activate(heard) }
            // A call that ended meanwhile queued its release behind the activation.
            guard generation == id else { return }
            let media = try environment.media { [weak self] in Task { @MainActor in self?.mediaChanged(id) } }
            self.media = media
            let offer = try await media.offer()
            guard generation == id else { return }
            let call = try signal(offer)
            signaling = call
            arm(environment.answerLimit, Text.notConnected, id)
            await follow(call, id)
        } catch {
            guard generation == id else { return }
            finish((error as? FfiVoiceCallError).map(Text.refused) ?? Text.notConnected)
        }
    }

    /// Reads the server's side of the call to its end, also past the hang-up: until then the
    /// server holds the thread.
    private func follow(_ call: VoiceCall, _ id: Int) async {
        var message = Text.ended(.closed)
        do {
            reading: while let event = try await call.next() {
                switch event {
                case let .answer(sdp):
                    guard generation == id else { continue }
                    do { try await media?.accept(answer: sdp) } catch {
                        if generation == id { finish(Text.notConnected) }
                        continue
                    }
                    guard generation == id else { continue }
                    answered = true
                    arm(environment.connectLimit, Text.notConnected, id)
                    mediaChanged(id)
                case let .ended(reason):
                    message = Text.ended(reason)
                    break reading
                }
            }
        } catch {
            let error = error as? FfiVoiceCallError ?? .Failed
            if error == .Unavailable, generation == id { unsupportedConnection = connection }
            message = Text.refused(error)
        }
        ending = ending.filter { $0.value.call !== call }
        guard generation == id else { return }
        // The server ended the call: there is nothing to stop.
        signaling = nil
        finish(message)
    }

    private func mediaChanged(_ id: Int) {
        guard generation == id, answered, let media else { return }
        switch media.state {
        case .connecting: break
        case .usable:
            deadline?.cancel()
            if connectedAt == nil { connectedAt = Date() }
            phase = .connected
        case .interrupted:
            guard phase == .connected else { return }
            phase = .reconnecting
            arm(environment.reconnectLimit, Text.peerLost, id)
        case .lost: finish(connectedAt == nil ? Text.notConnected : Text.peerLost)
        }
    }

    private func audioChanged(_ event: VoiceAudioEvent, _ id: Int) {
        guard generation == id else { return }
        finish(event == .interrupted ? Text.interrupted : Text.audioFailed)
    }

    private func arm(_ limit: Duration, _ message: String, _ id: Int) {
        deadline?.cancel()
        deadline = Task { [weak self] in
            try? await Task.sleep(for: limit)
            guard !Task.isCancelled, let self, generation == id else { return }
            finish(message)
        }
    }

    /// The one way out: hangs up once, then releases the track, channel, peer and audio session,
    /// and last the microphone for the next user.
    private func finish(_ message: String?) {
        guard phase != .idle else { return }
        generation += 1
        phase = .idle
        notice = message
        connectedAt = nil
        answered = false
        deadline?.cancel()
        if let signaling, let threadId {
            signaling.stop()
            ending[threadId] = Ending(call: signaling, connection: connection)
        }
        signaling = nil
        connection = nil
        let (media, audio, lease) = (media, audio, lease)
        (self.media, self.audio, self.lease) = (nil, nil, nil)
        guard lease != nil else { return }
        media?.silence()
        releasing = Task {
            try? await Self.onAudioQueue {
                media?.close()
                audio?.deactivate()
                lease?.release()
            }
        }
    }

    private static func onAudioQueue(_ work: @escaping @Sendable () throws -> Void) async throws {
        try await withCheckedThrowingContinuation { (continuation: CheckedContinuation<Void, Error>) in
            audioQueue.async { continuation.resume(with: Result(catching: work)) }
        }
    }
}

extension VoiceCallController {
    /// What the call says when it could not start or ended by itself.
    enum Text {
        static let denied = "Allow microphone access for Conn in Settings to call Codex."
        static let microphoneInUse = "The microphone is in use. Finish dictating, then call again."
        static let notConnected = "The call could not connect. Try again."
        static let peerLost = "The call lost its connection and ended."
        static let disconnected = "The connection to the server was lost, so the call ended."
        static let interrupted = "Another app took the microphone, so the call ended."
        static let audioFailed = "The microphone could not start, so the call ended."
        static let background = "The call ended when you left Conn."
        static let stillEnding = "The call is still ending. Your message stays here. Send it again in a moment."
        static let hangUpFirst = "Hang up before you send. Your message stays here."

        static func ended(_ reason: FfiVoiceCallEnd) -> String? {
            switch reason {
            case .stopped: nil
            case .closed: "Codex ended the call."
            case .failed: "The call failed. Try again."
            case .lost: "This thread’s Codex session stopped, so the call ended."
            }
        }

        static func refused(_ error: FfiVoiceCallError) -> String {
            switch error {
            case .Unavailable: "This server does not support voice calls yet."
            case .Forbidden: "This device may not start voice calls."
            case let .Busy(reason), let .Refused(reason): reason
            case .Disconnected: disconnected
            case .Failed: "The call failed. Try again."
            }
        }
    }
}
