import AVFoundation
import Synchronization
@preconcurrency import WebRTC
import XCTest
@testable import Conn

/// Voice calls at the UniFFI boundary: a synthetic server takes the app's real offers. The duplex
/// test runs real WebRTC on both ends over loopback; the others replace the media. No test opens a
/// microphone, so none proves what a person hears on an iPhone.
@MainActor
final class VoiceCallTests: XCTestCase {
    // MARK: Media

    /// One call end to end: the offer, a late answer, audio both ways at once, an interrupted
    /// answer, the hang-up, and a text follow-up on the same thread that sends only its own text.
    func testDuplexCall() async throws {
        let microphone = SyntheticAudioDevice()
        let rig = VoiceRig()
        rig.useWebRTC(microphone)
        rig.show()
        XCTAssertNil(rig.store.voiceCallBlock("t"))
        rig.store.startVoiceCall(threadId: "t")
        XCTAssertEqual(rig.call.phase, .connecting)
        try await rig.wait { rig.server.starts.count == 1 }

        let start = try XCTUnwrap(rig.server.starts.first)
        XCTAssertEqual(start.thread, "t")
        XCTAssertTrue(start.sdp.hasPrefix("v=0\r\n") && start.sdp.contains("a=candidate:"), "a complete offer")
        XCTAssertTrue(start.sdp.contains(" 127.0.0.1 "), "the test needs no network of its computer")
        XCTAssertEqual(Self.sections(start.sdp), ["audio", "application"], "audio and events, no video")
        XCTAssertTrue(start.sdp.contains("a=sendrecv"))
        XCTAssertEqual(microphone.captures, 0, "nothing is captured before Codex answers")

        // The answer comes later: the call must not claim more than it has.
        let codex = SyntheticVoicePeer()
        defer { codex.close() }
        let answer = try await codex.answer(start.sdp)
        try await Task.sleep(for: .milliseconds(200))
        XCTAssertEqual(rig.call.phase, .connecting)
        XCTAssertNil(rig.call.connectedAt)
        start.call.send(.answer(sdp: answer))
        try await rig.waitUntilConnected()
        XCTAssertNotNil(rig.call.connectedAt)
        try await rig.wait { codex.channelLabels == ["oai-events"] }

        // Codex speaks and the app plays it. The person speaks over it: both directions carry
        // audio at once, and Codex stops because it hears them.
        codex.device.speaking = true
        try await rig.wait { microphone.heard.played > 20 }
        XCTAssertEqual(codex.interruptions, 0)
        XCTAssertEqual(codex.device.heard.played, 0, "the caller was quiet so far")
        microphone.speaking = true
        try await rig.wait { codex.interruptions == 1 }
        XCTAssertGreaterThan(microphone.heard.overlapped, 5, "playback and capture overlap")
        XCTAssertGreaterThan(codex.device.heard.played, 5, "Codex heard the person")
        try await rig.wait { microphone.heard.silence > 20 }
        microphone.speaking = false
        // Then it answers again, on the same call.
        let before = microphone.heard.played
        codex.device.speaking = true
        try await rig.wait { microphone.heard.played > before + 20 }
        XCTAssertEqual(rig.call.phase, .connected)
        XCTAssertEqual(rig.server.starts.count, 1, "one call")
        XCTAssertEqual(rig.server.submissions, [], "speech sends no turn")

        // What was said arrives as the thread's own messages, without a run.
        rig.show([.user(id: "said", text: "Remember the word heron.", createdAt: nil, createdByAgent: false,
                        isSteer: false, runId: nil, attachments: []),
                  .assistant(id: "answered", markdown: "Heron. Got it.", streaming: false, createdAt: nil,
                             runId: nil, status: .completed)])
        rig.call.hangUp()
        XCTAssertEqual(rig.call.phase, .idle)
        XCTAssertNil(rig.call.notice)
        await rig.call.released()
        XCTAssertEqual(start.call.stops, 1)
        XCTAssertFalse(microphone.isRunning, "WebRTC let the microphone and speaker go")
        XCTAssertEqual(rig.audio.log, ["activate", "deactivate"])

        start.call.send(.ended(reason: .stopped))
        try await rig.wait { rig.store.voiceCallBlock("t") == nil }

        let draft = rig.store.composerDraft(.thread("t"))
        draft.text = "Which word did I say?"
        _ = await rig.store.submit(draft, for: .thread("t"), to: .reply(threadId: "t", mode: .queue))
        XCTAssertEqual(rig.server.submissions, ["t: Which word did I say?"], "the follow-up alone, once")
        XCTAssertEqual(rig.store.openThread?.entries.map(\.entryId), ["said", "answered"])
    }

