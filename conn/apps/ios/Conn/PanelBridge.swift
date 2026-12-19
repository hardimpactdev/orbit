import Foundation
import WebKit

/// Sends one bridge request through `conn-ffi` (`OrbitCore.panelBridgeSend`). Rust binds it to the
/// registration, the bound profile, the selected route and the committed origin again on every
/// call, under the shared `2P-2` guard, and returns only the status, allowlisted headers and body.
typealias PanelBridgeSend = @Sendable (FfiPanelBridgeRequest) async throws -> FfiPanelBridgeResponse

/// Origins as `conn-orbit`'s `panel_url_origin` writes them: `https://host[:port]`, lower-case,
/// the default port left out. Only HTTPS has an origin here; anything else is `nil`.
enum PanelOrigin {
    static func of(_ url: URL?) -> String? {
        guard let url, url.scheme?.lowercased() == "https", url.user == nil, url.password == nil,
              let host = url.host(percentEncoded: false), !host.isEmpty else { return nil }
        return make(host: host, port: url.port ?? 0)
    }

    @MainActor
    static func of(_ origin: WKSecurityOrigin) -> String? {
        guard origin.protocol.lowercased() == "https", !origin.host.isEmpty else { return nil }
        return make(host: origin.host, port: origin.port)
    }

    private static func make(host: String, port: Int) -> String {
        let host = host.lowercased()
        let bracketed = host.contains(":") && !host.hasPrefix("[") ? "[\(host)]" : host
        return "https://" + bracketed + (port == 0 || port == 443 ? "" : ":\(port)")
    }
}

/// Whether a committed document URL is the route a registration selects: the same origin, path
/// (an empty path is `/`) and query. The fragment is the page's own.
enum PanelRoute {
    static func matches(_ committed: URL?, route: String) -> Bool {
        guard let committed, let selected = URL(string: route.trimmingCharacters(in: .whitespaces)),
              let origin = PanelOrigin.of(selected), PanelOrigin.of(committed) == origin else { return false }
        func path(_ url: URL) -> String { let p = url.path(percentEncoded: true); return p.isEmpty ? "/" : p }
        return path(committed) == path(selected) && committed.query(percentEncoded: true) == selected.query(percentEncoded: true)
    }
}

/// The iPhone's panel bridge: `window.webkit.messageHandlers.connPanel.postMessage(request)` from a
/// registered panel's top-level document.
///
/// Every message is checked here before Rust sees it: it must come from the attached web view's
/// main frame, WebKit's security origin for that frame must be the registration's origin, and the
/// document committed in the main frame must be at the registration's route and still current
/// (its grant generation unchanged). Navigation, a registration or profile change, dismissal and
/// teardown revoke the grant; a reply that arrives after a revocation is dropped and the page gets
/// only an error. Nothing is injected into the page: no script, global, cookie, URL parameter or
/// token. The page sees the handler name and the answers to its own requests.
@MainActor
final class PanelBridge: NSObject, WKScriptMessageHandlerWithReply {
    static let handlerName = "connPanel"
    /// Requests one document may have in flight.
    static let maxPending = 8

    /// The registration a page may be granted: its panel row, the profile the row came from and
    /// the registered origin.
    struct Registration: Equatable {
        let panel: FfiOrbitPanel
        let profileId: Int64
        let origin: String
    }

    /// Why a message got no answer. Messages are written here; nothing from Rust's transport.
    enum Refusal: Error, Equatable {
        case notAttached, subframe, foreignOrigin, notCommitted, busy, malformed(String), revoked, unsupported

        var message: String {
            switch self {
            case .notAttached: "This page is not a Conn panel."
            case .subframe: "Only the panel's top-level document may use the Conn bridge."
            case .foreignOrigin: "This page is not at its panel's registered origin."
            case .notCommitted: "The Conn bridge is not granted to this document; reload the panel."
            case .busy: "Too many Conn bridge requests are in flight."
            case let .malformed(detail): "Invalid Conn bridge request: \(detail)."
            case .revoked: "The Conn bridge was revoked for this document."
            case .unsupported: "This Conn panel cannot open native code."
            }
        }
    }

    private let send: PanelBridgeSend
    private(set) var registration: Registration?
    /// The registration's origin once a main-frame document committed at its route; `nil` while
    /// no document holds the grant.
    private(set) var committedOrigin: String?
    /// Bumped by every revocation. A request remembers the generation it started under.
    private(set) var generation: UInt64 = 0
    /// Replies dropped because their grant was revoked while they ran (for tests and logs).
    private(set) var droppedReplies = 0
    private var pending = 0
    weak var webView: WKWebView?
    /// Rust said the registration or the bound profile changed: read the panels again.
    var onRegistrationInvalid: (() -> Void)?
    /// The granted document asked to show a pull request's code natively (`openPullRequestCode`).
    /// Called only while that document holds the grant; `nil` refuses every handoff.
    var onPullRequestCode: (@MainActor (PullRequestCodeHandoff) -> Void)?

