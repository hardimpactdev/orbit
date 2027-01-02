import AVFoundation
import Foundation

// The capture of both engines, ported from Operator's iPhone `Recorder`: an AVAudioEngine tap
// converted to 16 kHz mono int16. Every chunk goes to a WAV file on disk, which the device engine
// transcribes at the stop. The Operator engine also streams each chunk and uploads the file only if
// the stream fails. The audio engine starts off the main thread, so the tap never waits for the
// audio session, the microphone or the network.
//
// The `audio` background mode keeps a running capture alive while the iPhone is locked. Nothing here
// follows the app's scene phase: only `start` opens the microphone, and only an interruption that
// ended with iOS's permission, or a new input route, opens it again.

// MARK: WAV file

enum WavFile {
    static let headerBytes = 44

    /// A 16 kHz mono 16-bit PCM header for `sampleCount` samples.
    static func header(sampleCount: Int, rate: Int = Int(StreamProtocol.rate)) -> Data {
        var data = Data()
        func append<T: FixedWidthInteger>(_ value: T) {
            withUnsafeBytes(of: value.littleEndian) { data.append(contentsOf: $0) }
        }
        let bytes = UInt32(truncatingIfNeeded: sampleCount * 2)
        data.append(Data("RIFF".utf8)); append(36 &+ bytes)
        data.append(Data("WAVEfmt ".utf8)); append(UInt32(16)); append(UInt16(1)); append(UInt16(1))
        append(UInt32(rate)); append(UInt32(rate * 2)); append(UInt16(2)); append(UInt16(16))
        data.append(Data("data".utf8)); append(bytes)
        return data
    }
}

/// Appends samples to a WAV file as they arrive; the header is fixed when it closes.
final class PCMFileWriter: @unchecked Sendable {
    let url: URL
    private let queue = DispatchQueue(label: "dev.hardimpact.conn.ios.dictation.file")
    private var handle: FileHandle?
    private var samples = 0

    init() throws {
        url = FileManager.default.temporaryDirectory.appending(path: "conn-dictation-\(UUID().uuidString).wav")
        guard FileManager.default.createFile(atPath: url.path, contents: WavFile.header(sampleCount: 0)) else {
            throw VoiceError("Conn could not start recording.")
        }
        let handle = try FileHandle(forWritingTo: url)
        try handle.seekToEnd()
        self.handle = handle
    }

    func append(_ chunk: [Int16]) {
        queue.async { [self] in
            guard let handle else { return }
            let data = chunk.withUnsafeBytes { Data($0) }
            try? handle.write(contentsOf: data)
            samples += chunk.count
        }
    }

    /// Writes the header and closes the file. Waits for the queued writes.
    func close() -> URL {
        queue.sync {
            if let handle {
                try? handle.seek(toOffset: 0)
                try? handle.write(contentsOf: WavFile.header(sampleCount: samples))
                try? handle.close()
            }
            handle = nil
        }
        return url
    }

    func discard() {
        queue.sync {
            try? handle?.close()
            handle = nil
        }
        try? FileManager.default.removeItem(at: url)
    }
}

// MARK: Microphone

/// What iOS tells about an open microphone.
enum MicrophoneEvent: Equatable, Sendable {
    /// A call, Siri or another app took the audio session.
    case interrupted
    /// The interruption is over. The recording goes on only when iOS recommends it.
    case interruptionEnded(mayResume: Bool)
    /// iOS stopped the audio engine for a new input route, such as AirPods.
    case routeChanged
}

/// The audio hardware of one recording. `StreamRecorder` decides when it runs; tests replace it.
protocol DictationMicrophone: AnyObject, Sendable {
    var isRunning: Bool { get }
    /// `handler` can run on any thread.
    func observe(_ handler: @escaping @Sendable (MicrophoneEvent) -> Void)
    /// Starts, or starts again. `sink` gets each chunk in order on the audio thread.
    func open(_ sink: @escaping @Sendable ([Int16]) -> Void) throws
    func pause()
    /// Stops and gives the audio session back.
    func close()
}

/// The tap's converter, boxed so the audio callback can hold it.
private final class ConverterBox: @unchecked Sendable {
    let converter: AVAudioConverter
    init(_ converter: AVAudioConverter) { self.converter = converter }
}

/// The iPhone's microphone. `open`, `pause` and `close` run on the recorder's audio queue.
final class EngineMicrophone: DictationMicrophone, @unchecked Sendable {
    private let engine = AVAudioEngine()
    private let voice: VoiceEngine
    private var observers: [NSObjectProtocol] = []
    private let format = AVAudioFormat(commonFormat: .pcmFormatInt16, sampleRate: StreamProtocol.rate, channels: 1, interleaved: false)!