    /// An answer that is no SDP, or that carries no audio back, fails the call and releases it.
    func testDuplexCallRejectsUnusableAnswers() async throws {
        let codex = SyntheticVoicePeer()
        defer { codex.close() }
        let edits: [(String) -> String] = [
            { _ in "v=0\r\nnot an answer\r\n" },
            { $0.replacingOccurrences(of: "a=sendrecv", with: "a=inactive") },
        ]
        for (index, edit) in edits.enumerated() {
            let microphone = SyntheticAudioDevice()
            let rig = VoiceRig()
            rig.useWebRTC(microphone)
            rig.show()
            rig.store.startVoiceCall(threadId: "t")
            try await rig.wait { rig.server.starts.count == 1 }
            let start = try XCTUnwrap(rig.server.starts.first)
            let answer = index == 0 ? "" : try await codex.answer(start.sdp)
            start.call.send(.answer(sdp: edit(answer)))
            try await rig.wait { rig.call.phase == .idle }
            XCTAssertEqual(rig.call.notice, VoiceCallController.Text.notConnected)
            XCTAssertNil(rig.call.connectedAt)
            await rig.call.released()
            XCTAssertEqual(start.call.stops, 1)
            XCTAssertFalse(microphone.isRunning)
            XCTAssertNotNil(rig.microphones.take(.call), "the microphone is free again")
        }
    }

    /// Nobody answers, the peer never connects, or it goes away: a clear end, never "connected".
    func testDuplexCallTimeoutsAndLostPeer() async throws {
        let silent = VoiceRig()
        silent.show()
        silent.store.startVoiceCall(threadId: "t")
        try await silent.wait { silent.call.phase == .idle }
        XCTAssertEqual(silent.call.notice, VoiceCallController.Text.notConnected)
        XCTAssertEqual(silent.server.starts.first?.call.stops, 1)

        let unconnected = VoiceRig()
        unconnected.show()
        _ = try await unconnected.start()
        XCTAssertEqual(unconnected.call.phase, .connecting)
        try await unconnected.wait { unconnected.call.phase == .idle }
        XCTAssertEqual(unconnected.call.notice, VoiceCallController.Text.notConnected)

        let lost = VoiceRig()
        lost.show()
        let start = try await lost.connect()
        // A short loss comes back; a long one ends the call.
        lost.media.state = .interrupted
        try await lost.wait { lost.call.phase == .reconnecting }
        lost.media.state = .usable
        try await lost.wait { lost.call.phase == .connected }
        lost.media.state = .interrupted
        try await lost.wait { lost.call.phase == .idle }
        XCTAssertEqual(lost.call.notice, VoiceCallController.Text.peerLost)
        XCTAssertEqual(start.call.stops, 1)
        await lost.call.released()
        lost.assertReleased(calls: 1)
    }

    private static func sections(_ sdp: String) -> [String] {
        sdp.components(separatedBy: "\r\n").filter { $0.hasPrefix("m=") }
            .map { String($0.dropFirst(2).prefix { $0 != " " }) }
    }

    // MARK: Ways out

    /// Hanging up at each step of the setup leaves nothing behind, whatever arrives afterwards.
    func testStopDuringSetup() async throws {
        // While iOS asks for the microphone: a late yes starts nothing.
        let asking = VoiceRig(permission: .undetermined)
        asking.show()
        asking.store.startVoiceCall(threadId: "t")
        try await asking.wait { asking.permissionAnswers.count == 1 }
        asking.call.hangUp()
        asking.permissionAnswers[0].resume(returning: true)
        try await Task.sleep(for: .milliseconds(50))
        XCTAssertEqual(asking.call.phase, .idle)
        XCTAssertEqual(asking.audio.log, [])
        XCTAssertEqual(asking.server.starts.count, 0)

        // A no starts no capture and says what to do. The next yes works.
        asking.store.startVoiceCall(threadId: "t")
        try await asking.wait { asking.permissionAnswers.count == 2 }
        asking.permissionAnswers[1].resume(returning: false)
        try await asking.wait { asking.call.phase == .idle }
        XCTAssertEqual(asking.call.notice, VoiceCallController.Text.denied)
        XCTAssertEqual(asking.audio.log, [])
        asking.store.startVoiceCall(threadId: "t")
        try await asking.wait { asking.permissionAnswers.count == 3 }
        asking.permissionAnswers[2].resume(returning: true)
        try await asking.wait { asking.server.starts.count == 1 }
        asking.call.hangUp()
        await asking.call.released()
        asking.assertReleased(calls: 1)

        // While the offer is made: no offer goes out.
        let offering = VoiceRig()
        offering.show()
        offering.media.holdsOffer = true
        offering.store.startVoiceCall(threadId: "t")
        try await offering.wait { offering.media.offers == 1 }
        offering.call.hangUp()
        offering.media.holdsOffer = false
        try await Task.sleep(for: .milliseconds(50))
        await offering.call.released()
        XCTAssertEqual(offering.server.starts.count, 0)
        offering.assertReleased(calls: 1)

        // While the server prepares the answer: one hang-up, and the late answer is no call.
        let waiting = VoiceRig()
        waiting.show()
        waiting.store.startVoiceCall(threadId: "t")
        waiting.store.startVoiceCall(threadId: "t")
        try await waiting.wait { waiting.server.starts.count == 1 }
        let start = waiting.server.starts[0]
        waiting.call.hangUp()
        waiting.call.hangUp()
        XCTAssertEqual(start.call.stops, 1)
        start.call.send(.answer(sdp: "late"))
        waiting.media.state = .usable
        try await Task.sleep(for: .milliseconds(50))
        XCTAssertEqual(waiting.call.phase, .idle)
        XCTAssertNil(waiting.call.notice)
        XCTAssertEqual(waiting.media.answers, [])
        await waiting.call.released()
        waiting.assertReleased(calls: 1)

        // Once the server ended it, a new call works.
        XCTAssertEqual(waiting.store.voiceCallBlock("t"), .ending)
        waiting.store.startVoiceCall(threadId: "t")
        XCTAssertEqual(waiting.call.phase, .idle)
        start.call.send(.ended(reason: .stopped))
        try await waiting.wait { waiting.store.voiceCallBlock("t") == nil }
        _ = try await waiting.connect()
        XCTAssertEqual(waiting.server.starts.count, 2)
        waiting.call.hangUp()
        await waiting.call.released()
        waiting.assertReleased(calls: 2)
    }