    init(send: @escaping PanelBridgeSend) {
        self.send = send
    }

    /// Arms the bridge for `panel` of `profileId`. No document holds the grant until one commits
    /// at the panel's route. A panel without an HTTPS origin is never armed.
    func attach(panel: FfiOrbitPanel, profileId: Int64) {
        revoke()
        registration = PanelOrigin.of(URL(string: panel.url)).map {
            Registration(panel: panel, profileId: profileId, origin: $0)
        }
    }

    /// Takes the grant from the current document. In-flight replies are dropped.
    func revoke() {
        generation &+= 1
        committedOrigin = nil
    }

    /// Revokes and forgets the registration (dismissal, unbinding, teardown).
    func detach() {
        revoke()
        registration = nil
    }

    /// A main-frame document committed at `url`: it holds the grant only at the registration's
    /// route and origin.
    func documentCommitted(url: URL?) {
        revoke()
        guard let registration, PanelRoute.matches(url, route: registration.panel.url),
              PanelOrigin.of(url) == registration.origin else { return }
        committedOrigin = registration.origin
    }

    /// The checks every message passes before anything is sent, in order.
    func authorize(isMainFrame: Bool, securityOrigin: String?, documentURL: URL?) -> Result<Registration, Refusal> {
        guard let registration else { return .failure(.notAttached) }
        guard isMainFrame else { return .failure(.subframe) }
        guard securityOrigin == registration.origin else { return .failure(.foreignOrigin) }
        guard let committedOrigin, committedOrigin == registration.origin,
              PanelOrigin.of(documentURL) == committedOrigin else { return .failure(.notCommitted) }
        return .success(registration)
    }

    func userContentController(_ controller: WKUserContentController, didReceive message: WKScriptMessage,
                               replyHandler: @escaping @MainActor @Sendable (Any?, String?) -> Void) {
        guard message.name == Self.handlerName, let view = message.webView, view === webView else {
            replyHandler(nil, Refusal.notAttached.message)
            return
        }
        let verdict = authorize(
            isMainFrame: message.frameInfo.isMainFrame,
            securityOrigin: PanelOrigin.of(message.frameInfo.securityOrigin),
            documentURL: view.url
        )
        let registration: Registration
        switch verdict {
        case let .failure(refusal): replyHandler(nil, refusal.message); return
        case let .success(granted): registration = granted
        }
        if PullRequestCodeHandoff.isHandoff(message.body) {
            switch handoff(message.body, registration: registration) {
            case let .success(reply): replyHandler(reply, nil)
            case let .failure(refusal): replyHandler(nil, refusal.message)
            }
            return
        }
        guard pending < Self.maxPending else { replyHandler(nil, Refusal.busy.message); return }
        let request: FfiPanelBridgeRequest
        do {
            request = try Self.request(from: message.body, registration: registration, base: view.url)
        } catch let refusal as Refusal {
            replyHandler(nil, refusal.message)
            return
        } catch {
            replyHandler(nil, Refusal.malformed("unreadable").message)
            return
        }

        let started = generation
        pending += 1
        let send = self.send
        Task { @MainActor [weak self] in
            let result: Result<FfiPanelBridgeResponse, Error>
            do { result = .success(try await send(request)) } catch { result = .failure(error) }
            guard let self else { replyHandler(nil, Refusal.revoked.message); return }
            self.pending -= 1
            // The grant this request ran under is gone: the answer never reaches any document.
            guard started == self.generation, self.registration == registration else {
                self.droppedReplies += 1
                replyHandler(nil, Refusal.revoked.message)
                return
            }
            switch result {
            case let .success(response):
                replyHandler(Self.reply(response), nil)
            case let .failure(error):
                if let error = error as? FfiPanelBridgeError {
                    switch error {
                    case .ProfileChanged, .NotRegistered:
                        self.revoke()
                        self.onRegistrationInvalid?()
                    default: break
                    }
                    replyHandler(nil, Self.message(for: error))
                } else {
                    replyHandler(nil, "The Conn bridge request failed.")
                }
            }
        }
    }

