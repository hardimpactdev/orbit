import XCTest

/// The thread feed's scroll behaviour against `scripts/feed-fixture.mjs`
/// (`PORT=47941 bun apps/ios/scripts/feed-fixture.mjs .` from the repo root). Skipped unless
/// `CONN_FEED_SERVER` is set (`TEST_RUNNER_CONN_FEED_SERVER=http://127.0.0.1:47941`).
/// The app runs with `CONN_FEED_PROBE`, which exposes the feed's offset, distance to the end and
/// pin as the accessibility value of `thread.feedProbe`.
@MainActor
final class FeedScrollUITests: XCTestCase {
    private var server = ""
    private let app = XCUIApplication()
    private var evidence: URL?

    override func setUp() async throws {
        continueAfterFailure = false
        let env = ProcessInfo.processInfo.environment
        if let real = env["CONN_REAL_SERVER"], !real.isEmpty {
            app.launchEnvironment["CONN_TEST_APPEARANCE"] = env["CONN_PROOF_APPEARANCE"] ?? "dark"
            return
        }
        guard let server = env["CONN_FEED_SERVER"], !server.isEmpty else {
            throw XCTSkip("Set TEST_RUNNER_CONN_FEED_SERVER to the feed fixture")
        }
        self.server = server
        evidence = env["CONN_FEED_EVIDENCE"].map { URL(fileURLWithPath: $0) }
        _ = try get("reset")
        app.launchEnvironment["CONN_TEST_APPEARANCE"] = env["CONN_PROOF_APPEARANCE"] ?? "dark"
        app.launchEnvironment["CONN_TEST_TASK_GATEWAY"] = server
        app.launchEnvironment["CONN_FEED_PROBE"] = "1"
        app.launchEnvironment["CONN_SCROLL_TRACE"] = "1"
        if let traceFile = env["CONN_SCROLL_TRACE_FILE"] {
            app.launchEnvironment["CONN_SCROLL_TRACE_FILE"] = traceFile
        }
        app.launchEnvironment["CONN_TEST_SAVED_SESSION"] =
            #"{"serverURL":"\#(server)","bearerToken":"fixture","environmentId":"primary"}"#
        app.launchArguments = ["--reset-session"]
    }

    // MARK: - Helpers

    @discardableResult
    private func get(_ path: String) throws -> Data {
        try Data(contentsOf: XCTUnwrap(URL(string: server + "/" + path)))
    }

    private func wait(_ seconds: Double) {
        RunLoop.current.run(until: Date().addingTimeInterval(seconds))
    }

    private func shot(_ name: String) {
        let screenshot = app.screenshot()
        let attachment = XCTAttachment(screenshot: screenshot)
        attachment.name = name
        attachment.lifetime = .keepAlways
        add(attachment)
        if let evidence {
            try? screenshot.pngRepresentation.write(to: evidence.appendingPathComponent(name + ".png"))
        }
    }

    private struct Probe {
        let y: Double
        let distance: Double
        let pinned: Bool
        let rows: Int
        let frames: Int
        let hitches: Int
    }

    private var probeElement: XCUIElement { app.descendants(matching: .any)["thread.feedProbe"] }

    private func probe() throws -> Probe {
        let value = try XCTUnwrap(probeElement.value as? String, "feed probe")
        var fields: [String: Double] = [:]
        for pair in value.split(separator: " ") {
            let parts = pair.split(separator: "=")
            if parts.count == 2 { fields[String(parts[0])] = Double(parts[1]) }
        }
        return Probe(y: try XCTUnwrap(fields["y"]), distance: try XCTUnwrap(fields["dist"]),
                     pinned: fields["pin"] == 1, rows: Int(fields["n"] ?? 0),
                     frames: Int(fields["fr"] ?? 0), hitches: Int(fields["hitch"] ?? 0))
    }

    /// How many times the jump circle came in since launch.
    private func jumpShows() throws -> Int? {
        try XCTUnwrap(probeElement.value as? String).components(separatedBy: " js=").last.flatMap { Int($0) }
    }

    private func openThread(_ id: String) {
        app.launch()
        let row = app.descendants(matching: .any)["inbox.thread.\(id)"]
        XCTAssertTrue(row.waitForExistence(timeout: 30), "inbox row \(id)")
        row.tap()
    }

    private func waitForRows() throws {
        XCTAssertTrue(probeElement.waitForExistence(timeout: 10), "feed probe")
        let deadline = Date().addingTimeInterval(10)
        while try probe().rows < 10, Date() < deadline { wait(0.2) }
        XCTAssertGreaterThanOrEqual(try probe().rows, 10, "the feed loaded")
    }

    private func text(_ prefix: String) -> XCUIElement {
        app.staticTexts.containing(NSPredicate(format: "label BEGINSWITH %@", prefix)).firstMatch
    }

