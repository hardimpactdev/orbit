import Darwin
import Foundation
@testable import Orbit
import OrbitCore
import Synchronization
import Testing

private func enrolledStatus(_ enrolled: Bool = true) throws -> AgentStatus {
    let json = """
    {"enrolled":\(enrolled),"online":true,"node":"nick","version":"1","os":"macos","arch":"arm64",\
    "auto_maintain":true,"networks":[],"activity":[]}
    """
    return try JSONDecoder().decode(AgentStatus.self, from: Data(json.utf8))
}

/// An `OrbitState` whose client points at a socket that does not exist, so nothing reaches a real agent.
@MainActor
private func state(
    installed: Bool,
    timeout: Duration = .milliseconds(60),
    status: @escaping () async throws -> AgentStatus
) -> OrbitState {
    OrbitState(
        client: AgentClient(socketPath: "/tmp/orbit-test-\(UUID().uuidString).sock"),
        daemonEffects: DaemonEffects(
            status: status,
            agentInstalled: { installed },
            timeout: timeout,
            pollInterval: .milliseconds(5)
        ),
        sync: false
    )
}

@MainActor
@Test func enrollWaitsForASocketThatAppearsLate() async throws {
    let live = try enrolledStatus()
    var probes = 0
    let state = state(installed: false, timeout: .seconds(30)) {
        probes += 1
        if probes < 3 { throw AgentClientError.socketUnavailable("/var/run/orbit-agent.sock") }
        return live
    }
    try await state.enroll()
    #expect(probes == 3)
    #expect(state.hasBeenEnrolled && state.showingOnboardingDone)
}

@MainActor
@Test(arguments: [(true, "not responding"), (false, "not installed")])
func aSilentSocketReportsWhetherTheAgentIsInstalled(installed: Bool, expected: String) async throws {
    var probes = 0
    let state = state(installed: installed) {
        probes += 1
        throw AgentClientError.socketUnavailable("/var/run/orbit-agent.sock")
    }
    let actions: [() async throws -> Void] = [
        { try await state.enroll() },
        { try await state.saveAndConnect(id: "orbit", name: "Orbit", config: "[Interface]\n") },
    ]
    for action in actions {
        probes = 0
        do {
            try await action()
            Issue.record("expected an unavailable daemon")
        } catch AgentClientError.daemonError(let message) {
            #expect(message.contains(expected))
        }
        #expect(probes > 1)
    }
    #expect(!state.hasBeenEnrolled && !state.showingOnboardingDone)
}

