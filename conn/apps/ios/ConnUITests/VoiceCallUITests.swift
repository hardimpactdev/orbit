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