    private var composer: XCUIElement { app.descendants(matching: .any)["thread.composer"].firstMatch }
    private var jump: XCUIElement { app.buttons["thread.scrollToEnd"] }

    /// A slow drag that ends without a fling: the feed moves by about the finger's distance.
    private func drag(from: Double, to: Double, hold: Double = 0.3) {
        let start = app.coordinate(withNormalizedOffset: CGVector(dx: 0.5, dy: from))
        let end = app.coordinate(withNormalizedOffset: CGVector(dx: 0.5, dy: to))
        start.press(forDuration: 0.05, thenDragTo: end, withVelocity: .slow, thenHoldForDuration: hold)
    }

    /// The streaming reply's last line sits above the composer.
    private func assertLastLineVisible(_ line: Int, _ message: String) {
        // The reply's paragraphs may read as one text: match the line inside it.
        let last = app.staticTexts.containing(NSPredicate(format: "label CONTAINS %@", "Streamed line \(line):")).firstMatch
        if !last.waitForExistence(timeout: 3) {
            print("FEEDPROOF texts=\(app.staticTexts.allElementsBoundByIndex.suffix(6).map { $0.label.prefix(120) })")
        }
        XCTAssertTrue(last.waitForExistence(timeout: 3), "line \(line) exists: \(message)")
        XCTAssertLessThanOrEqual(last.frame.maxY, composer.frame.minY + 1, "line \(line) above the composer: \(message)")
        XCTAssertGreaterThan(last.frame.minY, 100, "line \(line) on screen: \(message)")
    }

    // MARK: - 1. Opening

    /// A thread opens at its end, and nothing moves on screen while it settles.
    func test1OpensAtTheEndWithoutScrolling() throws {
        openThread("feed")
        let last = text("Reply 30.")
        XCTAssertTrue(last.waitForExistence(timeout: 10), "last reply")
        var positions: [Double] = []
        var samples: [Probe] = []
        for _ in 0..<12 {
            positions.append(last.frame.minY)
            samples.append(try probe())
            wait(0.15)
        }
        shot("feed-1-open")
        print("FEEDPROOF open positions=\(positions) dist=\(samples.map(\.distance))")
        XCTAssertTrue(samples.allSatisfy { $0.distance <= 1 }, "at the end in every sample: \(samples.map(\.distance))")
        XCTAssertTrue(samples.allSatisfy(\.pinned), "pinned")
        XCTAssertLessThanOrEqual((positions.max() ?? 0) - (positions.min() ?? 0), 1, "the last reply never moved: \(positions)")
        XCTAssertLessThanOrEqual(last.frame.maxY, composer.frame.minY + 1, "the last reply sits above the composer")
        XCTAssertFalse(jump.exists, "no jump button at the end")

        // Back, then open again: the same, from the cached feed.
        app.buttons["Back"].firstMatch.tap()
        wait(1)
        app.descendants(matching: .any)["inbox.thread.feed"].tap()
        XCTAssertTrue(last.waitForExistence(timeout: 10))
        positions = []
        for _ in 0..<8 {
            positions.append(last.frame.minY)
            XCTAssertLessThanOrEqual(try probe().distance, 1, "reopened at the end")
            wait(0.15)
        }
        XCTAssertLessThanOrEqual((positions.max() ?? 0) - (positions.min() ?? 0), 1, "reopen: the last reply never moved: \(positions)")
    }

    /// A thread that opens at its end never shows the jump circle, not even for a moment while its
    /// rows and images settle to their measured heights. The probe counts every time the circle
    /// comes in, so a flash between samples still fails.
    func test1bOpenNeverFlashesJump() throws {
        continueAfterFailure = true
        for id in ["feed", "tall"] {
            openThread(id)
            XCTAssertTrue(probeElement.waitForExistence(timeout: 10), "feed probe")
            var seen: [Double] = []
            let start = Date()
            while Date().timeIntervalSince(start) < 2 {
                if jump.exists { seen.append(Date().timeIntervalSince(start)) }
                wait(0.05)
            }
            let state = try probe()
            let shows = try jumpShows()
            print("FEEDPROOF flash \(id) seen=\(seen) shows=\(shows ?? -1) dist=\(state.distance) n=\(state.rows) images=\(app.buttons.matching(NSPredicate(format: "label BEGINSWITH 'tall-'")).count)")
            XCTAssertLessThanOrEqual(state.distance, 1, "\(id): at the end")
            XCTAssertTrue(seen.isEmpty, "\(id): the jump circle showed while opening at \(seen)")
            XCTAssertEqual(shows, 0, "\(id): the jump circle came in \(shows ?? -1) times while opening")
            shot("feed-1b-open-\(id)")

            // Back, then open again from the cached feed.
            app.buttons["Back"].firstMatch.tap()
            wait(1)
            app.descendants(matching: .any)["inbox.thread.\(id)"].tap()
            seen = []
            let again = Date()
            while Date().timeIntervalSince(again) < 1.5 {
                if jump.exists { seen.append(Date().timeIntervalSince(again)) }
                wait(0.05)
            }
            let reopened = try jumpShows()
            print("FEEDPROOF flash \(id) reopen seen=\(seen) shows=\(reopened ?? -1)")
            XCTAssertTrue(seen.isEmpty, "\(id): the jump circle showed on reopen at \(seen)")
            XCTAssertEqual(reopened, shows, "\(id): the jump circle came in on reopen")
            app.terminate()
        }
    }

