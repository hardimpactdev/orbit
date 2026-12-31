import AVFoundation
import AuthenticationServices
import Foundation
import Speech
import SwiftUI
import UIKit

// Dictation, ported from Conn mobile. Both engines record the same way (DictationCapture.swift). On
// this device: transcribe the recorded WAV at the stop with Apple SpeechAnalyzer (iOS 26). On an
// Operator server: stream the audio over a WebSocket while recording (DictationStream.swift) and
// insert the text when the stop's tail arrives; if the stream fails, upload the WAV kept on disk. An
// Operator failure is shown, never retried on the device.

// MARK: Settings and Operator sign-in

/// The saved dictation choice and the Operator sign-in, shared by Settings and the composer.
@MainActor @Observable
final class VoiceSettingsModel {
    static let shared = VoiceSettingsModel()

    private(set) var settings: VoiceSettings
    private(set) var signingIn = false
    var error: String?

    private let sheet = OperatorSignInSheet()

    init(settings: VoiceSettings = VoiceSettingsStore.load()) { self.settings = settings }

    func selectEngine(_ engine: VoiceEngine) {
        settings.engine = engine
        error = VoiceSettingsStore.save(settings) ? nil : "Could not save the transcription choice."
    }

    /// Opens the server's sign-in page and waits until it approves this device, as Operator's own
    /// iPhone app does. Closing the sheet cancels. The token and dictation address are saved.
    func signIn(server entered: String) async {
        guard !signingIn else { return }
        signingIn = true
        error = nil
        defer { signingIn = false }
        do {
            try await runSignIn(entered)
        } catch is CancellationError {
        } catch {
            self.error = error.localizedDescription
        }
    }

    func signOut() async {
        let (server, token) = (settings.server, settings.token)
        settings.token = ""
        settings.account = ""
        settings.speech = ""
        error = VoiceSettingsStore.save(settings) ? nil : "Could not save the sign-out."
        if let request = try? OperatorVoice.signOutRequest(server: server, token: token) {
            _ = try? await URLSession.shared.data(for: request)
        }
    }

    private func runSignIn(_ entered: String) async throws {
        let server = try OperatorVoice.serverURL(entered)
        let name = UIDevice.current.name.trimmingCharacters(in: .whitespacesAndNewlines)
        let started = try await Self.send(
            OperatorVoice.authorizeRequest(
                server: server, deviceName: name.isEmpty ? "Conn" : name, deviceKey: VoiceSettingsStore.deviceKey()
            ),
            host: server.host ?? ""
        )
        let deviceCode = started.json["device_code"] as? String ?? ""
        let page = (started.json["verification_uri_complete"] as? String).flatMap(URL.init(string:))
        guard !deviceCode.isEmpty, let page, page.host == server.host, page.port == server.port else {
            throw VoiceError(
                started.status >= 400
                    ? "The Operator server answered \(started.status)." : "Unexpected answer from the Operator server."
            )
        }
        let interval = max(1, (started.json["interval"] as? Double) ?? 2)
        let expiresAt = Date().addingTimeInterval((started.json["expires_in"] as? Double) ?? 600)

        // The sheet only shows the server's pages; approval is learned by polling, as Operator does.
        let closed = SheetClosed()
        sheet.open(page) { closed.value = true }
        defer { sheet.dismiss() }
        while Date() < expiresAt {
            try await Task.sleep(for: .seconds(interval))
            if closed.value { return }
            let answer = try await Self.send(
                OperatorVoice.tokenRequest(server: server, deviceCode: deviceCode), host: server.host ?? ""
            )
            if let token = answer.json["token"] as? String, !token.isEmpty {
                var next = settings
                next.engine = .operator
                next.server = OperatorVoice.origin(server)
                next.speech = OperatorVoice.speechBase(server: server, openai: answer.json["openai"])
                next.token = token
                next.account = OperatorVoice.account(from: answer.json)
                guard VoiceSettingsStore.save(next) else { throw VoiceError("Could not save the sign-in.") }
                settings = next
                return
            }
            let code = answer.json["error"] as? String ?? ""
            if code == "authorization_pending" || code == "slow_down" { continue }
            throw VoiceError(code == "access_denied" ? "The sign-in was denied." : "The code expired. Sign in again.")
        }
        throw VoiceError("The code expired. Sign in again.")
    }

    private static func send(_ request: URLRequest, host: String) async throws -> (status: Int, json: [String: Any]) {
        do {
            let (data, response) = try await URLSession.shared.data(for: request)
            let json = (try? JSONSerialization.jsonObject(with: data)) as? [String: Any] ?? [:]
            return ((response as? HTTPURLResponse)?.statusCode ?? 0, json)
        } catch is CancellationError {
            throw CancellationError()
        } catch {
            throw VoiceError("The Operator server does not answer at \(host).")
        }
    }
}