    /// A native pull request code handoff from a document `authorize` granted. It is typed and
    /// checked here (`PullRequestCodeHandoff.parse`), runs under the same registration and grant
    /// generation, and goes nowhere near Rust's fetch relay. The page learns only that Conn opened
    /// the code: no workspace, session, account or credential is in the reply.
    func handoff(_ body: Any, registration: Registration) -> Result<[String: Any], Refusal> {
        guard let onPullRequestCode else { return .failure(.unsupported) }
        let started = generation
        let handoff: PullRequestCodeHandoff
        do {
            handoff = try PullRequestCodeHandoff.parse(body)
        } catch let invalid as PullRequestCodeHandoff.Invalid {
            return .failure(.malformed(invalid.detail))
        } catch {
            return .failure(.malformed("unreadable"))
        }
        guard started == generation, committedOrigin == registration.origin, self.registration == registration else {
            return .failure(.revoked)
        }
        onPullRequestCode(handoff)
        return .success(["opened": true])
    }

    /// The page's text for a Rust refusal, as `conn-ffi` words it.
    static func message(for error: FfiPanelBridgeError) -> String {
        switch error {
        case let .InvalidRequest(message): "Invalid Conn bridge request: \(message)."
        case .NotRegistered: "This panel is not registered for this profile."
        case .ProfileChanged: "The bound profile changed; reload the panels."
        case let .BindingRefused(message), let .HubAliasRefused(message): message
        case let .HubCredentialRefused(operation): "Conn does not relay the Orbit Hub endpoint \(operation) to a panel."
        case .Timeout: "The request timed out."
        case .Unreachable: "The server could not be reached."
        case .Unavailable: "Orbit is unavailable; try again."
        case .Closed: "Connection closed."
        }
    }

    // MARK: Wire format

    /// `{method, url, headers?, body?, bodyBase64?, timeoutMs?}`. `url` may be relative to the
    /// page; `headers` is an object or a list of `[name, value]` pairs.
    static func request(from body: Any, registration: Registration, base: URL?) throws -> FfiPanelBridgeRequest {
        guard let object = body as? [String: Any] else { throw Refusal.malformed("send an object") }
        guard let method = object["method"] as? String ?? (object["method"] == nil ? "GET" : nil) else {
            throw Refusal.malformed("method must be a string")
        }
        guard let rawURL = object["url"] as? String,
              let url = URL(string: rawURL, relativeTo: base)?.absoluteURL else {
            throw Refusal.malformed("url must be a URL")
        }
        var headers: [FfiPanelBridgeHeader] = []
        switch object["headers"] {
        case nil, is NSNull: break
        case let map as [String: Any]:
            for (name, value) in map.sorted(by: { $0.key < $1.key }) {
                guard let value = value as? String else { throw Refusal.malformed("header values must be strings") }
                headers.append(FfiPanelBridgeHeader(name: name, value: value))
            }
        case let pairs as [Any]:
            for pair in pairs {
                guard let pair = pair as? [Any], pair.count == 2, let name = pair[0] as? String,
                      let value = pair[1] as? String else { throw Refusal.malformed("headers must be [name, value] pairs") }
                headers.append(FfiPanelBridgeHeader(name: name, value: value))
            }
        default: throw Refusal.malformed("headers must be an object or a list")
        }
        var data: Data?
        if let text = object["body"] as? String {
            data = Data(text.utf8)
        } else if let encoded = object["bodyBase64"] as? String {
            guard let decoded = Data(base64Encoded: encoded) else { throw Refusal.malformed("bodyBase64 is not base64") }
            data = decoded
        }
        var timeout: UInt64?
        if let number = object["timeoutMs"] as? NSNumber {
            guard number.doubleValue >= 1, number.doubleValue <= Double(UInt64.max) else {
                throw Refusal.malformed("timeoutMs must be positive")
            }
            timeout = number.uint64Value
        }
        return FfiPanelBridgeRequest(
            registrationId: registration.panel.id,
            profileId: registration.profileId,
            route: registration.panel.url,
            committedOrigin: registration.origin,
            method: method,
            url: url.absoluteString,
            headers: headers,
            body: data,
            timeoutMs: timeout
        )
    }

    /// Headers a page never gets, even if Rust's allowlist ever let one through.
    private static let withheldHeaders: Set<String> = [
        "authorization", "cookie", "proxy-authenticate", "proxy-authorization", "set-cookie",
        "set-cookie2", "www-authenticate",
    ]

    /// `{status, statusText, headers, bodyBase64, text?, truncated}`; `text` when the body is UTF-8.
    static func reply(_ response: FfiPanelBridgeResponse) -> [String: Any] {
        var headers: [String: String] = [:]
        for header in response.headers where !withheldHeaders.contains(header.name.lowercased()) {
            headers[header.name.lowercased()] = header.value
        }
        var reply: [String: Any] = [
            "status": Int(response.status),
            "statusText": response.statusText,
            "headers": headers,
            "bodyBase64": response.body.base64EncodedString(),
            "truncated": response.truncated,
        ]
        if let text = String(data: response.body, encoding: .utf8) { reply["text"] = text }
        return reply
    }
}