    // MARK: - 2. Pinned growth

    /// At the end, a streaming reply grows upward and the end stays in view.
    func test2PinnedStreamGrowsUpward() throws {
        openThread("stream")
        try waitForRows()
        wait(1)
        XCTAssertLessThanOrEqual(try probe().distance, 1, "opens at the end")
        var lines = 0
        for step in 0..<8 {
            lines += 3
            try get("grow?lines=3")
            wait(0.4)
            let state = try probe()
            XCTAssertTrue(state.pinned, "still pinned after step \(step)")
            XCTAssertLessThanOrEqual(state.distance, 1, "at the end after step \(step): \(state.distance)")
            assertLastLineVisible(lines, "step \(step)")
        }
        // A new row under the streaming one, too.
        try get("add")
        wait(0.5)
        XCTAssertLessThanOrEqual(try probe().distance, 1, "at the end after a new row")
        let extra = text("Extra reply 1:")
        XCTAssertTrue(extra.waitForExistence(timeout: 3))
        XCTAssertLessThanOrEqual(extra.frame.maxY, composer.frame.minY + 1, "the new row is in view")
        XCTAssertEqual(try jumpShows(), 0, "streaming at the end never showed the jump circle")
        shot("feed-2-pinned-growth")
    }

    // MARK: - 3. Scrolled up

    /// Scrolled up, growth below never moves what is read, and the feed never snaps back.
    func test3ScrolledUpGrowthNeverMovesTheReader() throws {
        openThread("stream")
        try waitForRows()
        try get("grow?lines=4")
        wait(0.6)
        for _ in 0..<2 { drag(from: 0.3, to: 0.75) }
        wait(1)
        let before = try probe()
        XCTAssertFalse(before.pinned, "unpinned after scrolling up")
        XCTAssertGreaterThan(before.distance, 100, "well above the end")
        let reading = app.staticTexts.containing(NSPredicate(format: "label BEGINSWITH 'Question'")).allElementsBoundByIndex
            .first { $0.isHittable && $0.frame.minY > 150 }
        let anchor = try XCTUnwrap(reading, "a message in view")
        let label = anchor.label
        let frame = anchor.frame
        shot("feed-3-before")

        for step in 0..<6 {
            try get(step == 3 ? "add" : "grow?lines=5")
            wait(0.4)
            let state = try probe()
            XCTAssertEqual(state.y, before.y, accuracy: 0.5, "offset unchanged after step \(step)")
            XCTAssertFalse(state.pinned, "still unpinned after step \(step)")
            let now = app.staticTexts[label].firstMatch.frame
            XCTAssertEqual(now.minY, frame.minY, accuracy: 0.5, "the message didn't move after step \(step)")
        }
        XCTAssertTrue(jump.exists, "jump button while scrolled up")
        shot("feed-3-after")

        // Content streams in while the finger drags up: the feed never snaps back to the end.
        let server = self.server
        let streamer = Thread {
            for _ in 0..<8 {
                _ = try? Data(contentsOf: URL(string: server + "/grow?lines=2")!)
                Thread.sleep(forTimeInterval: 0.15)
            }
        }
        streamer.start()
        drag(from: 0.35, to: 0.6, hold: 1.2)
        wait(0.8)
        let after = try probe()
        XCTAssertFalse(after.pinned, "not re-pinned by the stream")
        XCTAssertGreaterThan(after.distance, before.distance, "further from the end, not snapped back")
    }

    // MARK: - 4. Jump to latest