    /// Every way a connected call ends: once each, with the server told while it can be.
    func testCallTeardown() async throws {
        typealias Text = VoiceCallController.Text
        let exits: [(name: String, stops: Int, notice: String?, exit: (VoiceRig, SyntheticStart) -> Void)] = [
            ("hang-up", 1, nil, { rig, _ in rig.call.hangUp() }),
            ("back", 1, nil, { rig, _ in rig.store.closeThread("t") }),
            ("another thread", 1, nil, { rig, _ in rig.store.openThread("other") }),
            ("background", 1, Text.background, { rig, _ in
                rig.store.handleScenePhase(.inactive)
                XCTAssertTrue(rig.call.isActive, "Control Centre or an alert keeps the call")
                rig.store.handleScenePhase(.background)
            }),
            ("interruption", 1, Text.interrupted, { rig, _ in rig.audio.send(.interrupted) }),
            ("no audio", 1, Text.audioFailed, { rig, _ in rig.audio.send(.failed) }),
            ("sign-out", 1, nil, { rig, _ in rig.store.disconnect() }),
            ("another account", 1, nil, { rig, _ in rig.server.identity += 1; rig.publish() }),
            ("network loss", 0, Text.disconnected, { rig, _ in rig.server.online = false; rig.publish() }),
            ("a new connection", 0, Text.disconnected, { rig, _ in rig.server.connection += 1; rig.publish() }),
            ("server close", 0, Text.ended(.closed), { _, start in start.call.send(.ended(reason: .closed)) }),
            ("lost session", 0, Text.ended(.lost), { _, start in start.call.send(.ended(reason: .lost)) }),
            ("lost stream", 0, Text.disconnected, { _, start in start.call.fail(.Disconnected) }),
            ("lost peer", 1, Text.peerLost, { rig, _ in rig.media.state = .lost }),
        ]
        for (name, stops, notice, exit) in exits {
            let rig = VoiceRig()
            rig.show()
            let start = try await rig.connect()
            XCTAssertNil(rig.microphones.take(.dictation), name)
            exit(rig, start)
            try await rig.wait(name) { rig.call.phase == .idle }
            XCTAssertEqual(rig.call.notice, notice, name)
            XCTAssertEqual(start.call.stops, stops, name)
            // Everything that can still arrive, and a second exit.
            start.call.send(.answer(sdp: "late"))
            rig.media.state = .usable
            rig.audio.send(.interrupted)
            rig.call.hangUp()
            try await Task.sleep(for: .milliseconds(20))
            XCTAssertEqual(rig.call.phase, .idle, name)
            XCTAssertEqual(rig.call.notice, notice, name)
            XCTAssertEqual(start.call.stops, stops, name)
            await rig.call.released()
            rig.assertReleased(calls: 1, name)
            // The thread is held exactly while the server still has a stopped call to end.
            XCTAssertEqual(rig.call.isEnding(on: "t"), stops == 1 && !["sign-out", "another account"].contains(name), name)
            start.call.send(.ended(reason: .stopped))
            try await rig.wait(name) { !rig.call.isEnding(on: "t") }
        }
    }

