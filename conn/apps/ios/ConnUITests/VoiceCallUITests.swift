import XCTest

/// A whole call through the app, its Rust core and a server: the test is Codex's WebRTC peer
/// (`SyntheticVoicePeer`) behind `scripts/queued-messages-fixture.mjs`. Both ends make and measure
/// tones, so this proves the connection and the thread, not what a person hears.
/// Skipped unless `CONN_PROOF_SERVER` is set, as `ThreadDetailsUITests`. Grant the microphone first:
/// `xcrun simctl privacy <UDID> grant microphone com.nckrtl.conn.ios`.
@MainActor
final class VoiceCallUITests: XCTestCase {
    private var server = ""
    private let app = XCUIApplication()

    override func setUpWithError() throws {
        continueAfterFailure = false
        guard let server = ProcessInfo.processInfo.environment["CONN_PROOF_SERVER"], !server.isEmpty else {
            throw XCTSkip("Set TEST_RUNNER_CONN_PROOF_SERVER to the queued-messages fixture")
        }
        self.server = server
        _ = try Data(contentsOf: XCTUnwrap(URL(string: server + "/reset")))
        app.launchEnvironment["CONN_TEST_APPEARANCE"] = ProcessInfo.processInfo.environment["CONN_PROOF_APPEARANCE"] ?? "dark"
        app.launchEnvironment["CONN_TEST_TASK_HUB"] = server
        app.launchEnvironment["CONN_TEST_SAVED_SESSION"] =
            #"{"serverURL":"\#(server)","bearerToken":"fixture","orbitServerId":"primary","environmentId":"primary"}"#
        app.launchEnvironment["CONN_TEST_VOICE_AUDIO"] = "synthetic"
        app.launchArguments = ["--reset-session"]
    }

    private func get(_ path: String) throws -> Data { try Data(contentsOf: XCTUnwrap(URL(string: server + path))) }

    private func shot(_ name: String) {
        let attachment = XCTAttachment(screenshot: app.screenshot())
        attachment.name = name
        attachment.lifetime = .keepAlways
        add(attachment)
    }

    private func wait(_ message: String, _ condition: () throws -> Bool) async throws {
        for _ in 0..<150 {
            if try condition() { return }
            try await Task.sleep(for: .milliseconds(100))
        }
        XCTFail("Timed out: " + message)
    }

    private struct Message: Decodable, Equatable { let thread: String, commandId: String, text: String }
    private struct Taken: Decodable { let accepted: [Message], refused: [Message] }

    private func taken() throws -> Taken { try JSONDecoder().decode(Taken.self, from: get("/accepted")) }

    private func startCall(typing text: String) async throws -> XCUIElement {
        app.launch()
        let row = app.descendants(matching: .any)["inbox.thread.qcall"]
        XCTAssertTrue(row.waitForExistence(timeout: 30), "inbox")
        row.tap()
        let phone = app.buttons["thread.callButton"]
        XCTAssertTrue(phone.waitForExistence(timeout: 15), "phone")
        phone.tap()
        XCTAssertTrue(app.buttons["thread.hangUpButton"].waitForExistence(timeout: 5))
        try await wait("the start") { try !get("/voice").isEmpty && (try? get("/voice/offer")) != nil }
        let field = app.textViews.firstMatch.exists ? app.textViews.firstMatch : app.textFields.firstMatch
        field.tap()
        field.typeText(text)
        return field
    }

    /// Codex takes three seconds to finish the last words. Hang up in the send prompt and tap Send
    /// at once: the text stays, nothing fails, and the first send after the end delivers it once.
    func testFollowUpWaitsForTheServerToEndTheCall() async throws {
        _ = try get("/voice/end?ms=3000")
        let field = try await startCall(typing: "Which word did I say?")
        let send = app.buttons["Send"].firstMatch
        send.tap()
        XCTAssertTrue(app.alerts["Hang up to send?"].waitForExistence(timeout: 5))
        app.alerts.buttons["Hang up"].tap()
        send.tap()
        shot("call-ending")
        XCTAssertEqual(field.value as? String, "Which word did I say?", "the draft stays")
        try await wait("the end of the call") { (try? get("/voice/offer")) == nil }
        _ = try get("/voice/say?key=qcall&user=Remember%20the%20word%20heron.&assistant=Heron.%20Got%20it.")
        XCTAssertTrue(app.staticTexts["Heron. Got it."].waitForExistence(timeout: 10))
        XCTAssertEqual(try taken().accepted, [], "the hang-up sent nothing")
        XCTAssertEqual(try taken().refused, [], "and nothing went out too early")
        XCTAssertTrue(app.descendants(matching: .any)["thread.callStatus"].waitForNonExistence(timeout: 5))
        send.tap()
        try await wait("the follow-up") { try !taken().accepted.isEmpty }
        try await Task.sleep(for: .seconds(1))
        XCTAssertEqual(try taken().accepted.map { $0.thread + ": " + $0.text }, ["qcall: Which word did I say?"], "once, its own text")
        XCTAssertTrue(app.staticTexts["Which word did I say?"].waitForExistence(timeout: 5), "in the thread")
        XCTAssertFalse(app.staticTexts.containing(NSPredicate(format: "label BEGINSWITH 'Not sent'")).firstMatch.exists)
        shot("call-ended-follow-up")
    }