    /// The jump button shows beyond 100 pt from the end and hides within it; a tap goes to the
    /// end; scrolling back down by hand hides it too. Its coming and going never moves the feed.
    func test4JumpButton() throws {
        openThread("feed")
        try waitForRows()
        wait(1)
        XCTAssertFalse(jump.exists, "hidden at the end")

        // A short drag: within 100 pt, still hidden.
        drag(from: 0.5, to: 0.58)
        wait(0.8)
        var state = try probe()
        print("FEEDPROOF shortDrag dist=\(state.distance)")
        XCTAssertGreaterThan(state.distance, 24)
        XCTAssertLessThanOrEqual(state.distance, 100)
        XCTAssertFalse(jump.exists, "hidden within 100 pt (\(state.distance))")

        // Further up: shown.
        drag(from: 0.5, to: 0.62)
        wait(0.8)
        state = try probe()
        print("FEEDPROOF longerDrag dist=\(state.distance)")
        XCTAssertGreaterThan(state.distance, 100)
        XCTAssertTrue(jump.waitForExistence(timeout: 2), "shown beyond 100 pt (\(state.distance))")
        // The button coming in doesn't move the feed (no inset feedback).
        var offsets: [Double] = []
        for _ in 0..<8 { offsets.append(try probe().y); wait(0.1) }
        XCTAssertLessThanOrEqual((offsets.max() ?? 0) - (offsets.min() ?? 0), 0.5, "steady with the button shown: \(offsets)")
        XCTAssertTrue(jump.exists, "still shown")
        shot("feed-4-jump-shown")

        // Tap: to the end, and the button goes.
        for _ in 0..<3 { drag(from: 0.3, to: 0.8) }
        wait(0.8)
        jump.tap()
        wait(1.2)
        state = try probe()
        XCTAssertLessThanOrEqual(state.distance, 1, "at the end after the tap")
        XCTAssertTrue(state.pinned, "pinned after the tap")
        XCTAssertFalse(jump.exists, "hidden after the tap")
        shot("feed-4-after-tap")

        // Up again, then back down by hand.
        for _ in 0..<2 { drag(from: 0.3, to: 0.8) }
        XCTAssertTrue(jump.waitForExistence(timeout: 2), "shown again")
        for _ in 0..<4 { app.swipeUp(velocity: .fast); wait(0.4) }
        wait(1.2)
        state = try probe()
        XCTAssertLessThanOrEqual(state.distance, 1, "back at the end by hand")
        XCTAssertTrue(state.pinned, "pinned again once settled at the end")
        XCTAssertFalse(jump.exists, "hidden after scrolling back by hand")
    }

    // MARK: - 5. Working for

    private func workingSeconds() -> Int? {
        let fold = app.descendants(matching: .any)["thread.workingFold"]
        guard fold.exists else { return nil }
        let label = fold.label
        guard let range = label.range(of: "Working for ") else { return nil }
        var total = 0
        for part in label[range.upperBound...].split(separator: " ") {
            let number = Int(part.dropLast()) ?? 0
            switch part.last {
            case "h": total += number * 3600
            case "m": total += number * 60
            case "s": total += number
            default: break
            }
        }
        return total
    }

    /// The "Working for" count never restarts while the feed scrolls its row away and back.
    func test5WorkingTimerSurvivesScrolling() throws {
        openThread("stream")
        try waitForRows()
        wait(1)
        let first = try XCTUnwrap(workingSeconds(), "Working for row")
        XCTAssertGreaterThanOrEqual(first, 60, "counts from the run's start, not the open")
        var last = first
        for round in 0..<3 {
            for _ in 0..<3 { drag(from: 0.3, to: 0.8) }
            wait(0.5)
            XCTAssertNil(workingSeconds(), "scrolled out of view in round \(round)")
            for _ in 0..<5 { app.swipeUp(velocity: .fast); wait(0.3) }
            wait(1)
            let now = try XCTUnwrap(workingSeconds(), "back in view in round \(round)")
            print("FEEDPROOF working round=\(round) seconds=\(now)")
            XCTAssertGreaterThanOrEqual(now, last, "never restarted (round \(round): \(now) after \(last))")
            last = now
        }
        XCTAssertGreaterThan(last, first, "it kept counting")
    }

    // MARK: - 6. Taps

    /// A tap on a message reveals nothing; a long press opens its menu (time, Copy, Select text).
    /// The cell keeps the SwiftUI gestures.
    func test6TapAndLongPress() throws {
        openThread("feed")
        try waitForRows()
        wait(1)
        let reply = text("Reply 30.")
        XCTAssertTrue(reply.waitForExistence(timeout: 5))
        reply.tap()
        wait(0.6)
        XCTAssertFalse(app.buttons["Copy message"].exists, "a tap reveals nothing")
        XCTAssertLessThanOrEqual(try probe().distance, 1, "still pinned to the end")
        reply.press(forDuration: 1.2)
        XCTAssertTrue(app.buttons["Copy"].waitForExistence(timeout: 3), "the long press opens the menu")
        XCTAssertTrue(app.buttons["Select text"].exists, "Select text in the menu")
        shot("feed-6-menu")
    }

    // MARK: - 7. Keyboard

