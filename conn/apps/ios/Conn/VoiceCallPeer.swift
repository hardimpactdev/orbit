import AVFoundation
import UIKit
@preconcurrency import WebRTC

// The WebRTC side of a voice call: one audio track each way and Codex's `oai-events` data channel,
// and the audio session they use. `VoiceCallController` decides when they live.
//
// SDP holds ICE credentials: nothing here logs it or puts it into an error.

// MARK: Peer

/// A call's media. Tests replace it, or give the real one a synthetic audio device.
protocol VoiceMedia: AnyObject, Sendable {
    var state: VoiceMediaState { get }
    /// The complete offer, with its candidates: the server takes no trickle ICE.
    func offer() async throws -> String
    func accept(answer: String) async throws
    /// Sends and plays nothing from now on.
    func silence()
    /// Ends the track, the channel and the peer connection. It can block.
    func close()
}

enum VoiceMediaState: Equatable, Sendable {
    case connecting
    /// Audio flows both ways and the events channel is open.
    case usable
    /// The other side stopped answering. It can come back.
    case interrupted
    case lost
}

struct VoiceMediaError: Error {}

final class RealtimePeer: NSObject, VoiceMedia, RTCPeerConnectionDelegate, RTCDataChannelDelegate, @unchecked Sendable {
    static let channelLabel = "oai-events"
    private static let gatheringLimit = Duration.seconds(5)

    private let webRTC: RTCPeerConnectionFactory
    private let peer: RTCPeerConnection
    private let track: RTCAudioTrack
    private let transceiver: RTCRtpTransceiver
    private let channel: RTCDataChannel
    private let changed: @Sendable () -> Void

    /// `changed` runs on a WebRTC thread whenever `state` may differ.
    init(webRTC: RTCPeerConnectionFactory = RealtimePeer.makeWebRTC(), changed: @escaping @Sendable () -> Void) throws {
        let configuration = RTCConfiguration()
        configuration.sdpSemantics = .unifiedPlan
        configuration.bundlePolicy = .maxBundle
        configuration.continualGatheringPolicy = .gatherOnce
        let audio = RTCRtpTransceiverInit()
        audio.direction = .sendRecv
        let track = webRTC.audioTrack(withTrackId: "microphone")
        // Audio and the channel are in place before the offer, so one exchange sets up everything.
        guard let peer = webRTC.peerConnection(with: configuration, constraints: Self.constraints, delegate: nil) else {
            throw VoiceMediaError()
        }
        guard let transceiver = peer.addTransceiver(with: track, init: audio),
              let channel = peer.dataChannel(forLabel: Self.channelLabel, configuration: RTCDataChannelConfiguration()) else {
            peer.close()
            throw VoiceMediaError()
        }
        (self.webRTC, self.peer, self.track) = (webRTC, peer, track)
        (self.transceiver, self.channel, self.changed) = (transceiver, channel, changed)
        super.init()
        peer.delegate = self
        channel.delegate = self
    }

    static func makeWebRTC() -> RTCPeerConnectionFactory {
        #if DEBUG && targetEnvironment(simulator)
        if ProcessInfo.processInfo.environment["CONN_TEST_VOICE_AUDIO"] == "synthetic" {
            let device = SyntheticAudioDevice()
            device.speaking = true
            return .synthetic(device)
        }
        #endif
        // No codec factories: a call has no video.
        return RTCPeerConnectionFactory(encoderFactory: nil, decoderFactory: nil)
    }

    private static var constraints: RTCMediaConstraints {
        RTCMediaConstraints(mandatoryConstraints: nil, optionalConstraints: nil)
    }

    var state: VoiceMediaState {
        switch (peer.connectionState, channel.readyState) {
        case (.failed, _), (.closed, _), (_, .closing), (_, .closed): .lost
        case (.disconnected, _): .interrupted
        case (.connected, .open): .usable
        default: .connecting
        }
    }

    /// Where the connection stands, for a failure message: states only, never SDP or an address.
    var summary: String {
        func name(_ names: [String], _ value: Int) -> String { names.indices.contains(value) ? names[value] : "\(value)" }
        let connection = name(["new", "connecting", "connected", "disconnected", "failed", "closed"], peer.connectionState.rawValue)
        let ice = name(["new", "checking", "connected", "completed", "failed", "disconnected", "closed"], peer.iceConnectionState.rawValue)
        let gathering = name(["new", "gathering", "complete"], peer.iceGatheringState.rawValue)
        let events = name(["connecting", "open", "closing", "closed"], channel.readyState.rawValue)
        return "connection=\(connection) ice=\(ice) gathering=\(gathering) channel=\(events)"
    }

    func offer() async throws -> String {
        let sdp: String = try await withCheckedThrowingContinuation { continuation in
            peer.offer(for: Self.constraints) { description, _ in
                continuation.resume(with: description.map { .success($0.sdp) } ?? .failure(VoiceMediaError()))
            }
        }
        try await apply { [peer] in peer.setLocalDescription(RTCSessionDescription(type: .offer, sdp: sdp), completionHandler: $0) }
        let deadline = ContinuousClock.now + Self.gatheringLimit
        while peer.iceGatheringState != .complete, ContinuousClock.now < deadline {
            try await Task.sleep(for: .milliseconds(20))
        }
        // After the limit the candidates found so far do: one is enough for a public peer.
        guard let local = peer.localDescription?.sdp, local.contains("a=candidate:") else { throw VoiceMediaError() }
        return local
    }

    func accept(answer: String) async throws {
        try await apply { [peer] in peer.setRemoteDescription(RTCSessionDescription(type: .answer, sdp: answer), completionHandler: $0) }
        // An answer that takes or sends no audio is no call, whatever else connects.
        var direction = RTCRtpTransceiverDirection.inactive
        guard transceiver.currentDirection(&direction), direction == .sendRecv else { throw VoiceMediaError() }
    }