    /// The connection drops in a call and is back before the server is done with it. A send then
    /// waits on the device and lands once, on the same command.
    func testFollowUpAfterALostConnectionLandsOnce() async throws {
        _ = try get("/voice/end?ms=9000")
        _ = try await startCall(typing: "Still there?")
        _ = try get("/drop?ms=300")
        XCTAssertTrue(app.descendants(matching: .any)["thread.callNotice"].waitForExistence(timeout: 10), "says why it ended")
        let phone = app.buttons["thread.callButton"]
        try await wait("the connection") { phone.exists && phone.isEnabled }
        app.buttons["Send"].firstMatch.tap()
        try await wait("a refusal while the server still ends the call") { try !taken().refused.isEmpty }
        XCTAssertFalse(app.staticTexts.containing(NSPredicate(format: "label BEGINSWITH 'Not sent'")).firstMatch.exists)
        shot("call-lost-waiting")
        try await wait("the message") { try !taken().accepted.isEmpty }
        try await Task.sleep(for: .seconds(1))
        let result = try taken()
        XCTAssertEqual(result.accepted.map { $0.thread + ": " + $0.text }, ["qcall: Still there?"])
        XCTAssertEqual(Set((result.accepted + result.refused).map(\.commandId)).count, 1, "always the same command")
        XCTAssertTrue(app.staticTexts["Still there?"].waitForExistence(timeout: 5), "in the thread")
        XCTAssertFalse(app.staticTexts.containing(NSPredicate(format: "label BEGINSWITH 'Not sent'")).firstMatch.exists)
    }

    func testCallConnectsAndTheThreadGoesOn() async throws {
        app.launch()
        let row = app.descendants(matching: .any)["inbox.thread.qcall"]
        XCTAssertTrue(row.waitForExistence(timeout: 30), "inbox")
        row.tap()
        let phone = app.buttons["thread.callButton"]
        XCTAssertTrue(phone.waitForExistence(timeout: 15), "phone")
        phone.tap()
        let status = app.descendants(matching: .any)["thread.callStatus"]
        XCTAssertTrue(status.waitForExistence(timeout: 5))
        shot("call-connecting")

        // Codex answers a moment later. Until then the app claims nothing.
        struct Offer: Decodable { let key: String, sdp: String }
        var offer: Offer?
        try await wait("the offer") {
            offer = try? JSONDecoder().decode(Offer.self, from: get("/voice/offer"))
            return offer != nil
        }
        XCTAssertEqual(offer?.key, "qcall")
        XCTAssertEqual(status.label, "Connecting…")
        let codex = SyntheticVoicePeer()
        defer { codex.close() }
        var request = URLRequest(url: try XCTUnwrap(URL(string: server + "/voice/answer")))
        request.httpMethod = "POST"
        request.httpBody = Data(try await codex.answer(XCTUnwrap(offer).sdp).utf8)
        _ = try await URLSession.shared.data(for: request)
        try await wait("connected") { status.label.hasPrefix("Connected") }
        try await wait("the events channel") { codex.channelLabels == ["oai-events"] }
        // The app's person speaks all the time: Codex hears it, and stops when it tries to speak.
        try await wait("the person's voice") { codex.device.heard.played > 50 }
        codex.device.speaking = true
        try await wait("the interruption") { codex.interruptions == 1 }
        XCTAssertTrue(status.label.hasPrefix("Connected"), status.label)
        shot("call-connected")

        // What was said stands in the thread after the hang-up, and typed text goes on from there.
        app.buttons["thread.hangUpButton"].tap()
        XCTAssertTrue(phone.waitForExistence(timeout: 5), "hung up")
        XCTAssertTrue(status.waitForNonExistence(timeout: 5))
        _ = try get("/voice/say?key=qcall&user=Remember%20the%20word%20heron.&assistant=Heron.%20Got%20it.")
        XCTAssertTrue(app.staticTexts["Remember the word heron."].waitForExistence(timeout: 10), "the person's words")
        XCTAssertTrue(app.staticTexts["Heron. Got it."].waitForExistence(timeout: 5), "Codex's words")
        let field = app.textViews.firstMatch.exists ? app.textViews.firstMatch : app.textFields.firstMatch
        field.tap()
        field.typeText("Which word did I say?")
        app.buttons["Send"].firstMatch.tap()
        var sent: [String?] = []
        try await wait("the follow-up") {
            let commands = try JSONSerialization.jsonObject(with: get("/commands")) as? [[String: Any]] ?? []
            sent = commands.map { $0["text"] as? String }
            return !sent.isEmpty
        }
        XCTAssertEqual(sent, ["Which word did I say?"], "only its own text")
        shot("call-follow-up")

        let log = try XCTUnwrap(JSONSerialization.jsonObject(with: get("/voice")) as? [[String: Any]])
        XCTAssertEqual(log.compactMap { $0["type"] as? String }, ["start", "stop"])
        XCTAssertEqual(log.first?["media"] as? [String], ["audio", "application"], "no video")
    }
}