@MainActor private final class SheetClosed { var value = false }

/// The browser sheet for the server's login page. It has no callback address: it stays open until
/// the person closes it or sign-in finishes and the app dismisses it.
@MainActor
private final class OperatorSignInSheet: NSObject, ASWebAuthenticationPresentationContextProviding {
    private var session: ASWebAuthenticationSession?

    func open(_ url: URL, onClosed: @escaping @MainActor () -> Void) {
        session?.cancel()
        let session = ASWebAuthenticationSession(url: url, callbackURLScheme: nil) { _, _ in
            Task { @MainActor in onClosed() }
        }
        session.presentationContextProvider = self
        self.session = session
        session.start()
    }

    func dismiss() {
        session?.cancel()
        session = nil
    }

    func presentationAnchor(for session: ASWebAuthenticationSession) -> ASPresentationAnchor {
        let scenes = UIApplication.shared.connectedScenes.compactMap { $0 as? UIWindowScene }
        return scenes.flatMap(\.windows).first(where: \.isKeyWindow) ?? ASPresentationAnchor()
    }
}

// MARK: Transcription

enum VoiceTranscription {
    static func transcribe(_ file: URL, route: VoiceRoute) async throws -> String {
        switch route {
        case .device: return try await OnDeviceTranscriber.transcribe(file)
        case let .operator(speech, token): return try await operatorTranscribe(file, speech: speech, token: token)
        case .needsSignIn: throw VoiceError(OperatorVoice.signInHint)
        }
    }

    private static func operatorTranscribe(_ file: URL, speech: String, token: String) async throws -> String {
        let host = URL(string: speech)?.host ?? speech
        let request = try OperatorVoice.transcriptionRequest(
            speech: speech, token: token, audio: try Data(contentsOf: file), filename: "dictation.wav", contentType: "audio/wav"
        )
        let data: Data
        let response: URLResponse
        do {
            (data, response) = try await URLSession.shared.data(for: request)
        } catch is CancellationError {
            throw CancellationError()
        } catch {
            throw VoiceError("Cannot reach the Operator server at \(host).")
        }
        let status = (response as? HTTPURLResponse)?.statusCode ?? 0
        guard (200..<300).contains(status) else {
            throw VoiceError(OperatorVoice.failureMessage(status: status, data: data))
        }
        return OperatorVoice.transcriptionText(from: data)
    }
}

/// Apple's SpeechAnalyzer (iOS 26) on the recorded file. It tries the person's languages in order.
enum OnDeviceTranscriber {
    static let unavailable = VoiceError(
        "Dictation on this device needs iOS 26 or later, a supported device, and a supported language."
    )

    static var isAvailable: Bool { SpeechTranscriber.isAvailable }

    static func transcribe(_ file: URL) async throws -> String {
        guard isAvailable else { throw unavailable }
        guard await speechAllowed() else {
            throw VoiceError("Allow speech recognition for Conn in Settings to dictate on this device.")
        }
        let preferred = Locale.preferredLanguages.map(Locale.init(identifier:)) + [Locale.current]
        var locale: Locale?
        for candidate in preferred {
            if let supported = await SpeechTranscriber.supportedLocale(equivalentTo: candidate) {
                locale = supported
                break
            }
        }
        guard let locale else { throw VoiceError("Voice transcription does not support any of your languages.") }

        let transcriber = SpeechTranscriber(locale: locale, preset: .transcription)
        do {
            if let download = try await AssetInventory.assetInstallationRequest(supporting: [transcriber]) {
                try await download.downloadAndInstall()
            }
            let analyzer = SpeechAnalyzer(modules: [transcriber])
            let collected = Task { () throws -> String in
                var text = ""
                for try await result in transcriber.results { text += String(result.text.characters) }
                return text
            }
            let audio = try AVAudioFile(forReading: file)
            if let last = try await analyzer.analyzeSequence(from: audio) {
                try await analyzer.finalizeAndFinish(through: last)
            } else {
                await analyzer.cancelAndFinishNow()
            }
            return try await collected.value.trimmingCharacters(in: .whitespacesAndNewlines)
        } catch let error as VoiceError {
            throw error
        } catch is CancellationError {
            throw CancellationError()
        } catch {
            throw VoiceError("Voice transcription failed.")
        }
    }

