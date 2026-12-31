import Darwin
import Foundation
@testable import OrbitCore
import Synchronization
import Testing

@Test func socketSelectionUsesExactlyOnePath() {
    let override = ProcessInfo.processInfo.environment["ORBIT_IPC_SOCKET"]
    let expected = override.flatMap { $0.isEmpty ? nil : $0 } ?? "/var/run/orbit-agent.sock"
    #expect(AgentClient().socketPaths == [expected])
    #expect(AgentClient(socketPath: "/custom/ipc").socketPaths == ["/custom/ipc"])
}

@Test func productionRequiresRootAndOverridesAlsoAcceptTheCurrentAccount() {
    let production = "/var/run/orbit-agent.sock"
    let development = "/custom/ipc"
    #expect(AgentClient.trustsPeer(uid: 0, at: production, currentUID: 501))
    #expect(!AgentClient.trustsPeer(uid: 501, at: production, currentUID: 501))
    #expect(AgentClient.trustsPeer(uid: 0, at: development, currentUID: 501))
    #expect(AgentClient.trustsPeer(uid: 501, at: development, currentUID: 501))
    #expect(!AgentClient.trustsPeer(uid: 502, at: development, currentUID: 501))
}

/// Runs blocking `work` on its own thread. Swift has only about one concurrency thread per core, so a few tests that wait
/// on a socket there stop every other test, and the peer they wait for.
private func blocking<Value: Sendable>(_ work: @escaping @Sendable () throws -> Value) async throws -> Value {
    try await withCheckedThrowingContinuation { continuation in
        Thread.detachNewThread {
            continuation.resume(with: Result { try work() })
        }
    }
}

/// A failed step of `serveOne`. That runs outside the test's task, where `#require` can't name the test it fails, so it
/// throws this for the test to report.
private struct SocketServeError: Error, CustomStringConvertible {
    let description: String

    init(_ step: String, reason: String) {
        description = "\(step): \(reason)"
    }

    init(_ step: String, errno code: Int32) {
        self.init(step, reason: "\(String(cString: strerror(code))) (errno \(code))")
    }
}

/// Runs `call` against a development socket that answers its one request with `answer`, and returns that request and what
/// `call` returned. `call` must wrap a synchronous client method in `blocking`.
private func exchange<Value: Sendable>(
    answer: String, call: @escaping @Sendable (AgentClient) async throws -> Value
) async throws -> (request: [String: Any], value: Value) {
    // Keep the address inside Darwin's sockaddr_un limit, even with a long TMPDIR.
    let directory = URL(fileURLWithPath: "/tmp").appendingPathComponent(UUID().uuidString)
    try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: false,
                                            attributes: [.posixPermissions: 0o700])
    defer { try? FileManager.default.removeItem(at: directory) }
    let path = directory.appendingPathComponent("agent.sock").path
    let listener = Darwin.socket(AF_UNIX, SOCK_STREAM, 0)
    try #require(listener >= 0)
    defer { Darwin.close(listener) }
    var address = sockaddr_un()
    address.sun_family = sa_family_t(AF_UNIX)
    withUnsafeMutableBytes(of: &address.sun_path) {
        $0.copyBytes(from: path.utf8CString.map { UInt8(bitPattern: $0) })
    }
    let bound = withUnsafePointer(to: &address) {
        $0.withMemoryRebound(to: sockaddr.self, capacity: 1) {
            Darwin.bind(listener, $0, socklen_t(MemoryLayout<sockaddr_un>.size))
        }
    }
    try #require(bound == 0)
    try #require(Darwin.listen(listener, 1) == 0)

    async let served = blocking { try serveOne(listener: listener, answer: answer) }
    // Unstructured, so a failed server ends this function at once and closes the listener, which ends the client's wait.
    let call = Task.detached { try await call(AgentClient(socketPath: path)) }
    let request = try await served
    let value = try await call.value
    return (try #require(try JSONSerialization.jsonObject(with: request) as? [String: Any]), value)
}

