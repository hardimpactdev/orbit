import XCTest

/// The thread details sheet against `scripts/queued-messages-fixture.mjs`
/// (`PORT=47931 bun apps/ios/scripts/queued-messages-fixture.mjs .` from the repo root): thread
/// "qdetails" has four linked PRs and eleven child threads, "qplain" a folder without Git, and
/// "qolder" is an older settled thread the shell leaves out. The header and phone tests use its other
/// threads and its second machine; see the fixture's own notes.
/// Skipped unless `CONN_PROOF_SERVER` is set (`TEST_RUNNER_CONN_PROOF_SERVER=http://…`).
@MainActor
final class ThreadDetailsUITests: XCTestCase {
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
        app.launchArguments = ["--reset-session"]
    }

    // MARK: - Helpers

    private func element(_ id: String) -> XCUIElement {
        app.descendants(matching: .any)[id]
    }

    private func commands() throws -> [[String: Any]] {
        let data = try Data(contentsOf: XCTUnwrap(URL(string: server + "/commands")))
        return try XCTUnwrap(JSONSerialization.jsonObject(with: data) as? [[String: Any]])
    }

    private func shot(_ name: String) {
        let attachment = XCTAttachment(screenshot: app.screenshot())
        attachment.name = name
        attachment.lifetime = .keepAlways
        add(attachment)
    }

    private func openDetails(of thread: String) {
        app.launch()
        let row = element("inbox.thread.\(thread)")
        XCTAssertTrue(row.waitForExistence(timeout: 30), "inbox row \(thread)")
        row.tap()
        XCTAssertTrue(element("thread.composer").waitForExistence(timeout: 10), "composer")
        // Running subagents live in the details sheet; nothing floats above the composer for them.
        XCTAssertFalse(element("thread.agents").exists, "no agents capsule")
        shot("details-thread")
        openSheet()
        XCTAssertTrue(app.navigationBars["Thread details"].waitForExistence(timeout: 5), "details sheet")
        XCTAssertTrue(element("thread.details.machine").waitForExistence(timeout: 10), "machine row")
    }

    private var pill: XCUIElement { app.buttons["thread.titlePill"] }
    private var phone: XCUIElement { app.buttons["thread.callButton"] }

    private func openSheet() {
        XCTAssertTrue(pill.waitForExistence(timeout: 5), "title pill")
        pill.tap()
        XCTAssertTrue(app.navigationBars["Thread details"].waitForExistence(timeout: 5), "details sheet")
    }

    private func get(_ path: String) throws -> Data {
        try Data(contentsOf: XCTUnwrap(URL(string: server + path)))
    }

    /// What the servers heard about calls: "start primary qcall", "stop twin qcall".
    private func calls() throws -> [String] {
        let log = try XCTUnwrap(JSONSerialization.jsonObject(with: get("/voice")) as? [[String: Any]])
        return log.map { [$0["type"], $0["env"], $0["threadId"]].compactMap { $0 as? String }.joined(separator: " ") }
    }

    private func waitForCalls(_ expected: [String], _ message: String) throws {
        let deadline = Date().addingTimeInterval(10)
        while try calls() != expected, Date() < deadline { Thread.sleep(forTimeInterval: 0.1) }
        XCTAssertEqual(try calls(), expected, message)
    }

    private func open(_ thread: String, on environment: String = "primary") throws {
        app.open(try XCTUnwrap(URL(string: "conn://thread/\(environment)/\(thread)")))
        XCTAssertTrue(element("thread.composer").waitForExistence(timeout: 20), "composer of \(thread)")
        XCTAssertTrue(pill.waitForExistence(timeout: 5), "title pill of \(thread)")
    }

    private func waitForLabel(_ label: String) {
        let shown = expectation(for: NSPredicate(format: "label == %@", label), evaluatedWith: pill)
        XCTAssertEqual(XCTWaiter.wait(for: [shown], timeout: 10), .completed, "pill says \(pill.label)")
    }

    /// The pill sits right beside Back on one line and stays clear of the phone or the edge.
    private func checkHeader(phone hasPhone: Bool, _ name: String) {
        let back = app.buttons["Back"].frame
        XCTAssertEqual(pill.frame.minX - back.maxX, 8, accuracy: 1, "\(name): beside Back")
        XCTAssertEqual(pill.frame.midY, back.midY, accuracy: 1, "\(name): on Back's line")
        XCTAssertEqual(pill.frame.height, 44, accuracy: 1, name)
        if hasPhone {
            XCTAssertTrue(phone.waitForExistence(timeout: 10), "\(name): phone")
            XCTAssertEqual(app.buttons.matching(identifier: "thread.callButton").count, 1, name)
            XCTAssertLessThanOrEqual(pill.frame.maxX, phone.frame.minX - 7, "\(name): clear of the phone")
            XCTAssertLessThanOrEqual(phone.frame.maxX, app.frame.maxX - 12, name)
        } else {
            XCTAssertFalse(phone.exists, "\(name): no phone")
            XCTAssertLessThanOrEqual(pill.frame.maxX, app.frame.maxX - 15, "\(name): inside the screen")
        }
        XCTAssertFalse(element("thread.moreButton").exists, "\(name): no ellipsis")
    }

    /// Pulls the sheet from the medium detent to the large one by its title bar.
    private func expandSheet() {
        let bar = app.navigationBars["Thread details"]
        let start = bar.coordinate(withNormalizedOffset: CGVector(dx: 0.5, dy: 0.5))
        start.press(forDuration: 0.05, thenDragTo: start.withOffset(CGVector(dx: 0, dy: -500)))
        Thread.sleep(forTimeInterval: 0.8)
    }

    private func scrollTo(_ id: String) -> XCUIElement {
        let target = element(id)
        let list = app.scrollViews.firstMatch
        for _ in 0..<6 where !(target.exists && target.isHittable) {
            list.swipeUp(velocity: .slow)
        }
        return target
    }

    // MARK: - Tests

    func testDetailsSheetSectionsPullRequestsAndPreviousAgents() throws {
        openDetails(of: "qdetails")
        shot("details-medium")

        // Machine and project, then the actions.
        XCTAssertTrue(element("thread.details.machine").label.contains("apps"), "project on the machine row")
        XCTAssertTrue(element("thread.details.outline").exists, "Thread outline row")
        XCTAssertTrue(element("thread.details.copyLink").exists, "Copy thread link row")
        XCTAssertTrue(element("thread.details.copyPath").exists, "Copy folder path row")
        XCTAssertTrue(element("thread.details.copyPath").label.contains("~/apps/conn"), "folder label")

        // Running subagents come first, in view at the medium detent.
        XCTAssertTrue(app.staticTexts["Subagents · 2 running"].isHittable, "running subagents in view")
        XCTAssertTrue(element("thread.details.agent.qchild0").isHittable, "first running subagent in view")

        // A copy row says "Copied" for a moment.
        element("thread.details.copyLink").tap()
        XCTAssertTrue(element("thread.details.copyLink").label.contains("Copied"), "copied feedback")

        // Two PRs, latest first, then "Show 2 more".
        XCTAssertTrue(element("thread.details.pr.1931").exists, "newest PR")
        XCTAssertTrue(element("thread.details.pr.1936").exists, "second PR")
        XCTAssertFalse(element("thread.details.pr.1934").exists, "third PR waits behind Show more")
        let toggle = element("thread.details.prs.toggle")
        XCTAssertEqual(toggle.label, "Show 2 more")

        expandSheet()
        shot("details-large")
        toggle.tap()
        XCTAssertTrue(element("thread.details.pr.1934").waitForExistence(timeout: 3), "expanded PRs")
        XCTAssertTrue(element("thread.details.pr.1929").exists, "oldest PR")
        XCTAssertTrue(element("thread.details.pr.1934").label.contains("Draft"), "draft state")
        XCTAssertEqual(element("thread.details.prs.toggle").label, "Show less")
        shot("details-prs-expanded")

        // Git: the branch and the working tree's changes.
        XCTAssertTrue(scrollTo("thread.details.branch").exists, "branch row")
        XCTAssertTrue(element("thread.details.branch").label.contains("main"))
        XCTAssertTrue(element("thread.details.changes").label.contains("+764"), "changes count")

        // Subagents: two running with model labels, the rest behind "Previous agents".
        let running = scrollTo("thread.details.agent.qchild0")
        XCTAssertTrue(running.exists, "running subagent")
        XCTAssertTrue(running.label.contains("Opus 5.5 · high"), "model label: \(running.label)")
        let previous = scrollTo("thread.details.previousAgents")
        XCTAssertTrue(previous.label.contains("9"), "previous count: \(previous.label)")
        previous.tap()
        XCTAssertTrue(app.navigationBars["Previous agents"].waitForExistence(timeout: 5), "pushed list")
        XCTAssertTrue(element("thread.details.agent.qchild5").waitForExistence(timeout: 3), "failed agent")
        XCTAssertTrue(element("thread.details.agent.qchild5").label.contains("Failed"))
        shot("details-previous-agents")
        app.navigationBars["Previous agents"].buttons.element(boundBy: 0).tap()
        XCTAssertTrue(app.navigationBars["Thread details"].waitForExistence(timeout: 5), "back to the panel")

        element("thread.details.close").tap()
        XCTAssertTrue(app.navigationBars["Thread details"].waitForNonExistence(timeout: 5), "sheet closed")
        XCTAssertTrue(element("thread.composer").exists, "back on the thread")
    }

    func testInitializeGitInAPlainFolder() throws {
        openDetails(of: "qplain")
        let initGit = element("thread.details.initGit")
        XCTAssertTrue(initGit.waitForExistence(timeout: 10), "Initialize Git row")
        XCTAssertTrue(initGit.label.contains("notes is not a Git repository yet"))
        XCTAssertFalse(element("thread.details.section.Pull requests").exists, "no PR section")
        shot("details-no-git")
        initGit.tap()
        let deadline = Date().addingTimeInterval(5)
        while try commands().contains(where: { $0["type"] as? String == "vcs.init" }) == false, Date() < deadline {
            Thread.sleep(forTimeInterval: 0.2)
        }
        let sent = try commands().first(where: { $0["type"] as? String == "vcs.init" })
        XCTAssertEqual(sent?["cwd"] as? String, "/Users/nick/notes", "vcs.init for the thread's folder")
        XCTAssertTrue(element("thread.details.branch").waitForExistence(timeout: 5), "branch after init")
    }

    /// A thread the shell does not list (older settled, opened from a link) reads its details from
    /// its own stream instead of opening an empty sheet.
    func testThreadMissingFromTheShellStillShowsItsDetails() throws {
        app.launch()
        XCTAssertTrue(element("inbox.thread.qdetails").waitForExistence(timeout: 30), "inbox")
        XCTAssertFalse(element("inbox.thread.qolder").exists, "the shell leaves qolder out")
        app.open(try XCTUnwrap(URL(string: "conn://thread/primary/qolder")))
        XCTAssertTrue(element("thread.composer").waitForExistence(timeout: 15), "composer")
        openSheet()
        XCTAssertTrue(app.navigationBars["Thread details"].waitForExistence(timeout: 5), "details sheet")

        XCTAssertTrue(element("thread.details.outline").waitForExistence(timeout: 5), "Thread outline row")
        XCTAssertTrue(element("thread.details.copyLink").exists, "Copy thread link row")
        let path = element("thread.details.copyPath")
        XCTAssertTrue(path.waitForExistence(timeout: 10), "Copy folder path row")
        XCTAssertTrue(path.label.contains("~/apps/conn-older"), "the open thread's worktree: \(path.label)")
        XCTAssertTrue(element("thread.details.machine").label.contains("apps"), "project on the machine row")
        XCTAssertTrue(element("thread.details.pr.1920").exists, "the open thread's linked PR")
        XCTAssertTrue(scrollTo("thread.details.branch").label.contains("fix/older"), "the open thread's branch")
        shot("details-unlisted-thread")
    }

    /// The title pill on every kind of thread: what it says, where it sits and what it opens.
    func testThreadTitlePill() throws {
        app.launch()
        XCTAssertTrue(element("inbox.thread.qdetails").waitForExistence(timeout: 30), "inbox")
        // Filed in Orbit, with the Project's own icon: Claude has no phone.
        element("inbox.thread.qdetails").tap()
        waitForLabel("Map Stalled Orbit Threads and PRs, Relay · main")
        checkHeader(phone: false, "populated")
        shot("pill-populated")
        openSheet()
        XCTAssertTrue(element("thread.details.outline").exists, "the same actions")
        XCTAssertTrue(element("thread.details.copyLink").exists)
        element("thread.details.close").tap()
        XCTAssertTrue(app.navigationBars["Thread details"].waitForNonExistence(timeout: 5))
        app.buttons["Back"].tap()
        XCTAssertTrue(element("inbox.thread.qdetails").waitForExistence(timeout: 5), "Back")

        // A Codex thread with a title and a branch too long for the phone: both end in an ellipsis.
        try open("qlong")
        waitForLabel("Move every scheduled worker to the new queue without losing a single message on the way, "
            + "Harbor · feat/a-branch-name-that-is-much-longer-than-any-phone-is-wide")
        checkHeader(phone: true, "long")
        shot("pill-long")
        openSheet()
        XCTAssertTrue(element("thread.details.outline").exists, "the same sheet on Codex")
        XCTAssertTrue(element("thread.details.copyLink").exists)
        element("thread.details.close").tap()
        XCTAssertTrue(app.navigationBars["Thread details"].waitForNonExistence(timeout: 5))

        // No branch, then neither project nor branch: no separator and nothing made up.
        try open("qplain")
        waitForLabel("Sort the meeting notes, notes")
        checkHeader(phone: false, "no branch")
        shot("pill-no-branch")
        try open("qbare")
        waitForLabel("Bare thread")
        checkHeader(phone: false, "bare")
        shot("pill-bare")

        // The same thread id on a linked machine is that machine's thread.
        try open("qcall", on: "twin")
        waitForLabel("Twin on another machine, notes · twin/main")
        checkHeader(phone: false, "linked")
        shot("pill-linked")
        // The edge swipe still goes back.
        let edge = app.coordinate(withNormalizedOffset: CGVector(dx: 0, dy: 0.5))
        edge.press(forDuration: 0.05, thenDragTo: edge.withOffset(CGVector(dx: app.frame.width * 0.85, dy: 0)))
        XCTAssertTrue(pill.waitForNonExistence(timeout: 5), "edge swipe")
        XCTAssertTrue(element("inbox.thread.qdetails").waitForExistence(timeout: 5))
    }

    /// One phone, on Codex threads only, and it calls the thread on screen on its own machine.
    /// The fixture never answers with audio here: `VoiceCallUITests` and `VoiceCallTests` do.
    func testVoicePhoneOwnership() throws {
        addUIInterruptionMonitor(withDescription: "microphone") { alert in
            let allow = alert.buttons["Allow"]
            if allow.exists { allow.tap() }
            return allow.exists
        }
        app.launch()
        XCTAssertTrue(element("inbox.thread.qdetails").waitForExistence(timeout: 30), "inbox")
        // The server's provider list decides, never the instance's name.
        for (thread, title) in [("qfake", "Claude in disguise"), ("qmystery", "Unknown provider"), ("qdetails", "Map Stalled")] {
            try open(thread)
            XCTAssertTrue(pill.label.hasPrefix(title), pill.label)
            Thread.sleep(forTimeInterval: 1)
            checkHeader(phone: false, thread)
        }
        for thread in ["qworking", "qgoal"] {
            try open(thread)
            checkHeader(phone: true, thread)
            XCTAssertFalse(phone.isEnabled, "\(thread) is busy")
        }
        shot("phone-disabled")

        // A custom Codex instance. A busy refusal says why, and the thread can be called again.
        try open("qcall")
        waitForLabel("Call Codex here, Field Notes · feat/voice")
        checkHeader(phone: true, "Codex")
        XCTAssertTrue(phone.isEnabled)
        shot("phone-ready")
        _ = try get("/voice/mode?value=busy")
        phone.tap()
        app.tap()
        XCTAssertTrue(element("thread.callNotice").waitForExistence(timeout: 15), "busy notice")
        XCTAssertTrue(app.staticTexts["This thread is working or in another call. Try again when it is idle."].exists)
        shot("call-busy")
        try waitForCalls(["start primary qcall"], "one refused start")
        XCTAssertTrue(phone.waitForExistence(timeout: 5) && phone.isEnabled, "the phone is back")

        // Rapid taps start one call. A typed draft waits for the hang-up and is then sent by hand.
        _ = try get("/voice/mode?value=hold")
        phone.tap(withNumberOfTaps: 3, numberOfTouches: 1)
        let status = element("thread.callStatus")
        XCTAssertTrue(status.waitForExistence(timeout: 5), "call status")
        XCTAssertEqual(status.label, "Connecting…", "nobody answered yet")
        try waitForCalls(["start primary qcall", "start primary qcall"], "one more start")
        XCTAssertFalse(app.buttons["Dictate"].isEnabled, "no dictation during a call")
        let field = app.textViews.firstMatch.exists ? app.textViews.firstMatch : app.textFields.firstMatch
        field.tap()
        field.typeText("After the call")
        app.buttons["Send"].firstMatch.tap()
        XCTAssertTrue(app.alerts["Hang up to send?"].waitForExistence(timeout: 5), "asks to hang up")
        shot("call-hang-up-to-send")
        app.alerts.buttons["Hang up"].tap()
        XCTAssertTrue(phone.waitForExistence(timeout: 5), "hung up")
        try waitForCalls(["start primary qcall", "start primary qcall", "stop primary qcall"], "one stop")
        XCTAssertEqual(field.value as? String, "After the call", "the draft stays")
        XCTAssertEqual(try commands().count, 0, "and nothing was sent")
        app.buttons["Send"].firstMatch.tap()
        let deadline = Date().addingTimeInterval(5)
        while try commands().isEmpty, Date() < deadline { Thread.sleep(forTimeInterval: 0.1) }
        XCTAssertEqual(try commands().map { $0["text"] as? String }, ["After the call"], "sent once, by hand")

        // The twin on the other machine starts on Claude. On Codex it gets its own phone, and the
        // call goes to that machine.
        try open("qcall", on: "twin")
        waitForLabel("Twin on another machine, notes · twin/main")
        checkHeader(phone: false, "twin on Claude")
        _ = try get("/provider?env=twin&thread=qcall&instance=team-review")
        checkHeader(phone: true, "twin on Codex")
        phone.tap()
        try waitForCalls(["start primary qcall", "start primary qcall", "stop primary qcall", "start twin qcall"], "the twin's server")
        // Back ends the call.
        app.buttons["Back"].tap()
        try waitForCalls(["start primary qcall", "start primary qcall", "stop primary qcall", "start twin qcall", "stop twin qcall"],
                         "Back hangs up")
        // Moved back to Claude, the phone goes.
        try open("qcall", on: "twin")
        XCTAssertTrue(phone.waitForExistence(timeout: 10))
        _ = try get("/provider?env=twin&thread=qcall&instance=codex-notes")
        XCTAssertTrue(phone.waitForNonExistence(timeout: 10), "no phone on Claude")

        // An older server: said once, then the phone stays off and sends nothing.
        try open("qcall")
        XCTAssertTrue(phone.waitForExistence(timeout: 10))
        _ = try get("/reset")
        _ = try get("/voice/mode?value=unsupported")
        phone.tap()
        XCTAssertTrue(app.staticTexts["This server does not support voice calls yet."].waitForExistence(timeout: 10))
        XCTAssertFalse(phone.isEnabled)
        phone.tap()
        Thread.sleep(forTimeInterval: 0.5)
        XCTAssertEqual(try calls(), ["start primary qcall"], "no second session")
        shot("call-unsupported")
    }

    func testOutlineRowOpensTheOutline() throws {
        openDetails(of: "qdetails")
        element("thread.details.outline").tap()
        XCTAssertTrue(app.navigationBars["Thread outline"].waitForExistence(timeout: 5), "outline sheet")
    }
}