    /// At the end, the keyboard opening and closing keeps the end in view.
    func test7KeyboardKeepsTheEnd() throws {
        openThread("stream")
        try waitForRows()
        try get("grow?lines=2")
        wait(1)
        let field = app.textViews.firstMatch.exists ? app.textViews.firstMatch : app.textFields.firstMatch
        field.tap()
        XCTAssertTrue(app.keyboards.firstMatch.waitForExistence(timeout: 5), "keyboard")
        wait(1)
        var state = try probe()
        XCTAssertLessThanOrEqual(state.distance, 1, "at the end with the keyboard up")
        XCTAssertTrue(state.pinned)
        assertLastLineVisible(2, "keyboard up")
        XCTAssertLessThanOrEqual(composer.frame.maxY, app.keyboards.firstMatch.frame.minY + 1, "composer above the keyboard")
        shot("feed-7-keyboard-up")

        // Streaming with the keyboard up stays pinned.
        try get("grow?lines=3")
        wait(0.5)
        XCTAssertLessThanOrEqual(try probe().distance, 1, "pinned while streaming with the keyboard up")
        assertLastLineVisible(5, "keyboard up, streaming")

        // A tap on the feed closes the keyboard; the end stays.
        app.coordinate(withNormalizedOffset: CGVector(dx: 0.5, dy: 0.3)).tap()
        XCTAssertTrue(app.keyboards.firstMatch.waitForNonExistence(timeout: 5), "keyboard closed")
        wait(0.8)
        state = try probe()
        XCTAssertLessThanOrEqual(state.distance, 1, "at the end after the keyboard closed")
        assertLastLineVisible(5, "keyboard down")
        shot("feed-7-keyboard-down")
    }

    // MARK: - 9. Streaming frame rate

    /// While the reply streams (a snapshot every 100 ms), the feed keeps drawing frames on time.
    /// The probe counts display-link frames that came late by more than half a frame.
    func test9StreamingKeepsFrames() throws {
        openThread("stream")
        try waitForRows()
        wait(1.5)
        let server = self.server
        let start = try probe()
        let streamer = Thread {
            for _ in 0..<40 {
                _ = try? Data(contentsOf: URL(string: server + "/grow?lines=1")!)
                Thread.sleep(forTimeInterval: 0.1)
            }
        }
        streamer.start()
        wait(5)
        let end = try probe()
        let frames = end.frames - start.frames
        let hitches = end.hitches - start.hitches
        print("FEEDPROOF streaming frames=\(frames) hitches=\(hitches) ratio=\(Double(hitches) / Double(max(1, frames)))")
        XCTAssertLessThanOrEqual(end.distance, 1, "pinned through the stream")
        XCTAssertGreaterThan(frames, 200, "the display link kept running")
        XCTAssertLessThan(Double(hitches) / Double(max(1, frames)), 0.05, "fewer than 5% late frames")
    }

    // MARK: - 10. Long thread

    private func historyRequests(_ counter: String = "historyRequests") throws -> Int {
        let stats = try JSONSerialization.jsonObject(with: try get("stats")) as? [String: Any]
        return try XCTUnwrap(stats?[counter] as? Int)
    }

    private func probeField(_ name: String) throws -> Int {
        let value = try XCTUnwrap(probeElement.value as? String)
        let field = value.split(separator: " ").first { $0.hasPrefix(name + "=") }
        return Int(field?.split(separator: "=").last ?? "") ?? -1
    }

    /// Opens "long" (200 turns, four commands each) and reports how fast it draws, how many rows
    /// the feed holds, how long the main thread stalls and how many server pages it fetched.
    @discardableResult
    private func openLong(_ label: String = "cold", launch: Bool = true) throws -> (firstMs: Int, rows: Int, gap: Int, hangEndMs: Int, pages: Int) {
        if launch { app.launch() }
        let row = app.descendants(matching: .any)["inbox.thread.long"]
        XCTAssertTrue(row.waitForExistence(timeout: 30), "inbox row long")
        let pagesBefore = try historyRequests()
        let tap = Date()
        row.tap()
        XCTAssertTrue(probeElement.waitForExistence(timeout: 10), "feed probe")
        var firstMs = -1
        while Date().timeIntervalSince(tap) < 10 {
            if try probe().rows > 1 {
                firstMs = Int(Date().timeIntervalSince(tap) * 1000)
                break
            }
            wait(0.05)
        }
        var samples: [String] = []
        for at in [1.0, 3.0, 6.0] {
            wait(max(0, at - Date().timeIntervalSince(tap)))
            samples.append("t=\(at) n=\(try probe().rows) hitch=\(try probe().hitches) gap=\(try probeField("gap")) hang=\(try probeField("hang"))")
        }
        let state = try probe()
        let result = (firstMs, state.rows, try probeField("gap"), try probeField("hang"), try historyRequests() - pagesBefore)
        print("FEEDPROOF long open \(label) first=\(firstMs)ms \(samples.joined(separator: " | ")) pages=\(result.4)")
        shot("feed-10-long-open-\(label)")
        return result
    }