/// Accepts one connection on `listener`, reads its request line and writes `answer`.
private func serveOne(listener: Int32, answer: String) throws -> Data {
    var waiting = pollfd(fd: listener, events: Int16(POLLIN), revents: 0)
    let ready = Darwin.poll(&waiting, 1, 5000)
    guard ready >= 0 else { throw SocketServeError("poll", errno: errno) }
    guard ready > 0 else { throw SocketServeError("poll", reason: "no client connected within 5 seconds") }
    let peer = Darwin.accept(listener, nil, nil)
    guard peer >= 0 else { throw SocketServeError("accept", errno: errno) }
    let stream = FileHandle(fileDescriptor: peer, closeOnDealloc: true)
    var timeout = timeval(tv_sec: 5, tv_usec: 0)
    guard setsockopt(peer, SOL_SOCKET, SO_RCVTIMEO, &timeout, socklen_t(MemoryLayout<timeval>.size)) == 0 else {
        throw SocketServeError("setsockopt(SO_RCVTIMEO)", errno: errno)
    }
    var request = Data()
    var buffer = [UInt8](repeating: 0, count: 512)
    while request.last != 0x0A {
        let count = Darwin.read(peer, &buffer, buffer.count)
        if count < 0 && errno == EINTR { continue }
        guard count >= 0 else { throw SocketServeError("read", errno: errno) }
        guard count > 0 else { throw SocketServeError("read", reason: "the client closed before its request ended") }
        request.append(contentsOf: buffer.prefix(count))
    }
    try stream.write(contentsOf: Data((answer + "\n").utf8))
    return request
}

@Test func authenticatedDevelopmentSocketExchangesARequest() async throws {
    let (json, _) = try await exchange(answer: #"{"ok":true,"data":{"auto_maintain":true}}"#) { client in
        try await blocking { try client.setAutoMaintain(true) }
    }
    #expect(json["method"] as? String == "settings.set_auto_maintain")
}

/// A Hub that gives every request to its host the same answer and keeps what it received. Each test uses its own host.
private final class EnrollmentHub: URLProtocol, @unchecked Sendable {
    struct Received: Sendable {
        let method: String?
        let path: String
        let contentType: String?
        let body: Data
    }

    private struct Host {
        let status: Int
        let answer: String
        var received: [Received] = []
    }

    private static let hosts = Mutex<[String: Host]>([:])

    /// A client of a new host, and a reader of the requests that host received.
    static func client(
        status: Int = 200, answer: String
    ) -> (client: AgentClient, received: @Sendable () -> [Received]) {
        let name = "\(UUID().uuidString.lowercased()).invalid"
        hosts.withLock { $0[name] = Host(status: status, answer: answer) }
        let configuration = URLSessionConfiguration.ephemeral
        configuration.protocolClasses = [EnrollmentHub.self]
        let client = AgentClient(
            hubBaseURL: URL(string: "https://\(name)")!, session: URLSession(configuration: configuration))
        return (client, { hosts.withLock { $0[name]?.received ?? [] } })
    }

    override class func canInit(with request: URLRequest) -> Bool { true }
    override class func canonicalRequest(for request: URLRequest) -> URLRequest { request }
    override func stopLoading() {}

    override func startLoading() {
        let url = request.url!
        let received = Received(
            method: request.httpMethod, path: url.path,
            contentType: request.value(forHTTPHeaderField: "Content-Type"), body: body())
        let host = Self.hosts.withLock { hosts in
            hosts[url.host!]!.received.append(received)
            return hosts[url.host!]!
        }
        let response = HTTPURLResponse(url: url, statusCode: host.status, httpVersion: nil, headerFields: nil)!
        client?.urlProtocol(self, didReceive: response, cacheStoragePolicy: .notAllowed)
        client?.urlProtocol(self, didLoad: Data(host.answer.utf8))
        client?.urlProtocolDidFinishLoading(self)
    }

    private func body() -> Data {
        guard let stream = request.httpBodyStream else { return request.httpBody ?? Data() }
        stream.open()
        defer { stream.close() }
        var data = Data()
        var bytes = [UInt8](repeating: 0, count: 512)
        while case let count = stream.read(&bytes, maxLength: bytes.count), count > 0 {
            data.append(contentsOf: bytes.prefix(count))
        }
        return data
    }
}