    init(voice: VoiceEngine) { self.voice = voice }

    deinit {
        for observer in observers { NotificationCenter.default.removeObserver(observer) }
    }

    var isRunning: Bool { engine.isRunning }

    func observe(_ handler: @escaping @Sendable (MicrophoneEvent) -> Void) {
        let center = NotificationCenter.default
        observers.append(center.addObserver(forName: .AVAudioEngineConfigurationChange, object: engine, queue: nil) { _ in
            handler(.routeChanged)
        })
        observers.append(center.addObserver(forName: AVAudioSession.didBecomeInactiveNotification, object: nil, queue: nil) { note in
            // `.app` is Conn's own deactivation at a stop.
            let context = note.userInfo?[AVAudioSession.deactivationContextKey] as? AVAudioSession.DeactivationContext
            if context?.source == .system { handler(.interrupted) }
        })
        observers.append(center.addObserver(forName: AVAudioSession.resumptionRecommendationNotification, object: nil, queue: nil) { note in
            let context = note.userInfo?[AVAudioSession.resumptionContextKey] as? AVAudioSession.ResumptionContext
            handler(.interruptionEnded(mayResume: context?.recommendation == .shouldResume))
        })
    }

    /// Also restarts a stopped engine: the input's format can differ after a route change.
    func open(_ sink: @escaping @Sendable ([Int16]) -> Void) throws {
        try setCategory()
        try AVAudioSession.sharedInstance().setActive(true)
        let input = engine.inputNode
        let inputFormat = input.outputFormat(forBus: 0)
        guard inputFormat.sampleRate > 0, inputFormat.channelCount > 0,
              let converter = AVAudioConverter(from: inputFormat, to: format) else {
            throw VoiceError("No microphone input is available.")
        }
        let box = ConverterBox(converter)
        input.removeTap(onBus: 0)
        input.installTap(onBus: 0, bufferSize: 1024, format: inputFormat) { [weak self] buffer, _ in
            guard let chunk = self?.convert(buffer, box.converter) else { return }
            sink(chunk)
        }
        engine.prepare()
        try engine.start()
    }

    func pause() { engine.stop() }

    func close() {
        engine.inputNode.removeTap(onBus: 0)
        engine.stop()
        try? AVAudioSession.sharedInstance().setActive(false, options: .notifyOthersOnDeactivation)
    }

    /// The device engine silences other audio while it records. The Operator engine uses the same
    /// session as Operator's iPhone app, so Bluetooth and the speaker behave the same.
    private func setCategory() throws {
        let session = AVAudioSession.sharedInstance()
        switch voice {
        case .device:
            try session.setCategory(.record, mode: .default, options: [.allowBluetoothHFP])
        case .operator:
            let options: AVAudioSession.CategoryOptions = [.mixWithOthers, .defaultToSpeaker, .allowBluetoothHFP]
            if session.category != .playAndRecord || session.mode != .default || session.categoryOptions != options {
                try session.setCategory(.playAndRecord, mode: .default, options: options)
            }
            if !session.allowHapticsAndSystemSoundsDuringRecording {
                try session.setAllowHapticsAndSystemSoundsDuringRecording(true)
            }
        }
    }

    private func convert(_ buffer: AVAudioPCMBuffer, _ converter: AVAudioConverter) -> [Int16]? {
        let capacity = AVAudioFrameCount(Double(buffer.frameLength) * StreamProtocol.rate / buffer.format.sampleRate) + 16
        guard let output = AVAudioPCMBuffer(pcmFormat: format, frameCapacity: capacity) else { return nil }
        var fed = false
        var error: NSError?
        converter.convert(to: output, error: &error) { _, status in
            if fed { status.pointee = .noDataNow; return nil }
            fed = true
            status.pointee = .haveData
            return buffer
        }
        guard error == nil, let channel = output.int16ChannelData?[0], output.frameLength > 0 else { return nil }
        return Array(UnsafeBufferPointer(start: channel, count: Int(output.frameLength)))
    }
}

/// Runs one recording's microphone from the tap to the stop, through locks and interruptions.
final class StreamRecorder: @unchecked Sendable {
    private enum State {
        /// The microphone may run.
        case wanted
        /// Another app has the microphone. Only iOS's permission to resume leads back to `wanted`.
        case interrupted
        /// Finished or cancelled. Nothing leads out of it.
        case ended
    }

    private let microphone: any DictationMicrophone
    private let timeline: DictationTimeline
    private let sink: @Sendable ([Int16]) -> Void
    /// Goes back once the microphone has closed.
    private let lease: MicrophoneLease
    private let lock = NSLock()
    private var state = State.wanted
    /// Every engine and audio session change runs here, in order: activating the session and
    /// starting the engine takes a noticeable moment (more with Bluetooth).
    private let audioQueue = DispatchQueue(label: "dev.hardimpact.conn.ios.dictation.audio", qos: .userInteractive)