    /// A long thread opens on its newest turns and draws them without stalling: from the server,
    /// again from memory, and after a relaunch from the device.
    func test10LongThreadOpens() throws {
        // The server tail holds ten turns with three rows each (prompt, folded commands, reply).
        let open = try openLong("cold")
        XCTAssertGreaterThan(open.firstMs, 0, "the feed drew rows")
        XCTAssertLessThanOrEqual(try probe().distance, 1, "opens at the end")
        XCTAssertLessThanOrEqual(open.rows, 31, "at most the newest server page")
        XCTAssertEqual(open.pages, 0, "no older page without scrolling")

        app.buttons["Back"].firstMatch.tap()
        wait(1)
        let memory = try openLong("memory", launch: false)
        XCTAssertLessThanOrEqual(try probe().distance, 1, "reopens at the end")
        XCTAssertLessThanOrEqual(memory.rows, 31, "reopened on one page")
        XCTAssertEqual(memory.pages, 0)

        // Back to the inbox first, so the relaunch shows it instead of restoring the thread.
        app.buttons["Back"].firstMatch.tap()
        wait(2)
        app.terminate()
        app.launchArguments = []
        let device = try openLong("device")
        XCTAssertLessThanOrEqual(try probe().distance, 1, "opens at the end from the device")
        XCTAssertLessThanOrEqual(device.rows, 31, "the device copy is bounded too")
        XCTAssertEqual(device.pages, 0, "no older page without scrolling")
    }

    /// Back from a thread opened from a link in an older turn returns to that turn, with the
    /// link at the same offset even if the cached page boundaries changed.
    func test12BackFromALinkedThreadKeepsThePlace() throws {
        try openLong("back")
        let feed = app.descendants(matching: .any)["thread.feed"]
        let linkText = "Open child thread 188"
        let link = app.links.matching(NSPredicate(format: "label CONTAINS %@", linkText)).firstMatch
        let text = app.staticTexts.containing(NSPredicate(format: "label CONTAINS %@", linkText)).firstMatch
        for _ in 0..<16 where !(link.exists && link.isHittable) && !(text.exists && text.isHittable) {
            feed.swipeDown(velocity: .slow)
            wait(1.0)
        }
        let target = link.exists ? link : text
        XCTAssertTrue(target.waitForExistence(timeout: 5), "the link in reply 188")
        // Bring it well into view, away from the bars.
        for _ in 0..<4 where target.frame.minY < 200 { drag(from: 0.4, to: 0.55) }
        wait(1.0)
        let rows = try probe().rows
        let y = target.frame.minY
        XCTAssertGreaterThan(rows, 15, "older turns were drawn")
        shot("feed-12-before-link")
        if link.exists { link.tap() } else {
            text.coordinate(withNormalizedOffset: CGVector(dx: 0.6, dy: 0.5)).tap()
        }
        let child = app.staticTexts.containing(NSPredicate(format: "label BEGINSWITH %@", "Filler thread 0")).firstMatch
        XCTAssertTrue(child.waitForExistence(timeout: 10), "the linked thread opened")
        wait(1.0)
        app.buttons["Back"].firstMatch.tap()
        wait(2.0)
        let back = try probe()
        shot("feed-12-after-back")
        print("FEEDPROOF back probe=\(probeElement.value as? String ?? "")")
        XCTAssertTrue(target.waitForExistence(timeout: 10), "back on the turn with the link")
        print("FEEDPROOF back rows=\(rows)->\(back.rows) y=\(y)->\(target.frame.minY)")
        XCTAssertLessThanOrEqual(back.rows, 120)
        XCTAssertTrue(target.isHittable, "the link is still in view")
        XCTAssertEqual(target.frame.minY, y, accuracy: 30, "where it was")
    }

    private func anchor() throws -> (item: String, offset: Int) {
        let value = try XCTUnwrap(probeElement.value as? String)
        let field = try XCTUnwrap(value.split(separator: " ").first { $0.hasPrefix("anchor=") })
        let item = String(field.dropFirst("anchor=".count))
        XCTAssertNotEqual(item, "-")
        return (item, try probeField("off"))
    }

    private func assertPosition(_ expected: (item: String, offset: Int)) throws {
        let current = try anchor()
        XCTAssertEqual(current.item, expected.item)
        XCTAssertEqual(Double(current.offset), Double(expected.offset), accuracy: 3)
    }

    private func checkWindow() throws {
        let state = try probe()
        // Up to three 75-item pages with four commands folded per six items.
        XCTAssertLessThanOrEqual(state.rows, 120)
        let measured = try probeField("measured")
        XCTAssertGreaterThan(measured, 0)
        XCTAssertLessThanOrEqual(measured, state.rows)
        if try probeField("newer") == 1 { XCTAssertFalse(state.pinned) }
    }