    /// The call and a dictation exclude each other, and each works again after the other.
    func testCallTeardownLeavesDictationItsMicrophone() async throws {
        let rig = VoiceRig()
        rig.show()
        var environment = DictationEnvironment()
        environment.settings = { VoiceSettings() }
        environment.permission = { .granted }
        environment.access = rig.microphones
        let microphone = CountingMicrophone()
        environment.microphone = { _ in microphone }
        environment.transcribe = { _, _ in "dictated" }
        let dictation = DictationController(environment: environment)

        dictation.start()
        try await rig.wait { microphone.isRunning }
        rig.store.startVoiceCall(threadId: "t")
        try await rig.wait { rig.call.phase == .idle }
        XCTAssertEqual(rig.call.notice, VoiceCallController.Text.microphoneInUse)
        XCTAssertEqual(rig.audio.log, [], "the call never touched the audio session")
        XCTAssertEqual(dictation.phase, .recording)
        dictation.cancel()
        try await rig.wait { !microphone.isRunning }

        _ = try await rig.connect()
        dictation.start()
        XCTAssertEqual(dictation.phase, .idle)
        XCTAssertEqual(dictation.error, DictationController.microphoneInCall)
        XCTAssertFalse(microphone.isRunning)
        rig.call.hangUp()
        await rig.call.released()

        var text = ""
        dictation.start()
        try await rig.wait { microphone.isRunning }
        microphone.speak()
        dictation.finish { text = $0 }
        try await rig.wait { dictation.phase == .idle }
        XCTAssertEqual(text, "dictated")
        try await rig.wait { !microphone.isRunning }
        XCTAssertNotNil(rig.microphones.take(.call))
    }

    /// WebRTC's shared audio session must not end a dictation's when an interruption is over.
    func testCallTeardownKeepsWebRTCOutOfOtherAudio() {
        final class Listener: NSObject, RTCAudioSessionDelegate {
            var heard = 0
            func audioSessionDidBeginInterruption(_ session: RTCAudioSession) { heard += 1 }
            func audioSessionDidEndInterruption(_ session: RTCAudioSession, shouldResumeSession: Bool) { heard += 1 }
        }
        let session = RTCAudioSession.sharedInstance()
        let listener = Listener()
        session.add(listener)
        defer { session.remove(listener) }
        SystemVoiceAudio.keepOutOfOtherAudio(session)
        for type in [AVAudioSession.InterruptionType.began, .ended] {
            NotificationCenter.default.post(name: AVAudioSession.interruptionNotification, object: AVAudioSession.sharedInstance(),
                                            userInfo: [AVAudioSessionInterruptionTypeKey: type.rawValue])
        }
        XCTAssertEqual(listener.heard, 0)
    }

    // MARK: Who may call

    /// A call starts only on an idle, connected thread, and a refusal leaves the thread as it was.
    func testVoicePhoneGateAndRefusals() async throws {
        let rig = VoiceRig()
        XCTAssertEqual(rig.store.voiceCallBlock("t"), .notConnected, "the thread is not read yet")
        rig.show(working: true)
        XCTAssertEqual(rig.store.voiceCallBlock("t"), .working)
        for (status, block) in [(FfiOpenGoalStatus.active, CoreStore.VoiceCallBlock.goal), (.checking, .goal),
                                (.paused, nil), (.complete, nil)] {
            rig.show(goal: status)
            XCTAssertEqual(rig.store.voiceCallBlock("t"), block, "\(status)")
        }
        rig.show(outbox: .sending)
        XCTAssertEqual(rig.store.voiceCallBlock("t"), .sending)
        rig.store.startVoiceCall(threadId: "t")
        XCTAssertEqual(rig.call.phase, .idle)
        XCTAssertEqual(rig.server.starts.count, 0)

        // The thread became busy on its way: the server's words, no hang-up, a free microphone.
        rig.show()
        rig.store.startVoiceCall(threadId: "t")
        try await rig.wait { rig.server.starts.count == 1 }
        rig.server.starts[0].call.fail(.Busy(reason: "This thread is working."))
        try await rig.wait { rig.call.phase == .idle }
        XCTAssertEqual(rig.call.notice, "This thread is working.")
        XCTAssertEqual(rig.server.starts[0].call.stops, 0)
        await rig.call.released()
        rig.assertReleased(calls: 1)
        XCTAssertNil(rig.store.voiceCallBlock("t"), "it can be tried again")

        // A message typed during a call stays a draft until it is sent after the hang-up.
        let second = try await rig.connect()
        let draft = rig.store.composerDraft(.thread("t"))
        draft.text = "Later"
        _ = await rig.store.submit(draft, for: .thread("t"), to: .reply(threadId: "t", mode: .queue))
        XCTAssertEqual(draft.text, "Later")
        XCTAssertEqual(draft.error, VoiceCallController.Text.hangUpFirst)
        XCTAssertEqual(rig.server.submissions, [])
        rig.call.hangUp()
        await rig.call.released()
        XCTAssertEqual(draft.text, "Later")
        second.call.send(.ended(reason: .stopped))
        try await rig.wait { rig.store.voiceCallBlock("t") == nil }
        XCTAssertEqual(rig.server.submissions, [], "the hang-up sends nothing")
        _ = await rig.store.submit(draft, for: .thread("t"), to: .reply(threadId: "t", mode: .queue))
        XCTAssertEqual(rig.server.submissions, ["t: Later"])

        // An older server: said once, then the phone stays off on this connection only.
        let starts = rig.server.starts.count
        rig.store.startVoiceCall(threadId: "t")
        try await rig.wait { rig.server.starts.count == starts + 1 }
        rig.server.starts[starts].call.fail(.Unavailable)
        try await rig.wait { rig.call.phase == .idle }
        XCTAssertEqual(rig.call.notice, "This server does not support voice calls yet.")
        XCTAssertEqual(rig.store.voiceCallBlock("t"), .unsupported)
        rig.store.startVoiceCall(threadId: "t")
        XCTAssertEqual(rig.server.starts.count, starts + 1)
        rig.server.connection += 1
        rig.publish()
        rig.show()
        XCTAssertNil(rig.store.voiceCallBlock("t"), "another connection may reach a newer server")
    }

