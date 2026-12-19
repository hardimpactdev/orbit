import SwiftUI
import WebKit

/// Where a panel's web view may go. The app's ATS allows arbitrary loads (`project.yml`), so this
/// policy is what keeps a panel on HTTPS: the main frame stays at the registered origin, every
/// frame uses HTTPS, and popups, downloads, other schemes and redirects anywhere else are refused.
struct PanelNavigationPolicy: Equatable {
    enum Refusal: Equatable {
        /// Any scheme but `https`, including `http` (a downgrade), `data:`, `blob:`, `about:`,
        /// `javascript:`, `file:` and custom schemes.
        case notHTTPS
        /// A top-level navigation or redirect to another origin.
        case foreignOrigin
        /// `window.open`, `target=_blank` or any other new window.
        case popup
        /// A response the web view cannot show inline.
        case download
    }

    /// The registered origin (`https://host[:port]`).
    let origin: String

    /// `nil` when `route` has no HTTPS origin: such a panel is never loaded.
    init?(route: String) {
        guard let origin = PanelOrigin.of(URL(string: route.trimmingCharacters(in: .whitespaces))) else { return nil }
        self.origin = origin
    }

    /// The refusal for a navigation to `url` in the main frame or a subframe, or `nil` to allow it.
    func refusal(for url: URL?, isMainFrame: Bool, opensWindow: Bool) -> Refusal? {
        if opensWindow { return .popup }
        guard let url, url.scheme?.lowercased() == "https", let origin = PanelOrigin.of(url) else { return .notHTTPS }
        if isMainFrame && origin != self.origin { return .foreignOrigin }
        return nil
    }

    /// The refusal for a response, or `nil` to show it: its URL passes the navigation rules, and
    /// it is shown inline. A type the web view cannot show, or `Content-Disposition: attachment`,
    /// would be a download.
    func responseRefusal(for url: URL?, isMainFrame: Bool, canShowMIMEType: Bool, contentDisposition: String?) -> Refusal? {
        if let refusal = refusal(for: url, isMainFrame: isMainFrame, opensWindow: false) { return refusal }
        let disposition = (contentDisposition ?? "").trimmingCharacters(in: .whitespaces).lowercased()
        if !canShowMIMEType || disposition == "attachment" || disposition.hasPrefix("attachment;") { return .download }
        return nil
    }
}

enum PanelLoadState: Equatable {
    case loading
    case loaded
    case failed(String)
}

/// Owns one panel's `WKWebView` and its bridge. A nonpersistent data store per host, no injected
/// scripts, default WebKit certificate evaluation against the system trust store (where the Fleet
/// Root CA is installed and fully trusted), and no credentials for any other challenge.
@MainActor
final class PanelWebHost: NSObject, WKNavigationDelegate, WKUIDelegate {
    let webView: WKWebView
    let bridge: PanelBridge
    private(set) var panel: FfiOrbitPanel?
    private(set) var profileId: Int64?
    private(set) var policy: PanelNavigationPolicy?
    private(set) var state: PanelLoadState = .loading { didSet { if state != oldValue { onState?(state) } } }
    /// Navigations this host refused, newest last (for tests and diagnostics).
    private(set) var refusals: [PanelNavigationPolicy.Refusal] = []
    var onState: ((PanelLoadState) -> Void)?
    private var committed = false

    init(send: @escaping PanelBridgeSend, authorizeHostAction: PanelHostActionAuthorize? = nil) {
        bridge = PanelBridge(send: send, authorizeHostAction: authorizeHostAction)
        let configuration = WKWebViewConfiguration()
        configuration.websiteDataStore = .nonPersistent()
        configuration.preferences.javaScriptCanOpenWindowsAutomatically = false
        configuration.defaultWebpagePreferences.preferredContentMode = .mobile
        configuration.userContentController.addScriptMessageHandler(bridge, contentWorld: .page, name: PanelBridge.handlerName)
        webView = WKWebView(frame: .zero, configuration: configuration)
        super.init()
        bridge.webView = webView
        webView.navigationDelegate = self
        webView.uiDelegate = self
        webView.allowsLinkPreview = false
    }

    /// Shows `panel` of `profileId`. The same registration keeps its page; a changed one (another
    /// route, profile or row) revokes the bridge and loads afresh.
    func load(panel: FfiOrbitPanel, profileId: Int64) {
        guard panel != self.panel || profileId != self.profileId else { return }
        self.panel = panel
        self.profileId = profileId
        committed = false
        bridge.attach(panel: panel, profileId: profileId)
        guard let policy = PanelNavigationPolicy(route: panel.url), let url = URL(string: panel.url) else {
            self.policy = nil
            webView.stopLoading()
            refusals.append(.notHTTPS)
            state = .failed(Self.notHTTPSRouteText)
            return
        }
        self.policy = policy
        state = .loading
        webView.load(URLRequest(url: url))
    }