    private func choosePrompt(_ number: Int) {
        app.buttons["thread.moreButton"].tap()
        let outline = app.buttons["Thread outline"]
        XCTAssertTrue(outline.waitForExistence(timeout: 5), "outline row")
        outline.tap()
        let search = app.searchFields.firstMatch
        XCTAssertTrue(search.waitForExistence(timeout: 10), "outline search")
        search.tap()
        search.typeText("Question \(number):")
        let marker = app.buttons.matching(NSPredicate(format: "label CONTAINS %@", "Question \(number):")).firstMatch
        XCTAssertTrue(marker.waitForExistence(timeout: 10), "outline marker")
        marker.tap()
    }

    func test11LongThreadPagesAndJumps() throws {
        try openLong("paging")
        let feed = app.descendants(matching: .any)["thread.feed"]
        let start = try historyRequests()
        // Move far enough to evict the live end. Repeated callbacks in a drag must coalesce.
        for _ in 0..<24 {
            feed.swipeDown(velocity: .fast)
            wait(0.45)
            try checkWindow()
            if try historyRequests() >= start + 4 { break }
        }
        XCTAssertEqual(try probeField("newer"), 1)
        XCTAssertTrue((4...6).contains(try historyRequests() - start))
        shot("feed-11-long-paged")

        let before = try historyRequests()
        // Keep the newer paging path well clear of the pages just saved near the live tail.
        choosePrompt(40)
        let prompt = text("Question 40:")
        XCTAssertTrue(prompt.waitForExistence(timeout: 10))
        wait(0.8)
        XCTAssertTrue(prompt.isHittable)
        XCTAssertEqual(try historyRequests() - before, 1)
        XCTAssertEqual(try historyRequests("aroundRequests"), 1)
        try checkWindow()
        shot("feed-11-long-jump")

        for _ in 0..<24 {
            feed.swipeUp(velocity: .fast)
            wait(0.45)
            try checkWindow()
            if try historyRequests("afterRequests") >= 4 { break }
        }
        XCTAssertTrue((4...6).contains(try historyRequests("afterRequests")))
        XCTAssertGreaterThanOrEqual(try probeField("changes"), 8)
        XCTAssertLessThanOrEqual(try probeField("drift"), 1, "stable row on prepend and eviction")
        XCTAssertTrue(jump.isHittable)
        jump.tap()
        XCTAssertTrue(text("Reply 200.").waitForExistence(timeout: 10))
        wait(0.5)
        XCTAssertTrue(try probe().pinned)
        XCTAssertLessThanOrEqual(try probe().distance, 1)
    }

    /// Keep a partially visible row across an authoritative refresh, a visit to the inbox,
    /// and a process restart (no parked Rust state or collection view survives).
    func test13RestoreHistoryAfterEviction() throws {
        try openLong("restore")
        choosePrompt(120)
        XCTAssertTrue(text("Question 120:").waitForExistence(timeout: 10))
        wait(0.8)
        drag(from: 0.62, to: 0.43)
        wait(0.8)
        let place = try anchor()
        let before = try historyRequests()
        try get("refresh-long")
        wait(2)
        try assertPosition(place)
        XCTAssertLessThanOrEqual(try historyRequests() - before, 1)

        app.buttons["Back"].firstMatch.tap()
        wait(1)
        let memory = try openLong("return", launch: false)
        XCTAssertLessThanOrEqual(memory.pages, 1)
        try assertPosition(place)

        // This time terminate on the thread. Launch restores the saved route directly.
        app.terminate()
        app.launchArguments = []
        let requests = try historyRequests()
        app.launch()
        try waitForRows()
        XCTAssertTrue(jump.waitForExistence(timeout: 10))
        wait(1)
        XCTAssertLessThanOrEqual(try historyRequests() - requests, 1)
        try checkWindow()
        try assertPosition(place)
    }

    func test14RetryDistantJump() throws {
        try openLong("retry")
        let before = try historyRequests()
        try get("fail-next-history")
        choosePrompt(120)
        let retry = app.buttons["thread.historyNotice"]
        XCTAssertTrue(retry.waitForExistence(timeout: 10))
        XCTAssertEqual(try historyRequests() - before, 1)
        XCTAssertTrue(try probe().pinned)
        retry.tap()
        XCTAssertTrue(text("Question 120:").waitForExistence(timeout: 10))
        XCTAssertEqual(try historyRequests() - before, 2)
        try checkWindow()
    }

