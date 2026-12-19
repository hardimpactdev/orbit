import Foundation
import Network
import Security
import XCTest
@testable import Conn

/// A loopback HTTP/1.1 server for panel tests: TLS with a fixture identity
/// (`Fixtures/panel-test-leaf.p12`, signed by the test Fleet Root CA the scheme pre-action
/// installs, or the never-installed untrusted chain), or plain HTTP to prove a downgrade is never
/// fetched. Each connection answers one request and closes.
final class PanelTestServer: @unchecked Sendable {
    struct Response {
        var status = "200 OK"
        var headers: [String] = ["content-type: text/html; charset=utf-8"]
        var body = ""
    }

    let port: UInt16
    private let listener: NWListener
    private let queue = DispatchQueue(label: "conn.panel-test-server")
    private let lock = NSLock()
    private var heads: [String] = []
    private let routes: @Sendable (String, UInt16) -> Response

    /// `identity` names a `.p12` fixture; `nil` serves plain HTTP.
    init(identity: String?, routes: @escaping @Sendable (_ path: String, _ port: UInt16) -> Response) async throws {
        let parameters: NWParameters
        if let identity {
            let tls = NWProtocolTLS.Options()
            guard let secIdentity = sec_identity_create(try Self.loadIdentity(identity)) else {
                throw NSError(domain: "PanelTestServer", code: 2, userInfo: [NSLocalizedDescriptionKey: "sec_identity_create failed"])
            }
            sec_protocol_options_set_local_identity(tls.securityProtocolOptions, secIdentity)
            sec_protocol_options_set_min_tls_protocol_version(tls.securityProtocolOptions, .TLSv12)
            parameters = NWParameters(tls: tls, tcp: NWProtocolTCP.Options())
        } else {
            parameters = NWParameters(tls: nil, tcp: NWProtocolTCP.Options())
        }
        parameters.requiredInterfaceType = .loopback
        parameters.allowLocalEndpointReuse = true
        listener = try NWListener(using: parameters, on: .any)
        self.routes = routes
        let queue = self.queue
        let listener = self.listener
        port = try await withCheckedThrowingContinuation { (continuation: CheckedContinuation<UInt16, Error>) in
            let once = Once()
            listener.stateUpdateHandler = { state in
                switch state {
                case .ready: once.run { continuation.resume(returning: listener.port?.rawValue ?? 0) }
                case let .failed(error): once.run { continuation.resume(throwing: error) }
                default: break
                }
            }
            listener.newConnectionHandler = { _ in }
            listener.start(queue: queue)
        }
        listener.newConnectionHandler = { [weak self] connection in self?.serve(connection) }
    }

    deinit { listener.cancel() }

    func stop() { listener.cancel() }

    /// Request heads received so far, lower-cased (request line and headers).
    var receivedHeads: [String] { lock.withLock { heads } }

    /// Requests whose path starts with `prefix`.
    func hits(_ prefix: String) -> Int {
        receivedHeads.filter { $0.split(separator: " ").dropFirst().first?.hasPrefix(prefix) ?? false }.count
    }

    private func serve(_ connection: NWConnection) {
        connection.start(queue: queue)
        receive(connection, buffer: Data())
    }

    private func receive(_ connection: NWConnection, buffer: Data) {
        connection.receive(minimumIncompleteLength: 1, maximumLength: 64 * 1024) { [weak self] data, _, complete, error in
            guard let self else { connection.cancel(); return }
            var buffer = buffer
            if let data { buffer.append(data) }
            guard let end = buffer.range(of: Data("\r\n\r\n".utf8)) else {
                if complete || error != nil { connection.cancel() } else { self.receive(connection, buffer: buffer) }
                return
            }
            let head = String(decoding: buffer[..<end.lowerBound], as: UTF8.self)
            self.lock.withLock { self.heads.append(head.lowercased()) }
            let path = head.split(separator: "\r\n").first?.split(separator: " ").dropFirst().first.map(String.init) ?? "/"
            let response = self.routes(path, self.port)
            var text = "HTTP/1.1 \(response.status)\r\n"
            for header in response.headers { text += header + "\r\n" }
            let body = Data(response.body.utf8)
            text += "content-length: \(body.count)\r\nconnection: close\r\ncache-control: no-store\r\n\r\n"
            // A final message closes the write side cleanly (TLS close_notify, then FIN), so WebKit
            // always sees the end of the body; cancelling right after an incomplete send could
            // drop it and leave a sniffing load waiting forever.
            connection.send(content: Data(text.utf8) + body, contentContext: .finalMessage, isComplete: true,
                            completion: .contentProcessed { _ in
                                self.queue.asyncAfter(deadline: .now() + 1) { connection.cancel() }
                            })
        }
    }