    /// Reloads the registered route.
    func reload() {
        guard let panel, let profileId else { return }
        self.panel = nil
        load(panel: panel, profileId: profileId)
    }

    /// The registration changed or the profile was unbound: no document keeps the bridge.
    func revokeBridge() {
        bridge.revoke()
    }

    /// Dismissal or teardown: revoke the bridge, drop the handler and stop the page.
    func teardown() {
        bridge.detach()
        bridge.onRegistrationInvalid = nil
        bridge.onPullRequestCode = nil
        bridge.onTaskAgent = nil
        webView.configuration.userContentController.removeScriptMessageHandler(forName: PanelBridge.handlerName, contentWorld: .page)
        webView.stopLoading()
        webView.navigationDelegate = nil
        webView.uiDelegate = nil
        onState = nil
        panel = nil
        profileId = nil
        policy = nil
    }

    private func refuse(_ refusal: PanelNavigationPolicy.Refusal, mainFrame: Bool) {
        refusals.append(refusal)
        // A refused first load leaves nothing on screen; a refused link keeps the current page.
        guard mainFrame, !committed else { return }
        state = .failed(Self.text(for: refusal))
    }

    static let notHTTPSRouteText = "This panel’s address is not HTTPS, so Conn does not open it."
    static let untrustedText = "This panel’s certificate is not trusted. Install and fully trust the Fleet Root CA."

    static func text(for refusal:PanelNavigationPolicy.Refusal) -> String {
        switch refusal {
        case .notHTTPS: "Conn opens panels only over HTTPS."
        case .foreignOrigin: "The panel tried to leave its registered address."
        case .popup: "Panels cannot open new windows."
        case .download: "Panels cannot download files."
        }
    }

    // MARK: WKNavigationDelegate

    func webView(_ webView: WKWebView, decidePolicyFor action: WKNavigationAction,
                 decisionHandler: @escaping @MainActor @Sendable (WKNavigationActionPolicy) -> Void) {
        guard let policy else { decisionHandler(.cancel); return }
        let isMainFrame = action.targetFrame?.isMainFrame ?? true
        if let refusal = policy.refusal(for: action.request.url, isMainFrame: isMainFrame, opensWindow: action.targetFrame == nil) {
            refuse(refusal, mainFrame: isMainFrame)
            decisionHandler(.cancel)
            return
        }
        // A new top-level document is on its way: the current one loses the bridge now, so a
        // message it sends during the navigation is refused and its pending replies are dropped.
        // A fragment change stays in the same document and keeps it.
        if isMainFrame, !Self.isSameDocument(action.request.url, webView.url) || action.navigationType == .reload {
            bridge.revoke()
        }
        decisionHandler(.allow)
    }

    func webView(_ webView: WKWebView, decidePolicyFor response: WKNavigationResponse) async -> WKNavigationResponsePolicy {
        guard let policy else { return .cancel }
        let refusal = policy.responseRefusal(
            for: response.response.url, isMainFrame: response.isForMainFrame,
            canShowMIMEType: response.canShowMIMEType,
            contentDisposition: (response.response as? HTTPURLResponse)?.value(forHTTPHeaderField: "Content-Disposition")
        )
        guard let refusal else { return .allow }
        refuse(refusal, mainFrame: response.isForMainFrame)
        return .cancel
    }

    func webView(_ webView: WKWebView, didReceiveServerRedirectForProvisionalNavigation navigation: WKNavigation!) {
        // WebKit asks `decidePolicyFor` for the redirected request too; this is the backstop.
        guard let policy, let refusal = policy.refusal(for: webView.url, isMainFrame: true, opensWindow: false) else { return }
        bridge.revoke()
        refuse(refusal, mainFrame: true)
        webView.stopLoading()
    }

    func webView(_ webView: WKWebView, didCommit navigation: WKNavigation!) {
        guard let policy, policy.refusal(for: webView.url, isMainFrame: true, opensWindow: false) == nil else {
            bridge.revoke()
            webView.stopLoading()
            return
        }
        committed = true
        bridge.documentCommitted(url: webView.url)
    }

    func webView(_ webView: WKWebView, didFinish navigation: WKNavigation!) {
        if committed { state = .loaded }
    }

    func webView(_ webView: WKWebView, didFailProvisionalNavigation navigation: WKNavigation!, withError error: Error) {
        fail(error)
    }

    func webView(_ webView: WKWebView, didFail navigation: WKNavigation!, withError error: Error) {
        fail(error)
    }

    func webViewWebContentProcessDidTerminate(_ webView: WKWebView) {
        bridge.revoke()
        committed = false
        state = .failed("The panel stopped. Reload it to try again.")
    }