    /// After a hang-up the server still closes the call and refuses messages. The iPhone is done at
    /// once, but what the person sends stays in the composer until the server says the call ended.
    func testHangUpKeepsTheDraftUntilTheServerEndedTheCall() async throws {
        let rig = VoiceRig()
        rig.show()
        let start = try await rig.connect()
        let draft = rig.store.composerDraft(.thread("t"))
        draft.text = "Later"
        rig.server.refuses = true
        rig.call.hangUp()
        XCTAssertEqual(start.call.stops, 1)
        await rig.call.released()
        rig.assertReleased(calls: 1, "the microphone does not wait for the server")
        try await rig.send(draft)
        XCTAssertEqual(draft.text, "Later", "kept while the server ends the call")
        // Leaving and coming back changes nothing about that.
        rig.store.closeThread("t")
        rig.store.openThread("t")
        rig.show()
        try await rig.send(draft)
        XCTAssertEqual(draft.text, "Later")
        XCTAssertEqual(rig.server.refused, [], "nothing went out to be refused")
        XCTAssertNotNil(rig.store.voiceCallBlock("t"), "no new call on it either")
        // Another thread is not held.
        let other = rig.store.composerDraft(.thread("other"))
        other.text = "Elsewhere"
        rig.server.refuses = false
        try await rig.send(other, to: "other")
        XCTAssertEqual(rig.server.submissions, ["other: Elsewhere"])

        start.call.send(.ended(reason: .stopped))
        try await rig.wait { rig.store.voiceCallBlock("t") == nil }
        XCTAssertEqual(rig.server.submissions, ["other: Elsewhere"], "the end of the call sends nothing")
        try await rig.send(draft)
        try await rig.send(draft)
        XCTAssertEqual(rig.server.submissions, ["other: Elsewhere", "t: Later"], "once, by hand")
        XCTAssertEqual(rig.server.refused, [])

        // The connection goes before the server says anything: the thread is usable again.
        _ = try await rig.connect()
        rig.call.hangUp()
        rig.server.online = false
        rig.publish()
        rig.server.online = true
        rig.server.connection += 1
        rig.publish()
        rig.show()
        XCTAssertNil(rig.store.voiceCallBlock("t"))
        draft.text = "After the loss"
        try await rig.send(draft)
        XCTAssertEqual(rig.server.submissions.last, "t: After the loss")
        XCTAssertEqual(draft.text, "")
    }

    /// The same thread id on two machines: each call goes to the store it was made in.
    func testVoicePhoneRoutesToItsOwner() async throws {
        let microphones = MicrophoneAccess()
        let (one, two) = (VoiceRig(microphones: microphones), VoiceRig(microphones: microphones))
        one.show()
        two.show()
        _ = try await two.connect()
        XCTAssertEqual([one.server.starts.count, two.server.starts.count], [0, 1])
        XCTAssertFalse(one.call.isActive(on: "t"), "the twin thread is not in the call")
        one.store.closeThread("t")
        XCTAssertEqual(two.call.phase, .connected, "leaving the twin ends nothing here")
        two.store.closeThread("t")
        await two.call.released()
        one.store.openThread("t")
        one.show()
        _ = try await one.connect()
        XCTAssertEqual([one.server.starts.count, two.server.starts.count], [1, 1])
        one.call.hangUp()
        await one.call.released()
    }

    // MARK: Header