    static func loadIdentity(_ name: String) throws -> SecIdentity {
        guard let url = Bundle(for: PanelTestServer.self).url(forResource: name, withExtension: "p12") else {
            throw NSError(domain: "PanelTestServer", code: 1, userInfo: [NSLocalizedDescriptionKey: "missing fixture \(name).p12"])
        }
        let data = try Data(contentsOf: url)
        var items: CFArray?
        let status = SecPKCS12Import(data as CFData, [kSecImportExportPassphrase as String: "conn-panel-test"] as CFDictionary, &items)
        guard status == errSecSuccess, let first = (items as? [[String: Any]])?.first,
              let identity = first[kSecImportItemIdentity as String] else {
            throw NSError(domain: "PanelTestServer", code: Int(status), userInfo: [NSLocalizedDescriptionKey: "could not import \(name).p12 (\(status))"])
        }
        return identity as! SecIdentity // swiftlint:disable:this force_cast
    }
}

/// Runs a closure once across threads.
private final class Once: @unchecked Sendable {
    private let lock = NSLock()
    private var done = false
    func run(_ body: () -> Void) {
        let first = lock.withLock { () -> Bool in defer { done = true }; return !done }
        if first { body() }
    }
}

/// A stand-in for `OrbitCore.panelBridgeSend`: records requests and answers with `response`,
/// optionally holding each answer until `release()`.
final class PanelBridgeRecorder: @unchecked Sendable {
    private let lock = NSLock()
    private var recorded: [FfiPanelBridgeRequest] = []
    private var waiting: [CheckedContinuation<Void, Never>] = []
    private var holding = false
    private var answer = FfiPanelBridgeResponse(
        status: 200, statusText: "OK",
        headers: [FfiPanelBridgeHeader(name: "content-type", value: "application/json")],
        body: Data(#"{"ok":true}"#.utf8), truncated: false
    )

    var requests: [FfiPanelBridgeRequest] { lock.withLock { recorded } }

    func hold(_ on: Bool) { lock.withLock { holding = on } }

    func respond(with response: FfiPanelBridgeResponse) { lock.withLock { answer = response } }

    func release() {
        let continuations = lock.withLock { () -> [CheckedContinuation<Void, Never>] in defer { waiting = [] }; return waiting }
        continuations.forEach { $0.resume() }
    }

    var send: PanelBridgeSend {
        { [self] request in
            let held = record(request)
            if held { await withCheckedContinuation { park($0) } }
            return lock.withLock { answer }
        }
    }

    private func record(_ request: FfiPanelBridgeRequest) -> Bool {
        lock.withLock { recorded.append(request); return holding }
    }

    private func park(_ continuation: CheckedContinuation<Void, Never>) {
        lock.withLock { waiting.append(continuation) }
    }
}

/// Polls `condition` on the main actor until it holds or `timeout` passes.
@MainActor
func waitUntil(_ what: String, timeout: TimeInterval = 15, _ condition: () -> Bool) async throws {
    let deadline = Date().addingTimeInterval(timeout)
    while !condition() {
        guard Date() < deadline else {
            XCTFail("Timed out waiting for \(what)")
            throw CancellationError()
        }
        try await Task.sleep(for: .milliseconds(20))
    }
}

/// Stands in for Rust's host action authorization (`OrbitCore.panelBridgeAuthorizeHostAction`):
/// records every action, can hold them until `release()`, and can refuse with `fail(with:)`.
final class PanelHostActionRecorder: @unchecked Sendable {
    private let lock = NSLock()
    private var recorded: [FfiPanelHostActionRequest] = []
    private var waiting: [CheckedContinuation<Void, Never>] = []
    private var holding = false
    private var refusal: FfiPanelBridgeError?

    var requests: [FfiPanelHostActionRequest] { lock.withLock { recorded } }

    func hold(_ on: Bool) { lock.withLock { holding = on } }

    func fail(with error: FfiPanelBridgeError?) { lock.withLock { refusal = error } }

    func release() {
        let continuations = lock.withLock { () -> [CheckedContinuation<Void, Never>] in defer { waiting = [] }; return waiting }
        continuations.forEach { $0.resume() }
    }

    var authorize: PanelHostActionAuthorize {
        { [self] request in
            let held = record(request)
            if held { await withCheckedContinuation { park($0) } }
            if let error = lock.withLock({ refusal }) { throw error }
        }
    }

    private func record(_ request: FfiPanelHostActionRequest) -> Bool {
        lock.withLock { recorded.append(request); return holding }
    }

    private func park(_ continuation: CheckedContinuation<Void, Never>) {
        lock.withLock { waiting.append(continuation) }
    }
}
