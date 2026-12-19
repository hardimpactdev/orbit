import WebKit
import XCTest
@testable import Conn

/// The iPhone panel host and bridge against real WebKit and real TLS: panels are served over
/// HTTPS by a loopback server whose leaf the test Fleet Root CA signs. The scheme pre-action
/// (`scripts/install-panel-test-root-ca.sh`) installs that CA in the simulator with
/// `xcrun simctl keychain <udid> add-root-cert`; the host never overrides `serverTrust`, so these
/// tests fail, never skip, when the CA is not trusted.
@MainActor
final class PanelBridgeTests: XCTestCase {
    /// A synthetic credential a server, Orbit or a proxy might attach. It must never reach a page.
    private static let sentinel = "synthetic-panel-credential-5f0c2e"

    private var server: PanelTestServer!
    private var plain: PanelTestServer!
    private var recorder: PanelBridgeRecorder!
    private var actions: PanelHostActionRecorder!
    private var host: PanelWebHost!

    override func setUp() async throws {
        recorder = PanelBridgeRecorder()
        actions = PanelHostActionRecorder()
        plain = try await PanelTestServer(identity: nil) { path, _ in
            .init(body: "<!doctype html><title>plain \(path)</title>")
        }
        let plainPort = plain.port
        server = try await PanelTestServer(identity: "panel-test-leaf") { path, port in
            Self.route(path, port: port, plainPort: plainPort)
        }
        host = PanelWebHost(send: recorder.send, authorizeHostAction: actions.authorize)
    }

    override func tearDown() async throws {
        host?.teardown()
        recorder?.release()
        actions?.release()
        server?.stop()
        plain?.stop()
        host = nil
    }

    /// The pages the panel server serves. None carries a script but `/frame`'s.
    nonisolated private static func route(_ path: String, port: UInt16, plainPort: UInt16) -> PanelTestServer.Response {
        switch path {
        case "/app":
            return .init(body: appMarkup)
        case "/frame":
            return .init(body: """
            <!doctype html><title>frame</title><script>
            window.result = window.webkit.messageHandlers.connPanel.postMessage({method: 'GET', url: '/data'})
              .then(() => 'answered', e => 'rejected:' + e.message);
            </script>
            """)
        case "/other":
            return .init(body: "<!doctype html><title>other</title><p>other</p>")
        case "/redirect-http":
            return .init(status: "302 Found", headers: ["location: http://localhost:\(plainPort)/app"])
        case "/redirect-foreign":
            return .init(status: "302 Found", headers: ["location: https://127.0.0.1:\(port)/app"])
        case "/download":
            // A showable type sent as an attachment: WebKit asks the response policy at once. (For
            // a type it cannot show, iOS WebKit first spends seconds probing it, which made this
            // case slow and flaky; that branch is covered by the pure policy test.)
            return .init(headers: ["content-type: text/plain; charset=utf-8", "x-content-type-options: nosniff",
                                   "content-disposition: attachment; filename=x.txt"], body: "x")
        default:
            return .init(status: "404 Not Found", body: "")
        }
    }

    nonisolated private static let appMarkup =
        #"<!doctype html><html><head><meta charset="utf-8"><title>Panel</title></head><body><h1 id="t">Panel</h1><iframe id="f" src="/frame"></iframe></body></html>"#

    private func panel(_ path: String = "/app", port: UInt16? = nil, scheme: String = "https", host name: String = "localhost") -> FfiOrbitPanel {
        FfiOrbitPanel(
            id: "tasks", name: "Tasks", icon: nil, url: "\(scheme)://\(name):\(port ?? server.port)\(path)",
            previewActive: false, orbitProject: "orbit", orbitProjectId: 3, needsProject: false
        )
    }

    private var origin: String { "https://localhost:\(server.port)" }

    /// Loads the registered `/app` route and waits until the main document finished loading.
    private func loadApp() async throws {
        host.load(panel: panel(), profileId: 7)
        try await waitUntil("the panel to load over trusted TLS (is the test Fleet Root CA installed?)") {
            if case let .failed(text) = host.state { XCTFail("panel failed: \(text)"); return true }
            return host.state == .loaded
        }
        XCTAssertEqual(host.state, .loaded)
        XCTAssertEqual(host.bridge.committedOrigin, origin)
    }

    /// Posts `request` from the main frame and returns `{ok, reply}` or `{ok: false, error}`.
    private func post(_ request: [String: Any] = ["method": "GET", "url": "/data"]) async throws -> [String: Any] {
        let json = try await host.webView.callAsyncJavaScript("""
        try { const reply = await window.webkit.messageHandlers.connPanel.postMessage(request);
              return JSON.stringify({ok: true, reply}); }
        catch (e) { return JSON.stringify({ok: false, error: String(e && e.message || e)}); }
        """, arguments: ["request": request], contentWorld: .page) as? String
        return try XCTUnwrap(JSONSerialization.jsonObject(with: Data(XCTUnwrap(json).utf8)) as? [String: Any])
    }

    private func evaluate(_ script: String) async throws -> Any? {
        try await host.webView.callAsyncJavaScript(script, contentWorld: .page)
    }

    /// Starts a page-initiated main-frame navigation to `target`. The navigation is scheduled
    /// from a timer, so the script returns before the document unloads and any script error
    /// fails the test instead of being swallowed.
    private func navigateMainFrame(to target: String) async throws {
        let scheduled = try await host.webView.callAsyncJavaScript(
            "setTimeout(() => location.assign(target), 0); return true;",
            arguments: ["target": target], contentWorld: .page
        ) as? Bool
        XCTAssertEqual(scheduled, true, "could not schedule the navigation to \(target)")
    }

    /// Navigates the main frame to `target` and waits for this host to refuse it with `refusal`.
    private func expectRefusal(of target: String, _ refusal: PanelNavigationPolicy.Refusal) async throws {
        let before = host.refusals.count
        try await navigateMainFrame(to: target)
        try await waitUntil("\(target) to be refused") { host.refusals.count > before }
        XCTAssertEqual(Array(host.refusals[before...]), [refusal], target)
    }

    // MARK: Real TLS, main-frame bridge