    func testThreadIdentityShowsOnlyWhatItsOwnerKnows() {
        let projects = [FfiProject(id: "p", title: "Folder", workspaceRoot: "/tmp")]
        let rocket = FfiOrbitProjectIconFace.lucide(name: "rocket", color: .sky)
        let filed = VoiceRig.summary(label: "Orbit Label", icon: rocket, branch: "feat/pill")
        let full = ThreadIdentity(summary: filed, open: .init(nil), projects: projects, fallback: "")
        XCTAssertEqual(full.title, "Listed")
        XCTAssertEqual(full.subtitle, "Orbit Label · feat/pill")
        XCTAssertEqual(full.icon, rocket)

        let unfiled = ThreadIdentity(summary: VoiceRig.summary(), open: .init(nil), projects: projects, fallback: "")
        XCTAssertEqual(unfiled.subtitle, "Folder")
        XCTAssertNil(unfiled.icon, "an unfiled thread has no Project icon")
        XCTAssertNil(ThreadIdentity(summary: VoiceRig.summary(), open: .init(nil), projects: [], fallback: "").subtitle)
        XCTAssertEqual(ThreadIdentity(summary: VoiceRig.summary(branch: "main"), open: .init(nil), projects: [], fallback: "").subtitle, "main")
        XCTAssertEqual(ThreadIdentity(summary: nil, open: .init(nil), projects: [], fallback: "").title, "Thread")
        // An older thread the list leaves out still has its folder's project.
        let open = VoiceRig.snapshot("t", revision: 1)
        XCTAssertEqual(ThreadIdentity(summary: nil, open: .init(open), projects: projects, fallback: "").subtitle, "Folder")
        for name in ["rocket", "flask-conical", "zap", "folder-git-2", "unknown"] {
            XCTAssertNotNil(UIImage(named: "project-" + ProjectIcon.glyph(name)), name)
        }
    }
}

// MARK: - The synthetic server

private struct SyntheticStart {
    let thread: String
    let sdp: String
    let call: SyntheticCall
}

/// The signaling of one call as UniFFI hands it to the app.
private final class SyntheticCall: VoiceCall, @unchecked Sendable {
    private let events: AsyncThrowingStream<FfiVoiceCallEvent, Error>
    private let push: AsyncThrowingStream<FfiVoiceCallEvent, Error>.Continuation
    private let stopped = Mutex(0)

    var stops: Int { stopped.withLock { $0 } }

    init() {
        (events, push) = AsyncThrowingStream.makeStream()
        super.init(noHandle: .init())
    }

    required init(unsafeFromHandle handle: UInt64) { fatalError("a fake has no Rust object") }

    func send(_ event: FfiVoiceCallEvent) { push.yield(event) }
    func fail(_ error: FfiVoiceCallError) { push.finish(throwing: error) }

    override func next() async throws -> FfiVoiceCallEvent? {
        for try await event in events { return event }
        return nil
    }

    override func stop() { stopped.withLock { $0 += 1 } }
}

private final class SyntheticServer: ConnSession, @unchecked Sendable {
    private let record = SyntheticRecord()
    var connection: UInt64 = 1
    var identity: UInt64 = 1
    var online = true
    private var revision: UInt64 = 0

    var starts: [SyntheticStart] { record.starts.withLock { $0 } }
    var submissions: [String] { record.submissions.withLock { $0 } }
    /// Messages that arrived while the server refused them for a call.
    var refused: [String] { record.refused.withLock { $0 } }
    var refuses: Bool {
        get { record.refuses.withLock { $0 } }
        set { record.refuses.withLock { $0 = newValue } }
    }

    /// Another object for the same core each time, as UniFFI returns it.
    override func core() -> ConnCore? {
        let core = SyntheticCore(noHandle: .init())
        core.record = record
        return core
    }
    override func state() -> FfiSessionState {
        revision += 1
        return FfiSessionState(
            revision: revision, connectionId: connection, phase: .live(status: online ? .connected : .reconnecting(attempt: 1)),
            serverUrl: nil, environmentId: "fixture-\(identity)", offlineReady: false, showsOffline: false,
            hasConnected: true, identityEpoch: identity, failedTries: 0, startRetries: 0, inGrace: false)
    }
    override func openThread(threadId: String) {}
    override func closeThread(threadId: String) {}
    override func signOut() {}
    override func background() {}
    override func foreground() {}
    override func finishBackground() async {}
    override func activeRemoteChildEnvironments() async -> [String] { [] }
    override func publishedShell(connectionId: UInt64) -> FfiShellSnapshot? { nil }
}

private final class SyntheticRecord: Sendable {
    let starts = Mutex<[SyntheticStart]>([])
    let submissions = Mutex<[String]>([])
    let refused = Mutex<[String]>([])
    let refuses = Mutex(false)
}

private final class SyntheticCore: ConnCore, @unchecked Sendable {
    var record = SyntheticRecord()

    override func startVoiceCall(threadId: String, sdp: String) -> VoiceCall {
        let call = SyntheticCall()
        record.starts.withLock { $0.append(SyntheticStart(thread: threadId, sdp: sdp, call: call)) }
        return call
    }
    override func submitComposer(target: FfiComposerTarget, key: String, text: String,
                                 files: [FfiComposerFile]) async throws -> String {
        guard case let .reply(threadId, _) = target else { throw FfiError.Closed }
        if record.refuses.withLock({ $0 }) {
            record.refused.withLock { $0.append(threadId + ": " + text) }
        } else {
            record.submissions.withLock { $0.append(threadId + ": " + text) }
        }
        return threadId
    }
    override func probe(rebindQuic: Bool) {}
    override func setHistoryAnchor(threadId: String, entryId: String?) {}
    override func composerLimits() -> FfiComposerLimits { .init(images: true, maxFileBytes: 1024) }
    override func setUploadHandlers(listener: FfiUploadListener, codec: FfiImageCodec) {}
}