    private static func speechAllowed() async -> Bool {
        switch SFSpeechRecognizer.authorizationStatus() {
        case .authorized: return true
        case .notDetermined:
            return await withCheckedContinuation { continuation in
                SFSpeechRecognizer.requestAuthorization { continuation.resume(returning: $0 == .authorized) }
            }
        default: return false
        }
    }
}

// MARK: Controller

/// What a dictation reaches outside its composer. Tests replace the hardware and the network.
@MainActor
struct DictationEnvironment {
    var settings: () -> VoiceSettings = { VoiceSettingsModel.shared.settings }
    var permission: () -> AVAudioApplication.recordPermission = { AVAudioApplication.shared.recordPermission }
    var requestPermission: () async -> Bool = { await AVAudioApplication.requestRecordPermission() }
    var microphone: (VoiceEngine) -> any DictationMicrophone = { EngineMicrophone(voice: $0) }
    /// The stream of an Operator dictation. The closure gets the text once at most, when the tail has it.
    var stream: (URLRequest, DictationTimeline, @escaping @Sendable (String) -> Void) -> any DictationStreaming = {
        DictationStream(request: $0, timeline: $1, onEarlyText: $2)
    }
    var transcribe: (URL, VoiceRoute) async throws -> String = { try await VoiceTranscription.transcribe($0, route: $1) }
    var access = MicrophoneAccess.shared
}

/// One composer's dictation: tap to record, stop to transcribe and hand the text back.
///
/// Both engines record at the tap (microphone permission is asked only on first use) into one file;
/// see `DictationCapture`. The Operator engine also streams while recording. The device engine
/// transcribes the file at the stop. The recording is this composer's until `finish` or `cancel`:
/// locking the iPhone and coming back change nothing here.
@MainActor @Observable
final class DictationController {
    enum Phase: Equatable {
        case idle
        case starting
        case recording
        case transcribing
    }

    private(set) var phase = Phase.idle
    var error: String?

    var isActive: Bool { phase != .idle }

    /// Seconds of captured audio: so far while recording, then the finished recording's.
    var recordedSeconds: Double { capture?.seconds ?? finishedSeconds }

    /// The composer's timer, such as `1:05`.
    var elapsed: String {
        let seconds = Int(recordedSeconds)
        return "\(seconds / 60):\(String(format: "%02d", seconds % 60))"
    }

    private let environment: DictationEnvironment
    private var capture: DictationCapture?
    private var finishedSeconds = 0.0
    private var timeline: DictationTimeline?
    private var work: Task<Void, Never>?
    /// Counts dictations, so a late answer of an earlier one never touches the current one.
    private var generation = 0
    private var pendingInsert: (@MainActor (String) -> Void)?
    private var earlyInserted = false

    init(environment: DictationEnvironment = DictationEnvironment()) { self.environment = environment }

    /// Recording starts at once when the microphone is already allowed. Nothing here waits for the
    /// network or the sign-in: an Operator dictation that is not signed in records anyway and shows
    /// the sign-in hint, and the stop ends with that hint.
    func start() {
        guard phase == .idle else { return }
        error = nil
        generation += 1
        finishedSeconds = 0
        let id = generation
        let settings = environment.settings()
        let timeline = DictationTimeline()
        self.timeline = timeline
        timeline.mark("tap", "engine=\(settings.engine.rawValue)")
        if OperatorVoice.route(for: settings) == .needsSignIn { error = OperatorVoice.signInHint }
        switch environment.permission() {
        case .granted:
            beginCapture(settings, timeline)
        case .undetermined:
            phase = .starting
            work = Task {
                let allowed = await environment.requestPermission()
                guard phase == .starting, generation == id else { return }
                guard allowed else {
                    phase = .idle
                    error = Self.microphoneDenied
                    return
                }
                beginCapture(settings, timeline)
            }
        default:
            error = Self.microphoneDenied
        }
    }

    func cancel() {
        work?.cancel()
        work = nil
        generation += 1
        capture?.cancel()
        capture = nil
        pendingInsert = nil
        timeline?.mark("cancelled")
        phase = .idle
    }

    /// Stops recording and transcribes it. `insert` runs on success with the text.
    func finish(insert: @escaping @MainActor (String) -> Void) {
        guard phase == .recording, let capture, let timeline else { return }
        timeline.mark("stop-tapped")
        let samples = capture.endCapture()
        finishedSeconds = capture.seconds
        self.capture = nil
        let id = generation
        timeline.mark("capture-ended", "samples=\(samples) seconds=\(String(format: "%.2f", finishedSeconds))")
        phase = .transcribing
        pendingInsert = insert
        earlyInserted = false
        work = Task {
            defer { Task.detached { capture.discardFile() } }
            await settle(capture, samples: samples, timeline: timeline, generation: id)
        }
    }