private func enrollmentAnswer(key: String? = nil) -> String {
    let member = key.map { #","hub_public_key":"\#($0)""# } ?? ""
    return #"{"data":{"node":"mac","ip":"10.6.0.7","nats_url":"nats://10.6.0.1:4222","subject_prefix":"orbit"\#(member)},"credentials":{"nats_seed":"synthetic-seed"}}"#
}

/// The Hub and the agent get the same account. The agent pins the Hub's key an enrollment names. A Hub from before the
/// key names none, and neither does the request.
@Test(arguments: [nil, String(repeating: "A", count: 43)])
func enrollmentForwardsTheHubKeyOnlyWhenTheHubNamesOne(key: String?) async throws {
    let hub = EnrollmentHub.client(answer: enrollmentAnswer(key: key))
    let enrolled = try await hub.client.selfEnroll(primaryUser: "someone")
    #expect(enrolled.data.node == "mac")
    #expect(enrolled.data.ip == "10.6.0.7")
    #expect(enrolled.data.hubPublicKey == key)
    #expect(enrolled.credentials.natsSeed == "synthetic-seed")

    let received = hub.received()
    #expect(received.count == 1)
    let request = try #require(received.first)
    #expect(request.method == "POST")
    #expect(request.path == "/api/v1/nodes/whoami/enroll")
    #expect(request.contentType == "application/json")
    #expect(String(decoding: request.body, as: UTF8.self) == #"{"primary_user":"someone"}"#)

    let (json, _) = try await exchange(answer: #"{"ok":true,"data":{"enrolled":true,"node":"mac"}}"#) { client in
        try await blocking {
            try client.enroll(enrolled, primaryUser: "someone")
        }
    }
    #expect(json["method"] as? String == "enroll")
    var expected = [
        "node": "mac", "nats_url": "nats://10.6.0.1:4222", "subject_prefix": "orbit",
        "nats_seed": "synthetic-seed", "primary_user": "someone",
    ]
    expected["hub_public_key"] = key
    #expect(json["params"] as? [String: String] == expected)
}

/// The agent gets every field as the Hub wrote it, and none the Hub left out.
@Test(arguments: [true, false])
func enrollmentForwardsTheHubsAnswerVerbatim(nats: Bool) async throws {
    var fields = [
        "node": "mac", "subject_prefix": "orbit", "hub_url": "https://hub.example.com:8443",
        "hub_public_key": String(repeating: "A", count: 43),
    ]
    var seeds = ["node_seed": "synthetic-seed"]
    if nats {
        fields["nats_url"] = "nats://10.6.0.1:4222"
        seeds["nats_seed"] = "synthetic-seed"
    }
    let id = "7d9f1c1e-5b1a-4c57-9c1c-3b1f0e6a2d11"
    let answer = try JSONSerialization.data(withJSONObject: [
        "data": fields.merging(["id": id, "ip": "10.6.0.7", "platform": "macos"]) { $1 }, "credentials": seeds,
    ])
    let hub = EnrollmentHub.client(answer: String(decoding: answer, as: UTF8.self))
    let enrolled = try await hub.client.selfEnroll(primaryUser: "someone")
    let (json, _) = try await exchange(answer: #"{"ok":true,"data":{"enrolled":true,"node":"mac"}}"#) { client in
        try await blocking { try client.enroll(enrolled, primaryUser: "someone") }
    }
    let expected = fields.merging(seeds) { $1 }.merging(["node_id": id, "primary_user": "someone"]) { $1 }
    #expect(json["params"] as? [String: String] == expected)
}

/// The client asks once, says what is wrong and names nothing from the answer.
@Test(arguments: [
    (#""nats_url":"nats://10.6.0.1:4222""#, "{}", "The Hub's enrollment answer has no node key."),
    (#""nats_url":"nats://10.6.0.1:4222""#, #"{"nats_seed":"synthetic-seed","node_seed":"synthetic-other"}"#,
     "The Hub's enrollment answer has two different node keys."),
    (#""hub_url":"https://synthetic-user@hub.orbit""#, #"{"node_seed":"synthetic-seed"}"#,
     "The Hub's enrollment answer has an invalid Hub address."),
    (#""nats_url":7"#, #"{"nats_seed":"synthetic-seed"}"#, "The Hub returned an unexpected response."),
])
func anUnusableEnrollmentFailsClearly(field: String, credentials: String, reason: String) async throws {
    let hub = EnrollmentHub.client(
        answer: #"{"data":{"node":"mac","ip":"10.6.0.7","subject_prefix":"orbit",\#(field)},"credentials":\#(credentials)}"#)
    let error = await #expect(throws: AgentClientError.self) {
        try await hub.client.selfEnroll(primaryUser: "someone")
    }
    #expect(error?.localizedDescription == reason)
    #expect(!String(reflecting: error).contains("synthetic"))
    #expect(hub.received().count == 1)
}

@Test(arguments: ["a", "_", "_svc-1", "a23456789012345678901234567890_-"])
func enrollmentNamesAnAccountTheHubCanStore(user: String) async throws {
    let hub = EnrollmentHub.client(answer: enrollmentAnswer())
    _ = try await hub.client.selfEnroll(primaryUser: user)
    let received = hub.received()
    #expect(received.count == 1)
    #expect(received.first?.contentType == "application/json")
    #expect(received.first.map { String(decoding: $0.body, as: UTF8.self) } == #"{"primary_user":"\#(user)"}"#)
}

/// The Mac still enrolls, with the empty body that names no account.
@Test(arguments: [
    "", "root", "Someone", "some.one", "some one", "1someone", "-someone", "someone\n", "s\u{f6}meone", "someone\u{301}",
    String(repeating: "a", count: 33),
])
func enrollmentLeavesOutAnAccountTheHubCannotStore(user: String) async throws {
    let hub = EnrollmentHub.client(answer: enrollmentAnswer())
    let enrolled = try await hub.client.selfEnroll(primaryUser: user)
    #expect(enrolled.credentials.natsSeed == "synthetic-seed")
    let received = hub.received()
    #expect(received.count == 1)
    let request = try #require(received.first)
    #expect(request.method == "POST")
    #expect(request.contentType == nil)
    #expect(request.body.isEmpty)
}

/// An earlier Hub refuses the field. The client reports that once and names nothing else from the answer.
@Test func aRefusedEnrollmentIsSentOnceAndDisclosesNoCredential() async throws {
    let hub = EnrollmentHub.client(
        status: 422,
        answer: #"{"error":{"code":"validation.failed","message":"unknown field"},"credentials":{"nats_seed":"synthetic-seed"}}"#)
    let error = await #expect(throws: AgentClientError.self) {
        try await hub.client.selfEnroll(primaryUser: "someone")
    }
    #expect(error?.localizedDescription == "unknown field")
    #expect(!String(reflecting: error).contains("synthetic-seed"))
    #expect(hub.received().count == 1)
}

@Test func authenticatedDevelopmentSocketStreamsSnapshotEvents() async throws {
    let line = #"{"ok":true,"event":"snapshot","data":{"status":{"enrolled":true,"online":false,"node":"nick","version":"0.1.0","os":"macos","arch":"arm64","auto_maintain":true,"networks":[],"activity":[]},"tools":[{"name":"ripgrep","kind":"formula","current":"14.1.0","latest":"14.1.1","outdated":true,"needs_quit":false}],"processes":[],"updates_checked_at":"2026-12-11T00:00:00Z"}}"#
    let (json, first) = try await exchange(answer: line) { client -> AgentSnapshot? in
        for try await snap in client.subscribeSnapshots() {
            return snap
        }
        return nil
    }
    #expect(json["method"] as? String == "subscribe")
    let received = try #require(first)
    #expect(received.status.node == "nick")
    #expect(received.status.online == false)
    #expect(received.tools.count == 1)
    #expect(received.tools[0].outdated == true)
    #expect(received.updatesCheckedAt == "2026-12-11T00:00:00Z")
}