    /// `sink` gets each chunk in order on the audio thread.
    init(microphone: any DictationMicrophone, lease: MicrophoneLease, timeline: DictationTimeline,
         sink: @escaping @Sendable ([Int16]) -> Void) {
        self.microphone = microphone
        self.lease = lease
        self.timeline = timeline
        self.sink = sink
        microphone.observe { [weak self] event in self?.handle(event) }
    }

    /// The composer went away while recording: the microphone must not stay open in the background.
    deinit {
        guard state != .ended else { return }
        audioQueue.async { [microphone, lease] in
            microphone.close()
            lease.release()
        }
    }

    /// Opens the microphone off the main thread; `done` gets the error, or `nil` once it runs.
    func start(_ done: @escaping @Sendable (Error?) -> Void) {
        audioQueue.async { [self] in
            guard isWanted else { return done(nil) }  // stopped or interrupted before it opened
            do {
                try open()
                timeline.mark("microphone-open")
                done(nil)
            } catch {
                done(error)
            }
        }
    }

    /// No more samples reach the sink after this returns; the engine stops in the background.
    func stop() {
        lock.withLock { state = .ended }
        audioQueue.async { [self] in
            microphone.close()
            lease.release()
        }
    }

    private var isWanted: Bool { lock.withLock { state == .wanted } }

    private func change(from old: State, to new: State) -> Bool {
        lock.withLock {
            guard state == old else { return false }
            state = new
            return true
        }
    }

    private func handle(_ event: MicrophoneEvent) {
        switch event {
        case .interrupted:
            guard change(from: .wanted, to: .interrupted) else { return }
            timeline.mark("interrupted")
            audioQueue.async { [self] in microphone.pause() }
        case let .interruptionEnded(mayResume):
            guard mayResume, change(from: .interrupted, to: .wanted) else { return }
            recover()
        case .routeChanged:
            recover()
        }
    }

    private func recover() {
        audioQueue.async { [self] in
            guard isWanted, !microphone.isRunning else { return }
            do {
                try open()
                timeline.mark("microphone-restarted")
            } catch {
                timeline.mark("microphone-restart-failed", error.localizedDescription)
            }
        }
    }

    private func open() throws {
        try microphone.open { [weak self] chunk in self?.receive(chunk) }
    }

    private func receive(_ chunk: [Int16]) {
        // The sink runs under the lock, so `stop` returns only after the last chunk went in.
        lock.withLock {
            guard state != .ended else { return }
            timeline.markOnce("first-audio")
            sink(chunk)
        }
    }
}

// MARK: One dictation's capture

/// The microphone and the file of one dictation, and the stream of an Operator one. Not signed in:
/// it records the same, with no stream, and the stop shows the sign-in hint.
final class DictationCapture: @unchecked Sendable {
    let route: VoiceRoute
    let stream: (any DictationStreaming)?
    private let writer: PCMFileWriter
    private var recorder: StreamRecorder?
    private let lock = NSLock()
    private var total = 0

    init(route: VoiceRoute, microphone: any DictationMicrophone, stream: (any DictationStreaming)?,
         timeline: DictationTimeline, lease: MicrophoneLease) throws {
        self.route = route
        self.stream = stream
        writer = try PCMFileWriter()
        recorder = StreamRecorder(microphone: microphone, lease: lease, timeline: timeline) { [weak self] chunk in self?.receive(chunk) }
    }

    /// Seconds of audio captured so far. Time without audio does not count.
    var seconds: Double { Double(lock.withLock { total }) / StreamProtocol.rate }

    /// Opens the microphone in the background. `done` gets the error if it cannot open.
    func start(_ done: @escaping @Sendable (Error?) -> Void) {
        recorder?.start(done)
    }

    /// Stops the microphone. Returns how many samples were captured; no more come after this.
    func endCapture() -> Int {
        recorder?.stop()
        recorder = nil
        return lock.withLock { total }
    }

    /// The WAV file with every captured sample. Call after `endCapture`.
    func closeFile() -> URL { writer.close() }

    /// Removes the file. Call when the dictation is over.
    func discardFile() { writer.discard() }

    /// Stops everything and removes the file.
    func cancel() {
        recorder?.stop()
        recorder = nil
        stream?.cancel()
        writer.discard()
    }

    private func receive(_ chunk: [Int16]) {
        lock.withLock { total += chunk.count }
        writer.append(chunk)
        stream?.append(chunk)
    }
}