    static let microphoneInCall = "Hang up before you dictate."
    private static let microphoneDenied = "Allow microphone access for Conn in Settings to dictate."

    private func beginCapture(_ settings: VoiceSettings, _ timeline: DictationTimeline) {
        let id = generation
        let route = OperatorVoice.route(for: settings)
        guard let lease = environment.access.take(.dictation) else {
            phase = .idle
            error = Self.microphoneInCall
            return
        }
        do {
            var stream: (any DictationStreaming)?
            if case let .operator(speech, token) = route, let request = StreamProtocol.request(speech: speech, token: token) {
                stream = environment.stream(request, timeline) { [weak self] text in
                    Task { @MainActor in self?.receivedEarly(text, generation: id) }
                }
            }
            let capture = try DictationCapture(
                route: route, microphone: environment.microphone(settings.engine), stream: stream, timeline: timeline,
                lease: lease
            )
            self.capture = capture
            phase = .recording
            timeline.mark("recording")
            capture.start { [weak self] failure in
                guard let failure else { return }
                Task { @MainActor in self?.captureFailed(failure, generation: id) }
            }
        } catch {
            phase = .idle
            self.error = (error as? VoiceError)?.message ?? "Conn could not start recording."
        }
    }

    /// The microphone could not open.
    private func captureFailed(_ failure: Error, generation id: Int) {
        guard generation == id, phase == .recording else { return }
        timeline?.mark("microphone-failed", failure.localizedDescription)
        capture?.cancel()
        capture = nil
        phase = .idle
        error = (failure as? VoiceError)?.message ?? "Conn could not start recording."
    }

    /// The tail arrived with the whole text: it goes into the draft now, before the final text.
    private func receivedEarly(_ text: String, generation id: Int) {
        guard generation == id, phase == .transcribing, !earlyInserted, let insert = pendingInsert else { return }
        earlyInserted = true
        pendingInsert = nil
        phase = .idle
        insert(text)
        timeline?.mark("inserted", "chars=\(text.count) source=tail")
    }

    /// After the stop: the device transcribes the file. An Operator dictation takes the stream's
    /// final text, or, when the stream failed, uploads the file.
    private func settle(_ capture: DictationCapture, samples: Int, timeline: DictationTimeline, generation id: Int) async {
        switch capture.route {
        case .needsSignIn:
            guard generation == id else { return }
            fail(OperatorVoice.signInHint, path: "signed-out", timeline: timeline)
        case .device:
            if samples == 0 { return complete("", path: "device", timeline: timeline, generation: id) }
            await transcribeFile(capture, path: "device", timeline: timeline, generation: id)
        case .operator:
            var finalText: String?
            var streamError = "no stream"
            if let stream = capture.stream {
                do {
                    finalText = try await stream.finish(samples: samples)
                } catch is CancellationError {
                    return
                } catch {
                    streamError = error.localizedDescription
                }
            }
            guard generation == id else { return }
            switch DictationFallback.afterStream(earlyInserted: earlyInserted, streamSucceeded: finalText != nil) {
            case .skip:
                timeline.mark("done", "path=stream-tail")
            case .insertStreamText:
                complete(finalText ?? "", path: "stream", timeline: timeline, generation: id)
            case .upload:
                timeline.mark("fallback", "reason=\(streamError)")
                await transcribeFile(capture, path: "fallback", timeline: timeline, generation: id)
            }
        }
    }

    private func transcribeFile(_ capture: DictationCapture, path: String, timeline: DictationTimeline, generation id: Int) async {
        let file = await Task.detached { capture.closeFile() }.value
        timeline.mark("transcribe-start", "path=\(path)")
        do {
            let text = try await environment.transcribe(file, capture.route)
            complete(text, path: path, timeline: timeline, generation: id)
        } catch is CancellationError {
        } catch {
            guard generation == id, phase == .transcribing else { return }
            fail(error.localizedDescription, path: "\(path)-failed", timeline: timeline)
        }
    }

    private func fail(_ message: String, path: String, timeline: DictationTimeline) {
        phase = .idle
        pendingInsert = nil
        error = message
        timeline.mark("done", "path=\(path)")
    }

    private func complete(_ text: String, path: String, timeline: DictationTimeline, generation id: Int) {
        guard generation == id, phase == .transcribing, let insert = pendingInsert else { return }
        pendingInsert = nil
        phase = .idle
        if text.isEmpty {
            error = "No speech was heard."
        } else {
            insert(text)
            timeline.mark("inserted", "chars=\(text.count) source=\(path)")
        }
        timeline.mark("done", "path=\(path)")
    }
}
