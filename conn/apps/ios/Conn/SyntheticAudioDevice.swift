#if DEBUG && targetEnvironment(simulator)
import AVFoundation
import Synchronization
@preconcurrency import WebRTC

/// A headless audio device for WebRTC: 48 kHz mono in 10 ms steps, on a thread of its own. It makes
/// and measures tones, so tests need no microphone or speaker. The app uses it only in a Debug
/// simulator build with `CONN_TEST_VOICE_AUDIO=synthetic`, where the person speaks all the time.
final class SyntheticAudioDevice: NSObject, RTCAudioDevice, @unchecked Sendable {
    struct Heard {
        /// Steps with a tone in the played audio, in the captured audio, and in both at once.
        var played = 0, captured = 0, overlapped = 0
        /// Steps since the last played tone.
        var silence = 0
    }

    private struct State {
        var playing = false, recording = false, initialized = false, speaking = false
        var starts = 0
        var heard = Heard()
    }

    private static let frames = 480
    private let state = Mutex(State())
    /// Runs after each step that played a tone.
    let onTone = Mutex<(@Sendable () -> Void)?>(nil)

    var heard: Heard { state.withLock { $0.heard } }
    var isRunning: Bool { state.withLock { $0.playing || $0.recording } }
    /// How often the capture was started.
    var captures: Int { state.withLock { $0.starts } }
    var speaking: Bool {
        get { state.withLock { $0.speaking } }
        set { state.withLock { $0.speaking = newValue } }
    }

    // MARK: RTCAudioDevice

    let deviceInputSampleRate = 48_000.0
    let deviceOutputSampleRate = 48_000.0
    let inputIOBufferDuration = 0.01
    let outputIOBufferDuration = 0.01
    let inputNumberOfChannels = 1
    let outputNumberOfChannels = 1
    let inputLatency = 0.0
    let outputLatency = 0.0
    var isInitialized: Bool { state.withLock { $0.initialized } }
    var isPlayoutInitialized: Bool { isInitialized }
    var isRecordingInitialized: Bool { isInitialized }
    var isPlaying: Bool { state.withLock { $0.playing } }
    var isRecording: Bool { state.withLock { $0.recording } }

    func initialize(with delegate: any RTCAudioDeviceDelegate) -> Bool {
        state.withLock { $0.initialized = true }
        let thread = Thread { [weak self] in
            var phase = 0.0
            var next = Date()
            while let self, isInitialized {
                step(delegate, &phase)
                next += 0.01
                Thread.sleep(until: next)
            }
        }
        thread.qualityOfService = .userInteractive
        thread.start()
        return true
    }

    func terminateDevice() -> Bool {
        state.withLock { ($0.initialized, $0.playing, $0.recording) = (false, false, false) }
        return true
    }

    func initializePlayout() -> Bool { true }
    func initializeRecording() -> Bool { true }
    func startPlayout() -> Bool { set { $0.playing = true } }
    func stopPlayout() -> Bool { set { $0.playing = false } }
    func startRecording() -> Bool { set { $0.recording = true; $0.starts += 1 } }
    func stopRecording() -> Bool { set { $0.recording = false } }

    private func set(_ change: (inout State) -> Void) -> Bool {
        state.withLock { change(&$0) }
        return true
    }

    private func step(_ delegate: any RTCAudioDeviceDelegate, _ phase: inout Double) {
        let (playing, recording, speaking) = state.withLock { ($0.playing, $0.recording, $0.speaking) }
        var samples = [Int16](repeating: 0, count: Self.frames)
        var flags = AudioUnitRenderActionFlags()
        var time = AudioTimeStamp()
        func exchange(_ body: (UnsafeMutablePointer<AudioBufferList>) -> Void) {
            samples.withUnsafeMutableBytes { bytes in
                var list = AudioBufferList(mNumberBuffers: 1, mBuffers: AudioBuffer(
                    mNumberChannels: 1, mDataByteSize: UInt32(bytes.count), mData: bytes.baseAddress))
                body(&list)
            }
        }
        var played = false
        if playing {
            exchange { _ = delegate.getPlayoutData(&flags, &time, 0, UInt32(Self.frames), $0) }
            played = samples.contains { abs(Int($0)) > 1000 }
        }
        let captured = recording && speaking
        if recording {
            for index in samples.indices {
                samples[index] = speaking ? Int16(sin(phase) * 12_000) : 0
                phase += 2 * .pi * 440 / deviceInputSampleRate
            }
            exchange { _ = delegate.deliverRecordedData(&flags, &time, 0, UInt32(Self.frames), $0, nil, nil) }
        }
        state.withLock {
            $0.heard.played += played ? 1 : 0
            $0.heard.captured += captured ? 1 : 0
            $0.heard.overlapped += played && captured ? 1 : 0
            $0.heard.silence = played ? 0 : $0.heard.silence + 1
        }
        if played { onTone.withLock { $0 }?() }
    }
}

extension RTCPeerConnectionFactory {
    /// WebRTC on `device` between two peers of this computer, over loopback alone. By default WebRTC
    /// leaves loopback out and uses the computer's network addresses, which on a machine with a VPN or
    /// a firewall need not reach themselves: the peers then never connect.
    static func synthetic(_ device: SyntheticAudioDevice) -> RTCPeerConnectionFactory {
        let made = RTCPeerConnectionFactory(encoderFactory: nil, decoderFactory: nil, audioDevice: device)
        let options = RTCPeerConnectionFactoryOptions()
        options.ignoreLoopbackNetworkAdapter = false
        options.ignoreEthernetNetworkAdapter = true
        options.ignoreWiFiNetworkAdapter = true
        options.ignoreVPNNetworkAdapter = true
        options.ignoreCellularNetworkAdapter = true
        // The system's network monitor does not list loopback, and WebRTC drops what it does not list.
        options.disableNetworkMonitor = true
        made.setOptions(options)
        return made
    }
}
#endif