// MARK: - The synthetic iPhone

private final class FakeAudio: VoiceAudio, @unchecked Sendable {
    private let entries = Mutex<[String]>([])
    private let handler = Mutex<(@Sendable (VoiceAudioEvent) -> Void)?>(nil)
    var log: [String] { entries.withLock { $0 } }

    func activate(_ handler: @escaping @Sendable (VoiceAudioEvent) -> Void) throws {
        self.handler.withLock { $0 = handler }
        entries.withLock { $0.append("activate") }
    }
    func deactivate() { entries.withLock { $0.append("deactivate") } }
    func send(_ event: VoiceAudioEvent) { handler.withLock { $0 }?(event) }
}

/// A peer connection the test moves by hand. One object stands for each call's in turn.
private final class FakeMedia: VoiceMedia, @unchecked Sendable {
    private struct State {
        var state = VoiceMediaState.connecting
        var changed: (@Sendable () -> Void)?
        var made = 0, offers = 0, closes = 0, holdsOffer = false
        var answers: [String] = []
    }
    private let values = Mutex(State())

    var state: VoiceMediaState {
        get { values.withLock { $0.state } }
        set {
            let changed = values.withLock { values in
                values.state = newValue
                return values.changed
            }
            changed?()
        }
    }
    var holdsOffer: Bool {
        get { values.withLock { $0.holdsOffer } }
        set { values.withLock { $0.holdsOffer = newValue } }
    }
    var made: Int { values.withLock { $0.made } }
    var offers: Int { values.withLock { $0.offers } }
    var closes: Int { values.withLock { $0.closes } }
    var answers: [String] { values.withLock { $0.answers } }

    func make(_ changed: @escaping @Sendable () -> Void) -> FakeMedia {
        values.withLock {
            $0.made += 1
            $0.state = .connecting
            $0.changed = changed
        }
        return self
    }
    func offer() async throws -> String {
        values.withLock { $0.offers += 1 }
        while holdsOffer { try await Task.sleep(for: .milliseconds(5)) }
        return "offer"
    }
    func accept(answer: String) async throws { values.withLock { $0.answers.append(answer) } }
    func silence() {}
    func close() { values.withLock { $0.closes += 1 } }
}

private final class CountingMicrophone: DictationMicrophone, @unchecked Sendable {
    private let sink = Mutex<(@Sendable ([Int16]) -> Void)?>(nil)
    var isRunning: Bool { sink.withLock { $0 != nil } }
    func observe(_ handler: @escaping @Sendable (MicrophoneEvent) -> Void) {}
    func open(_ sink: @escaping @Sendable ([Int16]) -> Void) throws { self.sink.withLock { $0 = sink } }
    func pause() {}
    func close() { sink.withLock { $0 = nil } }
    func speak() { sink.withLock { $0 }?(Array(repeating: 1, count: 1600)) }
}

private final class PeerBox: Sendable {
    private let peer = Mutex<RealtimePeer?>(nil)
    func withLock<R: Sendable>(_ body: (inout sending RealtimePeer?) -> R) -> R { peer.withLock { body(&$0) } }
}

/// A store on a synthetic server and phone, with thread "t" open.
@MainActor
private final class VoiceRig {
    let server = SyntheticServer(noHandle: .init())
    let audio = FakeAudio()
    let media = FakeMedia()
    let microphones: MicrophoneAccess
    let store: CoreStore
    private(set) var permissionAnswers: [CheckedContinuation<Bool, Never>] = []
    /// The call's real peer, when the rig uses WebRTC.
    private let peers = PeerBox()
    private var environment = VoiceCallEnvironment()
    private var revision: UInt64 = 0

    var call: VoiceCallController { store.voiceCall }

    init(permission: AVAudioApplication.recordPermission = .granted, microphones: MicrophoneAccess = MicrophoneAccess()) {
        self.microphones = microphones
        store = CoreStore(scope: "test-" + UUID().uuidString, session: server)
        environment.permission = { permission }
        environment.requestPermission = { [unowned self] in await withCheckedContinuation { self.permissionAnswers.append($0) } }
        environment.microphone = microphones
        environment.audio = { [audio] in audio }
        environment.media = { [media] in media.make($0) }
        environment.answerLimit = .milliseconds(400)
        environment.connectLimit = .milliseconds(400)
        environment.reconnectLimit = .milliseconds(200)
        store.voiceCall = VoiceCallController(environment: environment)
        store.openThread("t")
    }

    /// Real WebRTC on a synthetic device, with time for its handshake.
    func useWebRTC(_ device: SyntheticAudioDevice) {
        environment.media = { [peers] in
            let peer = try RealtimePeer(webRTC: .synthetic(device), changed: $0)
            peers.withLock { $0 = peer }
            return peer
        }
        environment.answerLimit = .seconds(15)
        environment.connectLimit = .seconds(15)
        store.voiceCall = VoiceCallController(environment: environment)
    }