    func testRegisteredPanelLoadsOverTrustedTLSAndOnlyItsMainFrameReachesRust() async throws {
        try await loadApp()
        let answer = try await post(["method": "post", "url": "/api/items", "headers": ["Accept": "application/json"], "body": "{}", "timeoutMs": 5000])
        XCTAssertEqual(answer["ok"] as? Bool, true, "\(answer)")
        let reply = try XCTUnwrap(answer["reply"] as? [String: Any])
        XCTAssertEqual(reply["status"] as? Int, 200)
        XCTAssertEqual(reply["text"] as? String, #"{"ok":true}"#)

        let request = try XCTUnwrap(recorder.requests.first)
        XCTAssertEqual(recorder.requests.count, 1)
        XCTAssertEqual(request.registrationId, "tasks")
        XCTAssertEqual(request.profileId, 7)
        XCTAssertEqual(request.route, panel().url)
        XCTAssertEqual(request.committedOrigin, origin)
        XCTAssertEqual(request.method, "post")
        XCTAssertEqual(request.url, "\(origin)/api/items")
        XCTAssertEqual(request.headers, [FfiPanelBridgeHeader(name: "Accept", value: "application/json")])
        XCTAssertEqual(request.body, Data("{}".utf8))
        XCTAssertEqual(request.timeoutMs, 5000)
    }

    func testUntrustedCertificateIsRefusedByDefaultEvaluation() async throws {
        let untrusted = try await PanelTestServer(identity: "panel-test-untrusted-leaf") { _, _ in .init(body: Self.appMarkup) }
        defer { untrusted.stop() }
        host.load(panel: panel(port: untrusted.port), profileId: 7)
        try await waitUntil("the untrusted panel to fail") { if case .failed = host.state { return true }; return false }
        XCTAssertEqual(host.state, .failed(PanelWebHost.untrustedText))
        XCTAssertNil(host.bridge.committedOrigin, "an untrusted document must never hold the bridge")
        XCTAssertNotEqual(host.webView.url?.path(), "/app")
        XCTAssertEqual(untrusted.hits("/"), 0, "no request may be sent over an untrusted TLS session")
    }

    // MARK: Required security cases

    func testSubframeMessageIsRejected() async throws {
        try await loadApp()
        var result: String?
        for _ in 0..<200 where result == nil {
            result = try await evaluate("""
            const frame = document.getElementById('f').contentWindow;
            return frame && frame.result ? await frame.result : null;
            """) as? String
            if result == nil { try await Task.sleep(for: .milliseconds(25)) }
        }
        XCTAssertEqual(result, "rejected:" + PanelBridge.Refusal.subframe.message)
        XCTAssertTrue(recorder.requests.isEmpty, "a subframe message reached Rust")
        XCTAssertEqual(server.hits("/frame"), 1, "the subframe was served from the panel's own origin")
    }

    func testMessageAfterNavigationIsRejected() async throws {
        try await loadApp()
        let firstGeneration = host.bridge.generation
        try await navigateMainFrame(to: "/other")
        try await waitUntil("the main frame to commit /other") { host.webView.url?.path() == "/other" && host.state == .loaded }
        XCTAssertGreaterThan(host.bridge.generation, firstGeneration)
        XCTAssertNil(host.bridge.committedOrigin, "a document off the registered route holds the bridge")

        let answer = try await post()
        XCTAssertEqual(answer["ok"] as? Bool, false)
        XCTAssertEqual(answer["error"] as? String, PanelBridge.Refusal.notCommitted.message)
        XCTAssertTrue(recorder.requests.isEmpty)

        // The registered route committed again is a new document with a new grant.
        try await navigateMainFrame(to: "/app")
        try await waitUntil("the main frame to commit /app again") { host.webView.url?.path() == "/app" && host.bridge.committedOrigin != nil }
        let again = try await post()
        XCTAssertEqual(again["ok"] as? Bool, true, "\(again)")
        XCTAssertEqual(recorder.requests.count, 1)
    }

    func testStaleAsyncReplyIsDropped() async throws {
        try await loadApp()
        recorder.hold(true)
        recorder.respond(with: FfiPanelBridgeResponse(status: 200, statusText: "OK", headers: [], body: Data("late \(Self.sentinel)".utf8), truncated: false))

        // Revoked in place: a registration change or profile unbinding while a request runs.
        _ = try await evaluate("""
        window.pending = window.webkit.messageHandlers.connPanel.postMessage({method: 'GET', url: '/slow'})
          .then(r => 'answered:' + JSON.stringify(r), e => 'rejected:' + e.message);
        return 0;
        """)
        try await waitUntil("the request to reach Rust") { recorder.requests.count == 1 }
        host.revokeBridge()
        recorder.release()
        let outcome = try await evaluate("return await window.pending") as? String
        XCTAssertEqual(outcome, "rejected:" + PanelBridge.Refusal.revoked.message)
        XCTAssertFalse(outcome?.contains(Self.sentinel) ?? true)
        XCTAssertEqual(host.bridge.droppedReplies, 1)

        // Revoked by navigation: the old document's reply is dropped, the new one gets nothing.
        host.reload()
        try await waitUntil("the reload") { host.state == .loaded && host.bridge.committedOrigin != nil }
        _ = try await evaluate("""
        window.webkit.messageHandlers.connPanel.postMessage({method: 'GET', url: '/slow'}); return 0;
        """)
        try await waitUntil("the second request to reach Rust") { recorder.requests.count == 2 }
        try await navigateMainFrame(to: "/other")
        try await waitUntil("the navigation") { host.webView.url?.path() == "/other" && host.state == .loaded }
        recorder.release()
        try await waitUntil("the stale reply to be dropped") { host.bridge.droppedReplies == 2 }
        let dom = try await evaluate("return document.documentElement.outerHTML") as? String
        XCTAssertFalse(dom?.contains(Self.sentinel) ?? true)
    }

    func testHTTPRegistrationAndRedirectsAreRefused() async throws {
        // An HTTP registration is never loaded, even on loopback where Rust allows it.
        host.load(panel: panel(port: plain.port, scheme: "http"), profileId: 7)
        XCTAssertEqual(host.state, .failed(PanelWebHost.notHTTPSRouteText))
        XCTAssertEqual(host.refusals, [.notHTTPS])
        XCTAssertNil(host.bridge.committedOrigin)

        // A redirect from the registered route down to HTTP, or to another origin. The redirect
        // itself is fetched; its target never is.
        for (path, refusal) in [("/redirect-http", PanelNavigationPolicy.Refusal.notHTTPS), ("/redirect-foreign", .foreignOrigin)] {
            let fresh = PanelWebHost(send: recorder.send)
            defer { fresh.teardown() }
            fresh.load(panel: panel(path), profileId: 7)
            try await waitUntil("\(path) to be served") { server.hits(path) == 1 }
            try await waitUntil("\(path) to be refused") { fresh.refusals.contains(refusal) }
            try await waitUntil("\(path) to fail") { if case .failed = fresh.state { return true }; return false }
            // No document committed (`webView.url` may still name the cancelled provisional URL).
            XCTAssertNil(fresh.bridge.committedOrigin)
            XCTAssertNotEqual(fresh.state, .loaded)
        }
        XCTAssertEqual(server.hits("/app"), 0, "the foreign redirect target was fetched")
        XCTAssertEqual(plain.hits("/"), 0, "the HTTP redirect target was fetched")
    }

    func testNonHTTPSAndForeignNavigationsFromAPanelAreRefused() async throws {
        try await loadApp()
        // One at a time: each navigation is refused before the next starts.
        try await expectRefusal(of: "http://localhost:\(plain.port)/app", .notHTTPS)
        try await expectRefusal(of: "data:text/html,<p>x", .notHTTPS)
        try await expectRefusal(of: "conn://thread/a/b", .notHTTPS)
        try await expectRefusal(of: "https://127.0.0.1:\(server.port)/other", .foreignOrigin)

        // Each was refused before any load, so the document keeps its grant.
        let location = try await evaluate("return location.href") as? String
        XCTAssertEqual(location, panel().url)
        XCTAssertEqual(host.bridge.committedOrigin, origin, "a refused navigation leaves the document and its grant")
        XCTAssertEqual(host.state, .loaded)
        XCTAssertEqual(plain.hits("/"), 0, "the HTTP downgrade was fetched")
        XCTAssertEqual(server.hits("/other"), 0, "the foreign navigation was fetched")
    }

    func testPopupsAreRefused() async throws {
        try await loadApp()
        // `window.open` gets no window.
        let opened = try await evaluate("return window.open('/other?open') === null") as? Bool
        XCTAssertEqual(opened, true, "window.open returned a window")

        // A `target=_blank` link asks for a new window, which the policy refuses.
        let before = host.refusals.count
        _ = try await evaluate("""
        const a = document.createElement('a'); a.href = '/other?popup'; a.target = '_blank';
        document.body.appendChild(a); a.click(); return 0;
        """)
        try await waitUntil("the target=_blank link to be refused") { host.refusals.count > before }
        XCTAssertEqual(Array(host.refusals[before...]), [.popup])

        let location = try await evaluate("return location.href") as? String
        XCTAssertEqual(location, panel().url)
        XCTAssertEqual(host.bridge.committedOrigin, origin)
        XCTAssertEqual(server.hits("/other"), 0, "a popup was fetched")
    }

    func testDownloadIsRefused() async throws {
        try await loadApp()
        try await navigateMainFrame(to: "/download")
        // The navigation started and reached the server; its response is what gets refused.
        try await waitUntil("the download to be requested") { server.hits("/download") == 1 }
        try await waitUntil("the download to be refused") { host.refusals.contains(.download) }
        XCTAssertEqual(host.refusals, [.download])
        // The cancelled response never replaced the document (`webView.url` may still name the
        // cancelled provisional URL; the document's own location is the truth).
        let location = try await evaluate("return location.href") as? String
        XCTAssertEqual(location, panel().url)
    }

    func testNoTokenOrCredentialReachesThePage() async throws {
        recorder.respond(with: FfiPanelBridgeResponse(
            status: 200, statusText: "OK",
            headers: [
                FfiPanelBridgeHeader(name: "content-type", value: "text/plain"),
                FfiPanelBridgeHeader(name: "set-cookie", value: "session=\(Self.sentinel)"),
                FfiPanelBridgeHeader(name: "authorization", value: "Bearer \(Self.sentinel)"),
                FfiPanelBridgeHeader(name: "www-authenticate", value: "Bearer realm=\(Self.sentinel)"),
            ],
            body: Data("hello".utf8), truncated: false
        ))
        try await loadApp()
        let answer = try await post()
        let serialized = String(decoding: try JSONSerialization.data(withJSONObject: answer), as: UTF8.self)
        XCTAssertFalse(serialized.contains(Self.sentinel), serialized)
        XCTAssertEqual((answer["reply"] as? [String: Any])?["headers"] as? [String: String], ["content-type": "text/plain"])

        // The document is exactly what the panel's server sent: nothing injected.
        let markup = try await evaluate("return '<!doctype html>' + document.documentElement.outerHTML") as? String
        let dom = try XCTUnwrap(markup)
        let scripts = try await evaluate("return document.scripts.length") as? Int
        XCTAssertEqual(scripts, 0)
        XCTAssertFalse(dom.contains(Self.sentinel))
        XCTAssertFalse(dom.lowercased().contains("token"))
        XCTAssertTrue(host.webView.configuration.userContentController.userScripts.isEmpty)

        // No URL parameter, cookie or storage, and no global but WebKit's handler.
        XCTAssertEqual(host.webView.url?.absoluteString, panel().url)
        let query = try await evaluate("return location.search + location.hash") as? String
        let cookie = try await evaluate("return document.cookie") as? String
        let storage = try await evaluate("return localStorage.length + sessionStorage.length") as? Int
        XCTAssertEqual(query, "")
        XCTAssertEqual(cookie, "")
        XCTAssertEqual(storage, 0)
        let cookies = await host.webView.configuration.websiteDataStore.httpCookieStore.allCookies()
        XCTAssertTrue(cookies.isEmpty)
        let globalNames = try await evaluate("""
        const clean = document.createElement('iframe'); clean.srcdoc = ''; document.body.appendChild(clean);
        const base = new Set(Object.getOwnPropertyNames(clean.contentWindow));
        return Object.getOwnPropertyNames(window).filter(name => !base.has(name) && !/^\\d+$/.test(name));
        """) as? [String]
        let globals = try XCTUnwrap(globalNames)
        XCTAssertTrue(Set(globals).isSubset(of: ["webkit", "f"]), "unexpected globals: \(globals)")
        let handlerKeys = try await evaluate("return JSON.stringify(window.webkit.messageHandlers.connPanel)") as? String
        XCTAssertFalse(handlerKeys?.contains(Self.sentinel) ?? false)

        // WebKit's own requests to the panel carried no credential.
        for head in server.receivedHeads {
            XCTAssertFalse(head.contains("authorization:") || head.contains("cookie:") || head.contains(Self.sentinel), head)
            XCTAssertFalse(head.split(separator: "\r\n").first?.contains("?") ?? false, head)
        }
    }

    // MARK: Native pull request code handoff

    /// The canonical `openPullRequestCode` message, as Desktop (`6F-4`) accepts it.
    nonisolated static func handoffMessage(_ overrides: [String: Any] = [:]) -> [String: Any] {
        var message: [String: Any] = [
            "action": "openPullRequestCode", "repository": "acme/widgets", "number": 42,
            "baseSha": String(repeating: "a", count: 40), "headSha": String(repeating: "b", count: 64),
            "environmentId": "env-1", "host": "github.com", "expectedAccountId": "583231",
            "path": "src/new.rs", "oldPath": "src/old.rs", "line": 12, "side": "right", "scrollTop": 480,
        ]
        for (key, value) in overrides { message[key] = value }
        return message
    }

    func testHandoffFromTheGrantedDocumentOpensNativeCodeAndRevealsNothing() async throws {
        try await loadApp()
        var opened: [PullRequestCodeHandoff] = []
        host.bridge.onPullRequestCode = { opened.append($0) }
        let answer = try await post(Self.handoffMessage())
        XCTAssertEqual(answer["ok"] as? Bool, true, "\(answer)")
        XCTAssertEqual(answer["reply"] as? [String: Bool], ["opened": true], "the page learns only that Conn opened the code")
        XCTAssertTrue(recorder.requests.isEmpty, "a handoff never goes through Rust's fetch relay")
        let handoff = try XCTUnwrap(opened.first)
        XCTAssertEqual(opened.count, 1)
        XCTAssertEqual(handoff.repository, "acme/widgets")
        XCTAssertEqual(handoff.number, 42)
        XCTAssertEqual(handoff.revision.baseSha, String(repeating: "a", count: 40))
        XCTAssertEqual(handoff.revision.headSha, String(repeating: "b", count: 64))
        XCTAssertEqual(handoff.environmentId, "env-1")
        XCTAssertEqual(handoff.host, "github.com")
        XCTAssertEqual(handoff.expectedAccountId, "583231", "the PullRequestRef source-control account id, as sent")
        XCTAssertEqual(handoff.path, "src/new.rs")
        XCTAssertEqual(handoff.side, .right)
        XCTAssertEqual(handoff.scrollTop, 480)

        // The panel keeps its document while the native code is shown.
        XCTAssertEqual(host.bridge.committedOrigin, origin)
        XCTAssertEqual(host.webView.url?.absoluteString, panel().url)

        let partial = try await post(Self.handoffMessage(["headSha": "bbbbbbb"]))
        XCTAssertEqual(partial["ok"] as? Bool, false)
        XCTAssertEqual(opened.count, 1, "a partial revision never opens")
    }

    /// Subframes are refused by the same `authorize` every message passes
    /// (`testSubframeMessageIsRejected`); a handoff is checked before it is parsed.
    func testHandoffAfterNavigationIsRefused() async throws {
        try await loadApp()
        var opened = 0
        host.bridge.onPullRequestCode = { _ in opened += 1 }
        try await navigateMainFrame(to: "/other")
        try await waitUntil("the main frame to commit /other") { host.webView.url?.path() == "/other" && host.state == .loaded }
        let afterNavigation = try await post(Self.handoffMessage())
        XCTAssertEqual(afterNavigation["error"] as? String, PanelBridge.Refusal.notCommitted.message)
        XCTAssertEqual(opened, 0)
    }

    func testHandoffChecksRegistrationGenerationAndPayload() throws {
        let bridge = PanelBridge(send: recorder.send)
        let route = URL(string: panel().url)!
        bridge.attach(panel: panel(), profileId: 7)
        bridge.documentCommitted(url: route)
        let registration = try XCTUnwrap(bridge.registration)
        XCTAssertEqual(bridge.handoff(Self.handoffMessage(), registration: registration).failure, .unsupported,
                       "a host that shows no native code refuses every handoff")

        var opened: [PullRequestCodeHandoff] = []
        bridge.onPullRequestCode = { opened.append($0) }
        XCTAssertNil(bridge.handoff(Self.handoffMessage(), registration: registration).failure)
        XCTAssertEqual(opened.count, 1)

        guard case .malformed = bridge.handoff(Self.handoffMessage(["token": "x"]), registration: registration).failure else {
            return XCTFail("an unknown key was accepted")
        }
        bridge.revoke()
        XCTAssertEqual(bridge.handoff(Self.handoffMessage(), registration: registration).failure, .revoked)
        bridge.documentCommitted(url: route)
        let other = PanelBridge.Registration(panel: panel("/v2"), profileId: 7, origin: origin)
        XCTAssertEqual(bridge.handoff(Self.handoffMessage(), registration: other).failure, .revoked)
        XCTAssertEqual(opened.count, 1)
        XCTAssertTrue(recorder.requests.isEmpty)
    }

    // MARK: openTaskAgent host action

    /// The Tasks panel's `openTaskAgent`, in the `hostAction` envelope the panel sends on iPhone.
    nonisolated static func taskAgentMessage(_ overrides: [String: Any] = [:]) -> [String: Any] {
        var action: [String: Any] = [
            "action": "openTaskAgent", "environmentId": "env-01J.task:624", "threadId": "thread_9f2c-1",
            "taskId": 624, "agentLabel": "Implementer",
        ]
        for (key, value) in overrides { action[key] = value }
        return ["hostAction": action]
    }

    private func errorCode(_ reply: [String: Any]) -> String? {
        (reply["error"] as? [String: Any])?["code"] as? String
    }

    /// `"ok"` or the refusal's code: a host action's reply as a `Sendable` value.
    nonisolated private static func outcome(_ reply: [String: Any]) -> String {
        reply["ok"] as? Bool == true ? "ok" : ((reply["error"] as? [String: Any])?["code"] as? String ?? "unreadable")
    }

    func testTaskAgentFromTheGrantedDocumentOpensTheExactThreadAndRevealsNothing() async throws {
        try await loadApp()
        var opened: [TaskAgentHandoff] = []
        host.bridge.onTaskAgent = { opened.append($0) }
        let answer = try await post(Self.taskAgentMessage())
        XCTAssertEqual(answer["ok"] as? Bool, true, "\(answer)")
        let reply = try XCTUnwrap(answer["reply"] as? [String: Any])
        XCTAssertEqual(reply as NSDictionary, ["ok": true] as NSDictionary, "the page learns only that Conn opened it")
        XCTAssertTrue(recorder.requests.isEmpty, "a host action never goes through Rust's fetch relay")

        let request = try XCTUnwrap(actions.requests.first)
        XCTAssertEqual(actions.requests.count, 1)
        XCTAssertEqual(request.registrationId, "tasks")
        XCTAssertEqual(request.profileId, 7)
        XCTAssertEqual(request.route, panel().url)
        XCTAssertEqual(request.committedOrigin, origin)
        XCTAssertEqual(request.action, .openTaskAgent(
            environmentId: "env-01J.task:624", threadId: "thread_9f2c-1", taskId: 624, agentLabel: "Implementer"
        ))
        XCTAssertEqual(opened, [TaskAgentHandoff(
            environmentId: "env-01J.task:624", threadId: "thread_9f2c-1", taskId: 624, agentLabel: "Implementer"
        )])
        // The panel keeps its document beneath the native thread.
        XCTAssertEqual(host.bridge.committedOrigin, origin)
        XCTAssertEqual(host.webView.url?.absoluteString, panel().url)

        let refused = try await post(Self.taskAgentMessage(["threadId": "../t"]))
        XCTAssertEqual(refused["ok"] as? Bool, true, "a refusal is an answer, not a rejected promise")
        let refusal = try XCTUnwrap(refused["reply"] as? [String: Any])
        XCTAssertEqual(refusal["ok"] as? Bool, false)
        XCTAssertEqual(errorCode(refusal), "invalid_request")
        XCTAssertEqual(opened.count, 1)
        XCTAssertEqual(actions.requests.count, 1, "an invalid ID never reaches Rust")
    }

    func testTaskAgentAfterNavigationIsRefusedAndNavigatesNowhere() async throws {
        try await loadApp()
        var opened = 0
        host.bridge.onTaskAgent = { _ in opened += 1 }
        try await navigateMainFrame(to: "/other")
        try await waitUntil("the main frame to commit /other") { host.webView.url?.path() == "/other" && host.state == .loaded }
        let answer = try await post(Self.taskAgentMessage())
        let reply = try XCTUnwrap(answer["reply"] as? [String: Any], "\(answer)")
        XCTAssertEqual(reply["ok"] as? Bool, false)
        XCTAssertEqual(errorCode(reply), "not_committed")
        XCTAssertEqual(opened, 0)
        XCTAssertTrue(actions.requests.isEmpty)
    }

    func testTaskAgentChecksGrantGenerationAndRustAuthorization() async throws {
        let bridge = PanelBridge(send: recorder.send, authorizeHostAction: actions.authorize)
        let route = URL(string: panel().url)!
        bridge.attach(panel: panel(), profileId: 7)
        bridge.documentCommitted(url: route)
        let registration = try XCTUnwrap(bridge.registration)
        func code(_ reply: [String: Any]) -> String? { errorCode(reply) }

        var reply = await bridge.hostAction(Self.taskAgentMessage(), registration: registration)
        XCTAssertEqual(code(reply), "unsupported", "a host that opens no thread refuses every action")
        XCTAssertTrue(actions.requests.isEmpty)

        var opened: [TaskAgentHandoff] = []
        bridge.onTaskAgent = { opened.append($0) }
        reply = await bridge.hostAction(Self.taskAgentMessage(), registration: registration)
        XCTAssertEqual(reply["ok"] as? Bool, true)
        XCTAssertEqual(opened.map(\.threadId), ["thread_9f2c-1"])

        // A bridge without Rust's authorizer opens nothing.
        let unauthorized = PanelBridge(send: recorder.send)
        unauthorized.attach(panel: panel(), profileId: 7)
        unauthorized.documentCommitted(url: route)
        unauthorized.onTaskAgent = { opened.append($0) }
        reply = await unauthorized.hostAction(Self.taskAgentMessage(), registration: try XCTUnwrap(unauthorized.registration))
        XCTAssertEqual(code(reply), "unsupported")

        // Payload checks come before Rust.
        reply = await bridge.hostAction(Self.taskAgentMessage(["action": "openTab"]), registration: registration)
        XCTAssertEqual(code(reply), "unsupported_action")
        reply = await bridge.hostAction(Self.taskAgentMessage(["token": "x"]), registration: registration)
        XCTAssertEqual(code(reply), "invalid_request")
        XCTAssertEqual(actions.requests.count, 1)

        // Rust refuses the binding (an ungranted registration, a moved route, a foreign origin).
        actions.fail(with: .BindingRefused(message: "This panel's registration does not enable the Conn bridge."))
        reply = await bridge.hostAction(Self.taskAgentMessage(), registration: registration)
        XCTAssertEqual(code(reply), "binding_refused")
        XCTAssertEqual((reply["error"] as? [String: Any])?["message"] as? String,
                       "This panel's registration does not enable the Conn bridge.")
        XCTAssertEqual(bridge.committedOrigin, origin, "a binding refusal keeps the grant")

        // An unregistered panel or a changed profile revokes the grant and reads the panels again.
        var invalidated = 0
        bridge.onRegistrationInvalid = { invalidated += 1 }
        actions.fail(with: .NotRegistered)
        reply = await bridge.hostAction(Self.taskAgentMessage(), registration: registration)
        XCTAssertEqual(code(reply), "not_registered")
        XCTAssertEqual(invalidated, 1)
        XCTAssertNil(bridge.committedOrigin)
        reply = await bridge.hostAction(Self.taskAgentMessage(), registration: registration)
        XCTAssertEqual(code(reply), "revoked", "a revoked document's action never reaches Rust")
        XCTAssertEqual(opened.count, 1)

        // A revocation while Rust authorizes drops the action: no navigation.
        actions.fail(with: nil)
        bridge.documentCommitted(url: route)
        actions.hold(true)
        let before = actions.requests.count
        let pending = Task { @MainActor in
            Self.outcome(await bridge.hostAction(Self.taskAgentMessage(), registration: registration))
        }
        try await waitUntil("the action to reach Rust") { actions.requests.count == before + 1 }
        bridge.revoke()
        actions.release()
        let dropped = await pending.value
        XCTAssertEqual(dropped, "revoked")
        XCTAssertEqual(bridge.droppedReplies, 1)
        XCTAssertEqual(opened.count, 1)

        // A registration change, too.
        bridge.documentCommitted(url: route)
        let other = PanelBridge.Registration(panel: panel("/v2"), profileId: 7, origin: origin)
        reply = await bridge.hostAction(Self.taskAgentMessage(), registration: other)
        XCTAssertEqual(code(reply), "revoked")

        // Host actions count toward the in-flight cap.
        actions.hold(true)
        let start = actions.requests.count
        var held: [Task<String, Never>] = []
        for _ in 0..<PanelBridge.maxPending {
            held.append(Task { @MainActor in
                Self.outcome(await bridge.hostAction(Self.taskAgentMessage(), registration: registration))
            })
        }
        try await waitUntil("eight actions in flight") { actions.requests.count == start + PanelBridge.maxPending }
        reply = await bridge.hostAction(Self.taskAgentMessage(), registration: registration)
        XCTAssertEqual(code(reply), "busy")
        actions.hold(false)
        actions.release()
        for task in held {
            let outcome = await task.value
            XCTAssertEqual(outcome, "ok")
        }
        XCTAssertEqual(opened.count, 1 + PanelBridge.maxPending)
        XCTAssertTrue(recorder.requests.isEmpty, "no host action used the fetch relay")
    }

    /// The bridge's handoff reaches `CoreStore.open` Hub-first, as `WorkspaceRootView` wires it:
    /// each live state (`asking`, `awaiting_approval`, `errored`) opens Hub's conversation pushed
    /// above the panel; history and a revocation open nothing and connect nothing.
    func testTaskAgentHandoffResolvesHubFirstForEveryState() async throws {
        let bridge = PanelBridge(send: recorder.send, authorizeHostAction: actions.authorize)
        bridge.attach(panel: panel(), profileId: 7)
        bridge.documentCommitted(url: URL(string: panel().url)!)
        let registration = try XCTUnwrap(bridge.registration)
        let answers: [(String, FfiAgentLinkDisposition)] = [
            ("asking", .live(link: FfiLiveAgentLink(taskId: 624, agentId: 1, role: .implementer, environmentId: "env-hub", threadId: "thread-asking"))),
            ("awaiting_approval", .live(link: FfiLiveAgentLink(taskId: 624, agentId: 2, role: .reviewer, environmentId: "env-hub", threadId: "thread-approval"))),
            ("errored", .live(link: FfiLiveAgentLink(taskId: 624, agentId: 3, role: nil, environmentId: "env-hub", threadId: "thread-errored"))),
            ("sleeping", .history(history: FfiAgentLinkHistory(taskId: 624, reason: .asleep, agentId: 1, attemptId: nil,
                                                               conversation: nil, state: .available, detail: nil))),
            ("deleted", .history(history: FfiAgentLinkHistory(taskId: 624, reason: .gone, agentId: 1, attemptId: nil,
                                                              conversation: nil, state: .archived, detail: nil))),
            ("revoked", .revoked(revocation: FfiAgentLinkRevocation(taskId: 624, reason: .accessRequired, message: "Access was revoked."))),
        ]
        for (state, answer) in answers {
            let asked = AskedTargets()
            let store = CoreStore(scope: "test-" + UUID().uuidString, deferOrbit: true)
            store.resolveAgentLink = { target in asked.targets.append(target); return answer }
            bridge.onTaskAgent = { store.open($0.link, push: true) }
            let reply = await bridge.hostAction(Self.taskAgentMessage(), registration: registration)
            XCTAssertEqual(reply as NSDictionary, ["ok": true] as NSDictionary, state)
            try await waitUntil("\(state): Hub to answer") { store.resolvingLink == nil }
            XCTAssertEqual(asked.targets.map(\.taskId), [624], "\(state): Hub is asked once, for the panel's task")
            XCTAssertTrue(store.linked.isEmpty, "\(state): no linked store is registered by the test store")
            switch answer {
            case let .live(live):
                XCTAssertEqual(store.pendingThreadLink?.link.environmentId, live.environmentId, state)
                XCTAssertEqual(store.pendingThreadLink?.link.threadId, live.threadId, state)
                XCTAssertEqual(store.pendingThreadLink?.push, true, "\(state): Back returns to the panel")
                XCTAssertNil(store.agentLinkNotice, state)
            case .history:
                XCTAssertNil(store.pendingLink, "\(state): history opens no thread and wakes nothing")
                XCTAssertEqual(store.agentLinkNotice?.push, true, state)
            case .revoked:
                XCTAssertNil(store.pendingLink, "\(state): fails closed")
                XCTAssertEqual(store.agentLinkNotice?.kind, .revoked)
            case .notTaskAgent:
                XCTFail(state)
            }
        }
        XCTAssertTrue(recorder.requests.isEmpty, "no handoff used the fetch relay")
    }

    func testTaskAgentParsingIsNarrowAndTyped() throws {
        XCTAssertTrue(TaskAgentHandoff.isHostAction(Self.taskAgentMessage()))
        XCTAssertFalse(TaskAgentHandoff.isHostAction(["method": "GET", "url": "/x"]))
        XCTAssertFalse(TaskAgentHandoff.isHostAction(Self.handoffMessage()))
        let full = try TaskAgentHandoff.parse(Self.taskAgentMessage())
        XCTAssertEqual(full, TaskAgentHandoff(environmentId: "env-01J.task:624", threadId: "thread_9f2c-1", taskId: 624, agentLabel: "Implementer"))
        let bare = try TaskAgentHandoff.parse(["hostAction": ["action": "openTaskAgent", "environmentId": "e", "threadId": "t", "taskId": NSNull()]])
        XCTAssertEqual(bare, TaskAgentHandoff(environmentId: "e", threadId: "t", taskId: nil, agentLabel: nil))
        // Desktop's `agentRole` is optional: a panel that sends it and one that omits it both work.
        let role = try TaskAgentHandoff.parse(Self.taskAgentMessage(["agentRole": "Reviewer"]))
        XCTAssertEqual(role.agentRole, "Reviewer")
        XCTAssertNil(full.agentRole, "a panel without agentRole still opens its agent")
        XCTAssertNil(try TaskAgentHandoff.parse(Self.taskAgentMessage(["agentRole": NSNull()])).agentRole)
        // The handoff resolves Hub-first with its task; without one it is a bare thread link.
        XCTAssertEqual(full.link, ThreadLink(environmentId: "env-01J.task:624", threadId: "thread_9f2c-1", taskId: 624))
        XCTAssertEqual(bare.link.target.taskId, nil)

        let long = String(repeating: "a", count: TaskAgentHandoff.maxIdBytes + 1)
        let invalid: [(String, Any)] = [
            ("text", "openTaskAgent"),
            ("not an object", ["hostAction": "openTaskAgent"]),
            ("extra envelope key", Self.taskAgentMessage().merging(["method": "GET"]) { a, _ in a }),
            ("extra key", Self.taskAgentMessage(["token": "x"])),
            ("missing environment", ["hostAction": ["action": "openTaskAgent", "threadId": "t"]]),
            ("missing thread", ["hostAction": ["action": "openTaskAgent", "environmentId": "e"]]),
            ("empty", Self.taskAgentMessage(["threadId": ""])),
            ("padded", Self.taskAgentMessage(["environmentId": " env"])),
            ("path", Self.taskAgentMessage(["threadId": "../t"])),
            ("url", Self.taskAgentMessage(["environmentId": "https://evil.test"])),
            ("query", Self.taskAgentMessage(["threadId": "t?token=x"])),
            ("long", Self.taskAgentMessage(["threadId": long])),
            ("unicode", Self.taskAgentMessage(["threadId": "t\u{2011}1"])),
            ("number id", Self.taskAgentMessage(["threadId": 7])),
            ("zero task", Self.taskAgentMessage(["taskId": 0])),
            ("fractional task", Self.taskAgentMessage(["taskId": 1.5])),
            ("bool task", Self.taskAgentMessage(["taskId": true])),
            ("string task", Self.taskAgentMessage(["taskId": "624"])),
            ("blank label", Self.taskAgentMessage(["agentLabel": "  "])),
            ("long label", Self.taskAgentMessage(["agentLabel": String(repeating: "x", count: TaskAgentHandoff.maxLabelCharacters + 1)])),
            ("blank role", Self.taskAgentMessage(["agentRole": " "])),
            ("number role", Self.taskAgentMessage(["agentRole": 1])),
            ("long role", Self.taskAgentMessage(["agentRole": String(repeating: "x", count: TaskAgentHandoff.maxLabelCharacters + 1)])),
        ]
        for (name, message) in invalid {
            XCTAssertThrowsError(try TaskAgentHandoff.parse(message), name) { error in
                XCTAssertEqual((error as? TaskAgentHandoff.Invalid)?.code, "invalid_request", name)
            }
        }
        XCTAssertThrowsError(try TaskAgentHandoff.parse(Self.taskAgentMessage(["action": "openTab"]))) { error in
            XCTAssertEqual((error as? TaskAgentHandoff.Invalid)?.code, "unsupported_action")
        }
    }

    // MARK: conn-ffi wiring

    func testConnFFIRefusesAnInvalidHostActionBeforeReadingTheProfile() async throws {
        let orbit = try OrbitCore(gatewayUrl: "https://127.0.0.1:9")
        let request = FfiPanelHostActionRequest(
            registrationId: "tasks", profileId: 7, route: panel().url, committedOrigin: origin,
            action: .openTaskAgent(environmentId: "env-1", threadId: "../t", taskId: nil, agentLabel: nil)
        )
        do {
            try await orbit.panelBridgeAuthorizeHostAction(request: request)
            XCTFail("an invalid thread ID was authorized")
        } catch let FfiPanelBridgeError.InvalidRequest(message) {
            XCTAssertFalse(message.isEmpty)
        }
    }

    func testConnFFIBridgeRefusesAnOutOfBoundsRequestBeforeSending() async throws {
        let orbit = try OrbitCore(gatewayUrl: "https://127.0.0.1:9")
        let request = FfiPanelBridgeRequest(
            registrationId: "tasks", profileId: 7, route: panel().url, committedOrigin: origin,
            method: "", url: "\(origin)/api", headers: [], body: nil, timeoutMs: nil
        )
        do {
            _ = try await orbit.panelBridgeSend(request: request)
            XCTFail("an empty method was sent")
        } catch let FfiPanelBridgeError.InvalidRequest(message) {
            XCTAssertFalse(message.isEmpty)
        }
        XCTAssertEqual(server.hits("/api"), 0)
    }

    // MARK: Pure checks

    func testAuthorizeChecksFrameOriginAndCommittedDocumentInOrder() {
        let bridge = PanelBridge(send: recorder.send)
        let route = URL(string: panel().url)!
        XCTAssertEqual(bridge.authorize(isMainFrame: true, securityOrigin: origin, documentURL: route).failure, .notAttached)
        bridge.attach(panel: panel(), profileId: 7)
        XCTAssertEqual(bridge.authorize(isMainFrame: true, securityOrigin: origin, documentURL: route).failure, .notCommitted)
        bridge.documentCommitted(url: route)
        XCTAssertEqual(bridge.committedOrigin, origin)
        XCTAssertNil(bridge.authorize(isMainFrame: true, securityOrigin: origin, documentURL: route).failure)
        XCTAssertEqual(bridge.authorize(isMainFrame: false, securityOrigin: origin, documentURL: route).failure, .subframe)
        XCTAssertEqual(bridge.authorize(isMainFrame: true, securityOrigin: "https://evil.test", documentURL: route).failure, .foreignOrigin)
        XCTAssertEqual(bridge.authorize(isMainFrame: true, securityOrigin: nil, documentURL: route).failure, .foreignOrigin)
        XCTAssertEqual(bridge.authorize(isMainFrame: true, securityOrigin: origin, documentURL: URL(string: "https://evil.test/app")).failure, .notCommitted)

        bridge.documentCommitted(url: URL(string: "\(origin)/elsewhere"))
        XCTAssertNil(bridge.committedOrigin, "only the registered route takes the grant")
        bridge.documentCommitted(url: URL(string: "\(origin)/app#section"))
        XCTAssertEqual(bridge.committedOrigin, origin)
        bridge.attach(panel: panel("/v2"), profileId: 7)
        XCTAssertNil(bridge.committedOrigin, "a registration change revokes the grant")
        bridge.documentCommitted(url: URL(string: "\(origin)/v2"))
        bridge.detach()
        XCTAssertNil(bridge.registration)
        XCTAssertEqual(bridge.authorize(isMainFrame: true, securityOrigin: origin, documentURL: route).failure, .notAttached)
    }

    func testNavigationPolicyAllowsOnlyHTTPSAtTheRegisteredOrigin() throws {
        XCTAssertNil(PanelNavigationPolicy(route: "http://localhost:8080/app"))
        XCTAssertNil(PanelNavigationPolicy(route: "https://user:pw@panel.test/app"))
        XCTAssertNil(PanelNavigationPolicy(route: "file:///app"))
        let policy = try XCTUnwrap(PanelNavigationPolicy(route: "https://Panel.Test:443/app"))
        XCTAssertEqual(policy.origin, "https://panel.test")
        func check(_ url: String, main: Bool = true, window: Bool = false) -> PanelNavigationPolicy.Refusal? {
            policy.refusal(for: URL(string: url), isMainFrame: main, opensWindow: window)
        }
        XCTAssertNil(check("https://panel.test/other?q=1"))
        XCTAssertNil(check("https://cdn.test/embed", main: false))
        XCTAssertEqual(check("http://panel.test/app"), .notHTTPS)
        XCTAssertEqual(check("http://cdn.test/embed", main: false), .notHTTPS)
        for scheme in ["data:text/html,x", "blob:https://panel.test/1", "about:blank", "javascript:alert(1)", "conn://thread/a/b", "file:///etc/hosts"] {
            XCTAssertEqual(check(scheme), .notHTTPS, scheme)
            XCTAssertEqual(check(scheme, main: false), .notHTTPS, scheme)
        }
        XCTAssertEqual(check("https://panel.test:8443/app"), .foreignOrigin)
        XCTAssertEqual(check("https://evil.test/app"), .foreignOrigin)
        XCTAssertEqual(check("https://panel.test/app", window: true), .popup)

        func response(_ url: String, show: Bool = true, disposition: String? = nil, main: Bool = true) -> PanelNavigationPolicy.Refusal? {
            policy.responseRefusal(for: URL(string: url), isMainFrame: main, canShowMIMEType: show, contentDisposition: disposition)
        }
        XCTAssertNil(response("https://panel.test/app"))
        XCTAssertNil(response("https://panel.test/app", disposition: "inline; filename=a.txt"))
        XCTAssertNil(response("https://panel.test/app", disposition: "attachmentfoo"))
        XCTAssertEqual(response("https://panel.test/x.bin", show: false), .download)
        XCTAssertEqual(response("https://panel.test/x.txt", disposition: "attachment"), .download)
        XCTAssertEqual(response("https://panel.test/x.txt", disposition: " Attachment; filename=x.txt"), .download)
        XCTAssertEqual(response("https://cdn.test/x.bin", show: false, main: false), .download)
        XCTAssertEqual(response("http://panel.test/app"), .notHTTPS)
        XCTAssertEqual(response("https://evil.test/app"), .foreignOrigin)
    }

    func testRequestParsingBindsTheRegistrationAndResolvesAgainstThePage() throws {
        let registration = PanelBridge.Registration(panel: panel(), profileId: 7, origin: origin)
        let base = URL(string: panel().url)
        let request = try PanelBridge.request(
            from: ["url": "items?x=1", "headers": [["X-A", "1"]], "bodyBase64": Data([1, 2]).base64EncodedString()],
            registration: registration, base: base
        )
        XCTAssertEqual(request.method, "GET")
        XCTAssertEqual(request.url, "\(origin)/items?x=1")
        XCTAssertEqual(request.headers, [FfiPanelBridgeHeader(name: "X-A", value: "1")])
        XCTAssertEqual(request.body, Data([1, 2]))
        XCTAssertEqual(request.committedOrigin, origin)
        for bad: Any in ["text", ["url": 3], ["url": "/a", "headers": [["a"]]], ["url": "/a", "method": 1], ["url": "/a", "timeoutMs": 0]] {
            XCTAssertThrowsError(try PanelBridge.request(from: bad, registration: registration, base: base), "\(bad)")
        }
    }
}

private extension Result {
    var failure: Failure? {
        if case let .failure(error) = self { return error }
        return nil
    }
}

/// What a test resolver was asked.
@MainActor
private final class AskedTargets {
    var targets: [FfiAgentLinkTarget] = []
}