    /// Reproduces continuous human finger dragging upward on tall unmeasured rows ("tall") and
    /// across page boundaries ("long") immediately after opening, checking monotonic upward motion.
    func test15ContinuousUpwardDrag() throws {
        // 1. Tall thread with images + long code replies: drag immediately after rows appear.
        openThread("tall")
        try waitForRows()
        var distances: [Double] = []
        for step in 0..<8 {
            let before = try probe()
            drag(from: 0.25, to: 0.80, hold: 0.05)
            let after = try probe()
            distances.append(after.distance)
            print("FEEDPROOF tall-drag step=\(step) dist=\(Int(before.distance))->\(Int(after.distance)) y=\(Int(before.y))->\(Int(after.y)) pin=\(after.pinned) meas=\(try probeField("measured"))/\(after.rows)")
            XCTAssertFalse(after.pinned, "step \(step): must stay unpinned during continuous upward drag")
            XCTAssertGreaterThan(after.distance, before.distance - 20, "step \(step): must not jump back toward bottom (\(before.distance) -> \(after.distance))")
        }
        app.terminate()

        // 2. Long thread with pagination: drag continuously upward across page boundaries.
        openThread("long")
        try waitForRows()
        for step in 0..<10 {
            let before = try probe()
            drag(from: 0.25, to: 0.82, hold: 0.05)
            let after = try probe()
            print("FEEDPROOF long-drag step=\(step) dist=\(Int(before.distance))->\(Int(after.distance)) y=\(Int(before.y))->\(Int(after.y)) pin=\(after.pinned) n=\(after.rows) meas=\(try probeField("measured")) pages=\(try historyRequests()) drift=\(try probeField("drift"))")
            XCTAssertFalse(after.pinned, "long step \(step): must stay unpinned")
        }
    }

    /// Reproduces upward flicking + dragging during fast 40ms live streaming (real LLM token cadence)
    /// AND rapid upward flicking through paginated threads, asserting smooth frame times and zero snap-back.
    func test17FlickUpWhileStreamingAndPaging() throws {
        final class StopFlag: @unchecked Sendable {
            private let lock = NSLock()
            private var stopped = false
            var isStopped: Bool {
                lock.lock(); defer { lock.unlock() }
                return stopped
            }
            func stop() {
                lock.lock(); defer { lock.unlock() }
                stopped = true
            }
        }

        // Part A: Active streaming at ~40ms token cadence while flicking/dragging upward from bottom.
        openThread("stream")
        try waitForRows()
        let server = self.server
        let stopFlag = StopFlag()
        let streamer = Thread {
            while !stopFlag.isStopped {
                _ = try? Data(contentsOf: URL(string: server + "/grow?lines=1")!)
                Thread.sleep(forTimeInterval: 0.04)
            }
        }
        streamer.start()
        defer { stopFlag.stop() }
        wait(0.3)

        let feed = app.descendants(matching: .any)["thread.feed"]
        let initialY = try probe().y
        for step in 0..<8 {
            let before = try probe()
            if step % 2 == 0 {
                feed.swipeDown(velocity: .fast)
            } else {
                drag(from: 0.28, to: 0.80, hold: 0.0)
            }
            wait(0.25)
            let after = try probe()
            let gap = try probeField("gap")
            print("FEEDPROOF stream-flick step=\(step) dist=\(Int(before.distance))->\(Int(after.distance)) y=\(Int(before.y))->\(Int(after.y)) pin=\(after.pinned) hitch=\(after.hitches) gap=\(gap)")
            XCTAssertFalse(after.pinned, "stream step \(step): must stay unpinned while flicking upward")
            XCTAssertLessThan(after.y, before.y - 80, "stream step \(step): upward flick must advance smoothly without snapping back")
            XCTAssertLessThan(gap, 180, "stream step \(step): main thread must not stall during upward scroll (gap=\(gap)ms)")
        }
        stopFlag.stop()
        wait(0.3)
        let finalStream = try probe()
        print("FEEDPROOF stream-final dist=\(Int(finalStream.distance)) y=\(Int(finalStream.y)) pin=\(finalStream.pinned) hitch=\(finalStream.hitches) gap=\(try probeField("gap"))")
        XCTAssertLessThan(finalStream.y, initialY - 2500, "cumulative upward scroll during streaming must travel smoothly up the thread")
        app.terminate()

        // Part B: Fast upward flicking on "long" immediately upon open (across unmeasured rows + page boundaries).
        openThread("long")
        XCTAssertTrue(probeElement.waitForExistence(timeout: 10), "feed probe")
        while try probe().rows < 2 { wait(0.05) }
        for step in 0..<12 {
            let before = try probe()
            feed.swipeDown(velocity: .fast)
            wait(0.15)
            let after = try probe()
            print("FEEDPROOF long-fastflick step=\(step) dist=\(Int(before.distance))->\(Int(after.distance)) y=\(Int(before.y))->\(Int(after.y)) pin=\(after.pinned) n=\(after.rows) meas=\(try probeField("measured")) pages=\(try historyRequests()) drift=\(try probeField("drift")) chg=\(try probeField("changes"))")
            XCTAssertFalse(after.pinned, "long step \(step): must stay unpinned")
        }
        XCTAssertGreaterThanOrEqual(try historyRequests(), 1, "rapid upward flicking must paginate earlier history")
        XCTAssertLessThanOrEqual(try probeField("drift"), 1, "page prepends during rapid upward flicking must not drift")
    }
}