    func show(_ entries: [FfiTimelineEntry] = [], working: Bool = false, goal: FfiOpenGoalStatus? = nil,
              outbox: FfiOutboxState? = nil) {
        revision += 1
        store.handleThread(Self.snapshot("t", revision: revision, entries: entries, working: working, goal: goal, outbox: outbox),
                           connectionId: server.connection)
    }

    func publish() { store.handleState(server.state()) }

    func send(_ draft: ComposerDraft, to thread: String = "t") async throws {
        _ = await store.submit(draft, for: .thread(thread), to: .reply(threadId: thread, mode: .queue))
    }

    /// A call the server answered, whose peer is still connecting.
    func start() async throws -> SyntheticStart {
        let before = server.starts.count
        store.startVoiceCall(threadId: "t")
        try await wait { self.server.starts.count == before + 1 }
        let start = server.starts[before]
        let answers = media.answers.count
        start.call.send(.answer(sdp: "answer"))
        try await wait { self.media.answers.count == answers + 1 }
        return start
    }

    func connect() async throws -> SyntheticStart {
        let start = try await start()
        media.state = .usable
        try await wait { self.call.phase == .connected }
        return start
    }

    /// Every peer closed, every audio session given back in order, the microphone free.
    func assertReleased(calls: Int, _ name: String = "", file: StaticString = #filePath, line: UInt = #line) {
        XCTAssertEqual(media.made, calls, name, file: file, line: line)
        XCTAssertEqual(media.closes, calls, name, file: file, line: line)
        XCTAssertEqual(audio.log, Array(repeating: ["activate", "deactivate"], count: calls).flatMap(\.self), name,
                       file: file, line: line)
        XCTAssertNotNil(microphones.take(.call), name, file: file, line: line)
    }

    /// Waits for a usable call. A call that ends instead fails at once, with where WebRTC stood.
    func waitUntilConnected(file: StaticString = #filePath, line: UInt = #line) async throws {
        var state = ""
        for _ in 0..<3000 {
            if call.phase == .connected { return }
            guard call.isActive else { break }
            state = peers.withLock { $0?.summary } ?? "no peer"
            try await Task.sleep(for: .milliseconds(5))
        }
        XCTFail("Not connected: phase=\(call.phase) notice=\(call.notice ?? "none") last \(state)", file: file, line: line)
        throw CancellationError()
    }

    func wait(_ name: String = "", file: StaticString = #filePath, line: UInt = #line, _ condition: () -> Bool) async throws {
        for _ in 0..<3000 {
            if condition() { return }
            try await Task.sleep(for: .milliseconds(5))
        }
        XCTFail("Timed out \(name)", file: file, line: line)
        throw CancellationError()
    }

    static func summary(label: String? = nil, icon: FfiOrbitProjectIconFace? = nil, branch: String? = nil) -> FfiThreadSummary {
        FfiThreadSummary(orderGroup: 0, orderKey: "", orderTimeMs: 0, sidebarProjectKey: "p", orbitProjectSlug: nil, id: "t",
                         projectId: "p", title: "Listed", branch: branch, activity: .idle, updatedAt: nil, settled: false,
                         pinned: false, unread: false, failureMessage: nil, usageLimited: false, provider: "codex", model: nil,
                         effort: nil, rowStatus: nil, agents: [], orbitProjectLabel: label, orbitProjectIcon: icon)
    }

    static func snapshot(_ id: String, revision: UInt64, entries: [FfiTimelineEntry] = [], working: Bool = false,
                         goal: FfiOpenGoalStatus? = nil, outbox: FfiOutboxState? = nil) -> FfiThreadSnapshot {
        let rows = outbox.map {
            [FfiOutboxRow(messageId: "m", text: "typed", attachments: [], createdAt: "", state: $0, detail: nil, editable: false)]
        }
        let goal = goal.map {
            FfiOpenGoal(objective: "Ship", status: $0, checks: 0, tokensUsed: nil, tokenBudget: nil, timeUsedSeconds: nil)
        }
        return FfiThreadSnapshot(
            hasEarlier: false, loadingEarlier: false, hasNewer: false, loadingNewer: false, historyRequestId: nil,
            historyFailed: false, threadId: id, projectId: "p", title: "Call me", branch: nil, modelLabel: nil,
            modelInstanceId: "codex_team", activeExecutedModel: nil, entries: entries, outbox: rows ?? [], feedDetails: [:],
            delegatedTaskIds: [:], workGroups: [], working: working, activeRunId: nil, queuedCount: 0, synchronized: true,
            pendingApprovals: [], pendingQuestion: nil, activeWorkStartedAtMs: nil, serverClockOffsetMs: 0, turnAgents: nil,
            queueRows: [], openState: .init(goal: goal, activity: working ? .working : .idle, pendingRequest: nil,
                                            unread: false, staleRequestEntryIds: []),
            revision: revision)
    }
}
