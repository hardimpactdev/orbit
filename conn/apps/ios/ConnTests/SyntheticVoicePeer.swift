import Synchronization
@preconcurrency import WebRTC

// The other side of a voice call, in the test's own process: a real WebRTC peer that answers the
// app's offer over loopback, on an audio device that makes and measures tones
// (`SyntheticAudioDevice`). No microphone and no speaker is involved. ConnTests and ConnUITests
// share it.

/// Codex's end of the call. It speaks, listens, and stops speaking when it hears the caller.
final class SyntheticVoicePeer: NSObject, RTCPeerConnectionDelegate, RTCDataChannelDelegate, @unchecked Sendable {
    struct Failed: Error {}

    let device = SyntheticAudioDevice()
    private let webRTC: RTCPeerConnectionFactory
    private let peer: RTCPeerConnection
    private let channels = Mutex<[RTCDataChannel]>([])
    private let interrupted = Mutex(0)
    private static let constraints = RTCMediaConstraints(mandatoryConstraints: nil, optionalConstraints: nil)

    /// Labels of the data channels the caller opened.
    var channelLabels: [String] { channels.withLock { $0.map(\.label) } }
    /// How often the caller's voice made it stop speaking.
    var interruptions: Int { interrupted.withLock { $0 } }

    override init() {
        webRTC = RTCPeerConnectionFactory(encoderFactory: nil, decoderFactory: nil, audioDevice: device)
        let configuration = RTCConfiguration()
        configuration.sdpSemantics = .unifiedPlan
        peer = webRTC.peerConnection(with: configuration, constraints: Self.constraints, delegate: nil)!
        super.init()
        peer.delegate = self
        peer.add(webRTC.audioTrack(withTrackId: "codex"), streamIds: ["codex"])
        // Server-side voice detection: a fifth of a second of speech interrupts the answer.
        let tones = Mutex(0)
        device.onTone.withLock { $0 = { [weak self] in
            guard let self, device.speaking else { return }
            let count = tones.withLock { tones in
                tones += 1
                return tones
            }
            guard count >= 20 else { return }
            tones.withLock { $0 = 0 }
            device.speaking = false
            interrupted.withLock { $0 += 1 }
        } }
    }

    func answer(_ offer: String) async throws -> String {
        try await done { self.peer.setRemoteDescription(RTCSessionDescription(type: .offer, sdp: offer), completionHandler: $0) }
        let sdp: String = try await withCheckedThrowingContinuation { continuation in
            peer.answer(for: Self.constraints) { description, _ in
                continuation.resume(with: description.map { .success($0.sdp) } ?? .failure(Failed()))
            }
        }
        try await done { self.peer.setLocalDescription(RTCSessionDescription(type: .answer, sdp: sdp), completionHandler: $0) }
        for _ in 0..<250 where peer.iceGatheringState != .complete { try await Task.sleep(for: .milliseconds(20)) }
        guard let local = peer.localDescription?.sdp else { throw Failed() }
        return local
    }

    private func done(_ set: (@escaping @Sendable (Error?) -> Void) -> Void) async throws {
        try await withCheckedThrowingContinuation { (continuation: CheckedContinuation<Void, Error>) in
            set { continuation.resume(with: $0 == nil ? .success(()) : .failure(Failed())) }
        }
    }

    func close() {
        peer.close()
        channels.withLock { $0 = [] }
    }

    func peerConnection(_ peerConnection: RTCPeerConnection, didOpen dataChannel: RTCDataChannel) {
        dataChannel.delegate = self
        channels.withLock { $0.append(dataChannel) }
    }

    func dataChannelDidChangeState(_ dataChannel: RTCDataChannel) {}
    func dataChannel(_ dataChannel: RTCDataChannel, didReceiveMessageWith buffer: RTCDataBuffer) {}
    func peerConnection(_ peerConnection: RTCPeerConnection, didChange stateChanged: RTCSignalingState) {}
    func peerConnection(_ peerConnection: RTCPeerConnection, didAdd stream: RTCMediaStream) {}
    func peerConnection(_ peerConnection: RTCPeerConnection, didRemove stream: RTCMediaStream) {}
    func peerConnectionShouldNegotiate(_ peerConnection: RTCPeerConnection) {}
    func peerConnection(_ peerConnection: RTCPeerConnection, didChange newState: RTCIceConnectionState) {}
    func peerConnection(_ peerConnection: RTCPeerConnection, didChange newState: RTCIceGatheringState) {}
    func peerConnection(_ peerConnection: RTCPeerConnection, didGenerate candidate: RTCIceCandidate) {}
    func peerConnection(_ peerConnection: RTCPeerConnection, didRemove candidates: [RTCIceCandidate]) {}
}