    private func fail(_ error: Error) {
        let error = error as NSError
        // A navigation this policy cancelled already says why.
        if error.domain == WKError.errorDomain && error.code == 102 { return }
        if error.domain == NSURLErrorDomain && error.code == NSURLErrorCancelled { return }
        guard !committed || webView.url == nil else { return }
        bridge.revoke()
        let untrusted = [
            NSURLErrorServerCertificateUntrusted, NSURLErrorServerCertificateHasUnknownRoot,
            NSURLErrorServerCertificateHasBadDate, NSURLErrorServerCertificateNotYetValid,
            NSURLErrorSecureConnectionFailed, NSURLErrorClientCertificateRejected,
        ]
        if error.domain == NSURLErrorDomain && untrusted.contains(error.code) {
            state = .failed(Self.untrustedText)
        } else {
            state = .failed("The panel could not be reached over WireGuard.")
        }
    }

    /// Server trust gets WebKit's default evaluation against the system trust store. Nothing is
    /// ever accepted here, and no credential is offered for any other challenge.
    func webView(_ webView: WKWebView, respondTo challenge: URLAuthenticationChallenge) async -> (URLSession.AuthChallengeDisposition, URLCredential?) {
        if challenge.protectionSpace.authenticationMethod == NSURLAuthenticationMethodServerTrust {
            return (.performDefaultHandling, nil)
        }
        return (.cancelAuthenticationChallenge, nil)
    }

    func webView(_ webView: WKWebView, authenticationChallenge challenge: URLAuthenticationChallenge,
                 shouldAllowDeprecatedTLS decisionHandler: @escaping @MainActor @Sendable (Bool) -> Void) {
        decisionHandler(false)
    }

    // MARK: WKUIDelegate

    func webView(_ webView: WKWebView, createWebViewWith configuration: WKWebViewConfiguration,
                 for action: WKNavigationAction, windowFeatures: WKWindowFeatures) -> WKWebView? {
        refuse(.popup, mainFrame: false)
        return nil
    }

    static func isSameDocument(_ next: URL?, _ current: URL?) -> Bool {
        guard let next, let current, next.fragment != nil else { return false }
        func strip(_ url: URL) -> String? {
            var parts = URLComponents(url: url, resolvingAgainstBaseURL: false)
            parts?.fragment = nil
            return parts?.string
        }
        return strip(next) == strip(current)
    }
}

/// SwiftUI host for one registered panel, modelled on `SandboxedPage` but loading the panel's own
/// HTTPS route as the top-level document.
struct PanelWebView: UIViewRepresentable {
    let panel: FfiOrbitPanel
    let profileId: Int64
    let send: PanelBridgeSend
    var reloadToken = 0
    var onState: (PanelLoadState) -> Void = { _ in }
    var onRegistrationInvalid: () -> Void = {}
    /// The panel asked to show a pull request's code natively. The web view stays alive beneath
    /// the native code, so Back returns to the same document at the same position.
    var onPullRequestCode: (@MainActor (PullRequestCodeHandoff) -> Void)?
    /// Rust authorizes each host action the page sends; `nil` refuses them all.
    var authorizeHostAction: PanelHostActionAuthorize?
    /// The panel asked to open a task agent's native thread and Rust authorized it. As for code,
    /// the web view stays alive beneath the thread, so Back returns to the same document.
    var onTaskAgent: (@MainActor (TaskAgentHandoff) -> Void)?

    final class Coordinator {
        let host: PanelWebHost
        var reloadToken = 0
        @MainActor init(send: @escaping PanelBridgeSend, authorizeHostAction: PanelHostActionAuthorize?) {
            host = PanelWebHost(send: send, authorizeHostAction: authorizeHostAction)
        }
    }

    func makeCoordinator() -> Coordinator { Coordinator(send: send, authorizeHostAction: authorizeHostAction) }

    func makeUIView(context: Context) -> WKWebView {
        let host = context.coordinator.host
        host.webView.isOpaque = false
        host.webView.scrollView.backgroundColor = .clear
        host.webView.accessibilityIdentifier = "panel.webView"
        return host.webView
    }

    func updateUIView(_ view: WKWebView, context: Context) {
        let host = context.coordinator.host
        host.onState = onState
        host.bridge.onRegistrationInvalid = onRegistrationInvalid
        host.bridge.onPullRequestCode = onPullRequestCode
        host.bridge.onTaskAgent = onTaskAgent
        host.webView.accessibilityLabel = panel.name
        host.load(panel: panel, profileId: profileId)
        if context.coordinator.reloadToken != reloadToken {
            context.coordinator.reloadToken = reloadToken
            host.reload()
        }
    }

    static func dismantleUIView(_ view: WKWebView, coordinator: Coordinator) {
        coordinator.host.teardown()
    }
}
