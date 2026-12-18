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
    private var host: PanelWebHost!

    override func setUp() async throws {
        recorder = PanelBridgeRecorder()
        plain = try await PanelTestServer(identity: nil) { path, _ in
            .init(body: "<!doctype html><title>plain \(path)</title>")
        }
        let plainPort = plain.port
        server = try await PanelTestServer(identity: "panel-test-leaf") { path, port in
            Self.route(path, port: port, plainPort: plainPort)
        }
        host = PanelWebHost(send: recorder.send)
    }

    override func tearDown() async throws {
        host?.teardown()
        recorder?.release()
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
            return .init(headers: ["content-type: application/octet-stream", "content-disposition: attachment; filename=x.bin"], body: "x")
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

    private func navigateMainFrame(to path: String) async throws {
        _ = try? await host.webView.evaluateJavaScript("location.href = \(String(reflecting: path)); 0")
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

    func testHTTPRedirectAndPopupLoadsAreRefused() async throws {
        // An HTTP registration is never loaded, even on loopback where Rust allows it.
        host.load(panel: panel(port: plain.port, scheme: "http"), profileId: 7)
        XCTAssertEqual(host.state, .failed(PanelWebHost.notHTTPSRouteText))
        XCTAssertEqual(host.refusals, [.notHTTPS])
        try await Task.sleep(for: .milliseconds(300))
        XCTAssertEqual(plain.hits("/"), 0)

        // A redirect from the registered route down to HTTP, or to another origin.
        for (path, refusal) in [("/redirect-http", PanelNavigationPolicy.Refusal.notHTTPS), ("/redirect-foreign", .foreignOrigin)] {
            let fresh = PanelWebHost(send: recorder.send)
            fresh.load(panel: panel(path), profileId: 7)
            try await waitUntil("\(path) to be refused") { fresh.refusals.contains(refusal) }
            try await waitUntil("\(path) to fail") { if case .failed = fresh.state { return true }; return false }
            XCTAssertNil(fresh.bridge.committedOrigin)
            // No document committed (`webView.url` may still name the cancelled provisional URL).
            XCTAssertNotEqual(fresh.state, .loaded)
            fresh.teardown()
        }
        XCTAssertEqual(server.hits("/app"), 0, "the foreign redirect target was fetched")
        XCTAssertEqual(plain.hits("/"), 0, "the HTTP redirect target was fetched")

        // From a loaded panel: downgrade, other schemes, popups and downloads all stay put.
        try await loadApp()
        let before = host.refusals.count
        for target in ["http://localhost:\(plain.port)/app", "data:text/html,<p>x", "conn://thread/a/b",
                       "https://127.0.0.1:\(server.port)/other"] {
            try await navigateMainFrame(to: target)
        }
        _ = try await evaluate("""
        const a = document.createElement('a'); a.href = '/other?popup'; a.target = '_blank';
        document.body.appendChild(a); a.click(); window.open('/other?open'); return 0;
        """)
        try await waitUntil("the navigations to be refused") { host.refusals.count >= before + 4 }
        try await Task.sleep(for: .milliseconds(300))
        XCTAssertEqual(Array(host.refusals[before..<(before + 4)]), [.notHTTPS, .notHTTPS, .notHTTPS, .foreignOrigin])
        XCTAssertEqual(host.webView.url?.absoluteString, panel().url)
        XCTAssertEqual(host.bridge.committedOrigin, origin, "a refused navigation leaves the document and its grant")
        XCTAssertEqual(host.state, .loaded)
        XCTAssertEqual(plain.hits("/"), 0)
        XCTAssertEqual(server.hits("/other"), 0, "a popup or foreign navigation was fetched")

        try await navigateMainFrame(to: "/download")
        try await waitUntil("the download to be refused") { host.refusals.contains(.download) }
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

    // MARK: conn-ffi wiring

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
