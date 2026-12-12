import Darwin
import Foundation
@testable import OrbitCore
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

@Test func authenticatedDevelopmentSocketExchangesARequest() async throws {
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

    let call = Task.detached { try AgentClient(socketPath: path).setAutoMaintain(true) }
    var waiting = pollfd(fd: listener, events: Int16(POLLIN), revents: 0)
    try #require(Darwin.poll(&waiting, 1, 5000) > 0)
    let peer = Darwin.accept(listener, nil, nil)
    try #require(peer >= 0)
    let stream = FileHandle(fileDescriptor: peer, closeOnDealloc: true)
    var timeout = timeval(tv_sec: 5, tv_usec: 0)
    try #require(setsockopt(peer, SOL_SOCKET, SO_RCVTIMEO, &timeout, socklen_t(MemoryLayout<timeval>.size)) == 0)
    var request = Data()
    var buffer = [UInt8](repeating: 0, count: 512)
    while request.last != 0x0A {
        let count = Darwin.read(peer, &buffer, buffer.count)
        if count < 0 && errno == EINTR { continue }
        try #require(count > 0)
        request.append(contentsOf: buffer.prefix(count))
    }
    let json = try #require(try JSONSerialization.jsonObject(with: request) as? [String: Any])
    #expect(json["method"] as? String == "settings.set_auto_maintain")
    try stream.write(contentsOf: Data("{\"ok\":true,\"data\":{\"auto_maintain\":true}}\n".utf8))
    try await call.value
}

@Test func authenticatedDevelopmentSocketStreamsSnapshotEvents() async throws {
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

    let firstSnapshot = Task { () throws -> AgentSnapshot? in
        for try await snap in AgentClient(socketPath: path).subscribeSnapshots() {
            return snap
        }
        return nil
    }
    var waiting = pollfd(fd: listener, events: Int16(POLLIN), revents: 0)
    try #require(Darwin.poll(&waiting, 1, 5000) > 0)
    let peer = Darwin.accept(listener, nil, nil)
    try #require(peer >= 0)
    let stream = FileHandle(fileDescriptor: peer, closeOnDealloc: true)
    var timeout = timeval(tv_sec: 5, tv_usec: 0)
    try #require(setsockopt(peer, SOL_SOCKET, SO_RCVTIMEO, &timeout, socklen_t(MemoryLayout<timeval>.size)) == 0)
    var request = Data()
    var buffer = [UInt8](repeating: 0, count: 512)
    while request.last != 0x0A {
        let count = Darwin.read(peer, &buffer, buffer.count)
        if count < 0 && errno == EINTR { continue }
        try #require(count > 0)
        request.append(contentsOf: buffer.prefix(count))
    }
    let json = try #require(try JSONSerialization.jsonObject(with: request) as? [String: Any])
    #expect(json["method"] as? String == "subscribe")
    let line = #"{"ok":true,"event":"snapshot","data":{"status":{"enrolled":true,"online":false,"node":"nick","version":"0.1.0","os":"macos","arch":"arm64","auto_maintain":true,"networks":[],"activity":[]},"tools":[{"name":"ripgrep","kind":"formula","current":"14.1.0","latest":"14.1.1","outdated":true,"needs_quit":false}],"processes":[],"updates_checked_at":"2026-12-11T00:00:00Z"}}"# + "\n"
    try stream.write(contentsOf: Data(line.utf8))
    let received = try #require(try await firstSnapshot.value)
    #expect(received.status.node == "nick")
    #expect(received.status.online == false)
    #expect(received.tools.count == 1)
    #expect(received.tools[0].outdated == true)
    #expect(received.updatesCheckedAt == "2026-12-11T00:00:00Z")
}