@MainActor
@Test func otherDaemonErrorsAreNotRetried() async throws {
    var probes = 0
    let state = state(installed: true) {
        probes += 1
        throw AgentClientError.daemonError("refused")
    }
    await #expect(throws: AgentClientError.self) { try await state.enroll() }
    #expect(probes == 1)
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

    /// A client of a new host and of the agent at `socketPath`, and a reader of the requests that host received.
    static func client(
        socketPath: String, status: Int, answer: String
    ) -> (client: AgentClient, received: @Sendable () -> [Received]) {
        let name = "\(UUID().uuidString.lowercased()).invalid"
        hosts.withLock { $0[name] = Host(status: status, answer: answer) }
        let configuration = URLSessionConfiguration.ephemeral
        configuration.protocolClasses = [EnrollmentHub.self]
        let client = AgentClient(
            socketPath: socketPath, hubBaseURL: URL(string: "https://\(name)")!,
            session: URLSession(configuration: configuration))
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

/// A local agent that accepts every enrollment and keeps the request lines it received.
private final class EnrollmentAgent: Sendable {
    let path = "/tmp/orbit-test-\(UUID().uuidString).sock"
    private let listener: Int32
    private let lines = Mutex<[Data]>([])

    var received: [Data] { lines.withLock { $0 } }

    init() throws {
        listener = Darwin.socket(AF_UNIX, SOCK_STREAM, 0)
        try #require(listener >= 0)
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
        try #require(Darwin.listen(listener, 4) == 0)
        // On its own thread: the client blocks one of Swift's concurrency threads while it waits for the answer.
        Thread.detachNewThread { [self] in
            while case let peer = Darwin.accept(listener, nil, nil), peer >= 0 {
                let stream = FileHandle(fileDescriptor: peer, closeOnDealloc: true)
                var line = Data()
                while line.last != 0x0A, let byte = try? stream.read(upToCount: 1), !byte.isEmpty {
                    line.append(byte)
                }
                lines.withLock { $0.append(line) }
                try? stream.write(contentsOf: Data((#"{"ok":true,"data":{"enrolled":true}}"# + "\n").utf8))
            }
        }
    }

    func stop() {
        Darwin.shutdown(listener, SHUT_RDWR)
        Darwin.close(listener)
        Darwin.unlink(path)
    }
}

/// An `OrbitState` at `client` whose agent reports each of `enrolled` in turn, and then the last one again.
@MainActor
private func state(client: AgentClient, enrolled: [Bool]) throws -> OrbitState {
    var statuses = try enrolled.map(enrolledStatus)
    return OrbitState(
        client: client,
        daemonEffects: DaemonEffects(
            status: { statuses.count > 1 ? statuses.removeFirst() : statuses[0] },
            agentInstalled: { true }
        ),
        sync: false
    )
}

@MainActor
@Test func aFreshEnrollmentGivesTheHubAndTheAgentTheSameAccount() async throws {
    let agent = try EnrollmentAgent()
    defer { agent.stop() }
    let hub = EnrollmentHub.client(
        socketPath: agent.path, status: 200,
        answer: #"{"data":{"node":"mac","ip":"10.6.0.7","nats_url":"nats://10.6.0.1:4222","subject_prefix":"orbit"},"credentials":{"nats_seed":"synthetic-seed"}}"#)
    let state = try state(client: hub.client, enrolled: [false, true])
    try await state.enroll()

    let user = NSUserName()
    // The account that runs the tests can be one the Hub does not store.
    let named = user != "root" && user.wholeMatch(of: /[a-z_][a-z0-9_-]{0,31}/) != nil
    let received = hub.received()
    #expect(received.count == 1)
    let request = try #require(received.first)
    #expect(request.method == "POST")
    #expect(request.path == "/api/v1/nodes/whoami/enroll")
    #expect(request.contentType == (named ? "application/json" : nil))
    #expect(String(decoding: request.body, as: UTF8.self) == (named ? #"{"primary_user":"\#(user)"}"# : ""))

    #expect(agent.received.count == 1)
    let line = try #require(agent.received.first)
    let json = try #require(try JSONSerialization.jsonObject(with: line) as? [String: Any])
    #expect(json["method"] as? String == "enroll")
    #expect(json["params"] as? [String: String] == [
        "node": "mac", "nats_url": "nats://10.6.0.1:4222", "subject_prefix": "orbit",
        "nats_seed": "synthetic-seed", "primary_user": user,
    ])
    #expect(state.whoami?.node == "mac")
    #expect(state.isEnrolled && state.hasBeenEnrolled && state.showingOnboardingDone)
}

@MainActor
@Test func aRefusedEnrollmentStopsBeforeTheAgent() async throws {
    let agent = try EnrollmentAgent()
    defer { agent.stop() }
    let hub = EnrollmentHub.client(
        socketPath: agent.path, status: 422,
        answer: #"{"error":{"code":"validation.failed","message":"unknown field"}}"#)
    let state = try state(client: hub.client, enrolled: [false])
    let error = await #expect(throws: AgentClientError.self) { try await state.enroll() }
    #expect(error?.localizedDescription == "unknown field")
    #expect(hub.received().count == 1)
    #expect(agent.received.isEmpty)
    #expect(state.whoami == nil && state.status == nil && state.lastError == nil)
    #expect(!state.hasBeenEnrolled && !state.showingOnboardingDone)
}

/// An answer without a node key, or with two, reaches neither the agent nor the app's state.
@MainActor
@Test(arguments: ["{}", #"{"nats_seed":"synthetic-seed","node_seed":"synthetic-other"}"#])
func anUnusableEnrollmentStopsBeforeTheAgent(credentials: String) async throws {
    let agent = try EnrollmentAgent()
    defer { agent.stop() }
    let hub = EnrollmentHub.client(
        socketPath: agent.path, status: 200,
        answer: #"{"data":{"node":"mac","ip":"10.6.0.7","nats_url":"nats://10.6.0.1:4222","subject_prefix":"orbit"},"credentials":\#(credentials)}"#)
    let state = try state(client: hub.client, enrolled: [false])
    let error = await #expect(throws: AgentClientError.self) { try await state.enroll() }
    #expect(error?.localizedDescription.contains("node key") == true)
    #expect(!String(reflecting: error).contains("synthetic"))
    #expect(hub.received().count == 1)
    #expect(agent.received.isEmpty)
    #expect(state.whoami == nil && state.status == nil && state.lastError == nil)
    #expect(!state.hasBeenEnrolled && !state.showingOnboardingDone)
}

@MainActor
@Test func anEnrolledMacAsksNeitherTheHubNorTheAgent() async throws {
    let agent = try EnrollmentAgent()
    defer { agent.stop() }
    let hub = EnrollmentHub.client(socketPath: agent.path, status: 200, answer: "{}")
    let state = try state(client: hub.client, enrolled: [true])
    try await state.enroll()
    #expect(hub.received().isEmpty)
    #expect(agent.received.isEmpty)
    #expect(state.isEnrolled && state.showingOnboardingDone)
}

@Test func theAgentIsDetectedByItsBinaryOrItsLaunchDaemon() {
    #expect(OrbitState.agentPaths == [
        "/opt/orbit-agent/current/bin/orbit-agent",
        "/Library/LaunchDaemons/dev.hardimpact.orbit.agent.plist",
    ])
    #expect(!OrbitState.agentInstalled { _ in false })
    for path in OrbitState.agentPaths {
        #expect(OrbitState.agentInstalled { $0 == path })
    }
}