    private func apply(_ set: (@escaping @Sendable (Error?) -> Void) -> Void) async throws {
        try await withCheckedThrowingContinuation { (continuation: CheckedContinuation<Void, Error>) in
            // WebRTC's own error can quote the description.
            set { continuation.resume(with: $0 == nil ? .success(()) : .failure(VoiceMediaError())) }
        }
    }

    func silence() {
        track.isEnabled = false
        (transceiver.receiver.track as? RTCAudioTrack)?.isEnabled = false
    }

    func close() {
        peer.delegate = nil
        channel.delegate = nil
        silence()
        channel.close()
        peer.close()
    }

    // MARK: WebRTC events

    func peerConnection(_ peerConnection: RTCPeerConnection, didChange newState: RTCPeerConnectionState) { changed() }
    func dataChannelDidChangeState(_ dataChannel: RTCDataChannel) { changed() }
    /// Codex owns the session: what it reports here also arrives on the thread.
    func dataChannel(_ dataChannel: RTCDataChannel, didReceiveMessageWith buffer: RTCDataBuffer) {}
    func peerConnection(_ peerConnection: RTCPeerConnection, didChange stateChanged: RTCSignalingState) {}
    func peerConnection(_ peerConnection: RTCPeerConnection, didAdd stream: RTCMediaStream) {}
    func peerConnection(_ peerConnection: RTCPeerConnection, didRemove stream: RTCMediaStream) {}
    func peerConnectionShouldNegotiate(_ peerConnection: RTCPeerConnection) {}
    func peerConnection(_ peerConnection: RTCPeerConnection, didChange newState: RTCIceConnectionState) {}
    func peerConnection(_ peerConnection: RTCPeerConnection, didChange newState: RTCIceGatheringState) {}
    func peerConnection(_ peerConnection: RTCPeerConnection, didGenerate candidate: RTCIceCandidate) {}
    func peerConnection(_ peerConnection: RTCPeerConnection, didRemove candidates: [RTCIceCandidate]) {}
    func peerConnection(_ peerConnection: RTCPeerConnection, didOpen dataChannel: RTCDataChannel) {}
}

// MARK: Audio session

enum VoiceAudioEvent: Equatable, Sendable {
    /// A phone call, Siri or another app took the audio session.
    case interrupted
    /// The microphone or the speaker did not start.
    case failed
}

/// The audio session of one call. Both functions can block.
protocol VoiceAudio: AnyObject, Sendable {
    /// `handler` can run on any thread.
    func activate(_ handler: @escaping @Sendable (VoiceAudioEvent) -> Void) throws
    func deactivate()
}

/// The iPhone's audio session for WebRTC: both directions with echo cancellation, on the speaker
/// unless a headset is connected.
final class SystemVoiceAudio: NSObject, VoiceAudio, RTCAudioSessionDelegate, @unchecked Sendable {
    private let session = RTCAudioSession.sharedInstance()
    private var observers: [NSObjectProtocol] = []
    private var handler: (@Sendable (VoiceAudioEvent) -> Void)?
    private var active = false

    func activate(_ handler: @escaping @Sendable (VoiceAudioEvent) -> Void) throws {
        self.handler = handler
        Self.keepOutOfOtherAudio(session)
        session.add(self)
        let center = NotificationCenter.default
        observers.append(center.addObserver(forName: AVAudioSession.didBecomeInactiveNotification, object: nil, queue: nil) { note in
            // `.app` is Conn's own deactivation.
            let context = note.userInfo?[AVAudioSession.deactivationContextKey] as? AVAudioSession.DeactivationContext
            if context?.source == .system { handler(.interrupted) }
        })
        observers.append(center.addObserver(forName: AVAudioSession.mediaServicesWereResetNotification, object: nil, queue: nil) { _ in
            handler(.failed)
        })
        let configuration = RTCAudioSessionConfiguration.webRTC()
        configuration.category = AVAudioSession.Category.playAndRecord.rawValue
        configuration.mode = AVAudioSession.Mode.voiceChat.rawValue
        configuration.categoryOptions = [.allowBluetoothHFP, .defaultToSpeaker]
        RTCAudioSessionConfiguration.setWebRTC(configuration)
        // WebRTC opens the microphone only while the call has the session.
        session.useManualAudio = true
        session.isAudioEnabled = false
        session.lockForConfiguration()
        defer { session.unlockForConfiguration() }
        try session.setConfiguration(configuration, active: true)
        active = true
        session.isAudioEnabled = true
    }

    func deactivate() {
        for observer in observers { NotificationCenter.default.removeObserver(observer) }
        observers = []
        session.remove(self)
        session.isAudioEnabled = false
        guard active else { return }
        active = false
        session.lockForConfiguration()
        defer { session.unlockForConfiguration() }
        try? session.setActive(false)
    }

    func audioSession(_ audioSession: RTCAudioSession, audioUnitStartFailedWithError error: Error) { handler?(.failed) }

    /// WebRTC's shared session lives on after a call and turns the app's audio session off when an
    /// interruption ends or the app comes back. That would stop a dictation. A call ends at an
    /// interruption, so WebRTC never needs these.
    static func keepOutOfOtherAudio(_ session: RTCAudioSession) {
        for name in [AVAudioSession.interruptionNotification, AVAudioSession.mediaServicesWereLostNotification,
                     AVAudioSession.mediaServicesWereResetNotification, UIApplication.didBecomeActiveNotification] {
            NotificationCenter.default.removeObserver(session, name: name, object: nil)
        }
    }
}
