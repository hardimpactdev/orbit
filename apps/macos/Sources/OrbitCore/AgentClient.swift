import Darwin
import Foundation

public enum AgentClientError: Error, LocalizedError, Sendable {
    case socketUnavailable(String)
    case untrustedPeer(String)
    case ioFailed(String)
    case daemonError(String)
    case gatewayUnreachable(String)
    case endpointUnavailable(String)
    case unrecognizedIP(String?)

    public var errorDescription: String? {
        switch self {
        case .socketUnavailable(let path): "Orbit Agent socket not found at \(path)"
        case .untrustedPeer(let msg): "Cannot verify Orbit Agent: \(msg)"
        case .ioFailed(let msg): "IPC I/O failed: \(msg)"
        case .daemonError(let msg): msg
        case .gatewayUnreachable(let msg): "Can't reach the Hub at gateway.orbit: \(msg)"
        case .endpointUnavailable(let msg): msg
        case .unrecognizedIP(let msg):
            msg ?? "This Mac is not registered on the Hub."
        }
    }
}

/// Pure-Swift client for `orbit-agent`'s local Unix socket IPC and `https://gateway.orbit/api/v1/nodes/whoami`.
public struct AgentClient: Sendable {
    static let daemonSocket = "/var/run/orbit-agent.sock"
    private let socketPath: String
    public var socketPaths: [String] { [socketPath] }
    public let gatewayBaseURL: URL

    public init(
        socketPath: String? = nil,
        gatewayBaseURL: URL? = nil
    ) {
        let override = socketPath ?? ProcessInfo.processInfo.environment["ORBIT_IPC_SOCKET"]
        self.socketPath = override.flatMap { $0.isEmpty ? nil : $0 } ?? Self.daemonSocket
        if let gatewayBaseURL {
            self.gatewayBaseURL = gatewayBaseURL
        } else if let env = ProcessInfo.processInfo.environment["ORBIT_GATEWAY_URL"],
                  let url = URL(string: env)
        {
            self.gatewayBaseURL = url
        } else {
            self.gatewayBaseURL = URL(string: "https://gateway.orbit")!
        }
    }

    public func whoami() async throws -> WhoAmIData {
        let url = gatewayBaseURL.appendingPathComponent("api/v1/nodes/whoami")
        var req = URLRequest(url: url)
        req.timeoutInterval = 4
        let (data, resp): (Data, URLResponse)
        do {
            (data, resp) = try await URLSession.shared.data(for: req)
        } catch {
            throw AgentClientError.gatewayUnreachable(error.localizedDescription)
        }
        guard let http = resp as? HTTPURLResponse else {
            throw AgentClientError.gatewayUnreachable("invalid HTTP response")
        }
        if http.statusCode == 403 {
            let msg = (try? JSONSerialization.jsonObject(with: data) as? [String: Any])
                .flatMap { ($0["error"] as? [String: Any])?["message"] as? String }
            throw AgentClientError.unrecognizedIP(msg)
        }
        if http.statusCode == 404 {
            throw AgentClientError.endpointUnavailable(
                "The Hub at \(gatewayBaseURL.host ?? "gateway.orbit") does not expose /api/v1/nodes/whoami yet."
            )
        }
        guard (200 ..< 300).contains(http.statusCode) else {
            throw AgentClientError.gatewayUnreachable("HTTP \(http.statusCode)")
        }
        return try JSONDecoder().decode(ApiEnvelope<WhoAmIData>.self, from: data).data
    }

    public func status() throws -> AgentStatus {
        try callRaw(method: "status", params: [:])
    }

    public func scanTools(manual: Bool = false) throws -> ScanResult {
        try callRaw(method: manual ? "tools.check_updates" : "tools.scan", params: manual ? ["manual": true] : [:])
    }

    /// Opens a persistent Unix-socket subscription to `orbit-agent` and yields live snapshots
    /// whenever tools, processes, activity, connectivity, or host metrics update.
    public func subscribeSnapshots() -> AsyncThrowingStream<AgentSnapshot, Error> {
        let client = self
        return AsyncThrowingStream { continuation in
            let fdBox = LockedFD()
            continuation.onTermination = { _ in
                fdBox.closeIfOpen()
            }
            DispatchQueue.global(qos: .userInitiated).async {
                do {
                    let fd = try client.openSocket(receiveTimeoutSecs: nil)
                    fdBox.set(fd)
                    defer { fdBox.closeIfOpen() }

                    let req = Data("{\"method\":\"subscribe\",\"params\":{}}\n".utf8)
                    try client.writeAll(fd: fd, data: req)

                    var buffer = Data()
                    var chunk = [UInt8](repeating: 0, count: 4096)
                    let decoder = JSONDecoder()

                    while true {
                        let n = Darwin.read(fd, &chunk, chunk.count)
                        if n == 0 {
                            continuation.finish()
                            return
                        }
                        if n < 0 {
                            if errno == EINTR { continue }
                            if fdBox.isClosed {
                                continuation.finish()
                                return
                            }
                            throw AgentClientError.ioFailed("IPC stream read failed (errno \(errno))")
                        }
                        buffer.append(contentsOf: chunk[0 ..< n])
                        while let newline = buffer.firstIndex(of: 0x0A) {
                            let line = Data(buffer[..<newline])
                            buffer.removeSubrange(...newline)
                            if line.isEmpty { continue }
                            let env = try decoder.decode(IpcEventEnvelope<AgentSnapshot>.self, from: line)
                            if env.ok, let snapshot = env.data {
                                continuation.yield(snapshot)
                            } else {
                                throw AgentClientError.daemonError(env.error ?? "subscription error")
                            }
                        }
                    }
                } catch {
                    if !fdBox.isClosed {
                        continuation.finish(throwing: error)
                    } else {
                        continuation.finish()
                    }
                }
            }
        }
    }

    public func selfEnroll() async throws -> SelfEnrollEnvelope {
        let url = gatewayBaseURL.appendingPathComponent("api/v1/nodes/whoami/enroll")
        var req = URLRequest(url: url)
        req.httpMethod = "POST"
        req.timeoutInterval = 10
        let (data, resp): (Data, URLResponse)
        do {
            (data, resp) = try await URLSession.shared.data(for: req)
        } catch {
            throw AgentClientError.gatewayUnreachable(error.localizedDescription)
        }
        guard let http = resp as? HTTPURLResponse, (200 ..< 300).contains(http.statusCode) else {
            let msg = (try? JSONSerialization.jsonObject(with: data) as? [String: Any])
                .flatMap { ($0["error"] as? [String: Any])?["message"] as? String }
            throw AgentClientError.daemonError(msg ?? "Self-enrollment failed")
        }
        return try JSONDecoder().decode(SelfEnrollEnvelope.self, from: data)
    }

    public func enroll(who: WhoAmIData, natsSeed: String, primaryUser: String) throws {
        let _: [String: AnyCodableStub] = try callRaw(
            method: "enroll",
            params: [
                "node": who.node,
                "nats_url": who.natsUrl,
                "subject_prefix": who.subjectPrefix,
                "nats_seed": natsSeed,
                "primary_user": primaryUser,
            ]
        )
    }

    public func setAutoMaintain(_ enabled: Bool) throws {
        let _: [String: Bool] = try callRaw(
            method: "settings.set_auto_maintain",
            params: ["enabled": enabled]
        )
    }

    public func connectNetwork(id: String) throws {
        let _: [String: String] = try callRaw(method: "networks.connect", params: ["id": id])
    }

    public func disconnectNetwork() throws {
        let _: [String: String?] = try callRaw(method: "networks.disconnect", params: [:])
    }

    public func importNetwork(id: String, name: String, config: String) throws {
        let _: [String: String] = try callRaw(
            method: "networks.import",
            params: ["id": id, "name": name, "config": config]
        )
    }

    public func upgradeTools(names: [String] = []) throws {
        let payload: [String: Any] = names.isEmpty ? [:] : ["names": names]
        let _: [String: AnyCodableStub] = try callRaw(method: "tools.upgrade", params: payload)
    }

    public func controlProcess(label: String, action: String) throws {
        let _: [String: AnyCodableStub] = try callRaw(
            method: "process.\(action)",
            params: ["label": label]
        )
    }

    static func trustsPeer(uid: uid_t, at path: String, currentUID: uid_t) -> Bool {
        uid == 0 || (path != daemonSocket && uid == currentUID)
    }

    private func openSocket(receiveTimeoutSecs: Int?) throws -> Int32 {
        let fd = Darwin.socket(AF_UNIX, SOCK_STREAM, 0)
        guard fd >= 0 else {
            throw AgentClientError.ioFailed("socket() failed")
        }

        var addr = sockaddr_un()
        addr.sun_family = sa_family_t(AF_UNIX)
        let maxLen = MemoryLayout.size(ofValue: addr.sun_path)
        let bytes = socketPath.utf8CString
        guard bytes.count <= maxLen else {
            Darwin.close(fd)
            throw AgentClientError.socketUnavailable(socketPath)
        }
        withUnsafeMutableBytes(of: &addr.sun_path) { raw in
            bytes.withUnsafeBytes { src in
                raw.copyMemory(from: src)
            }
        }

        let connectRes = withUnsafePointer(to: &addr) { ptr in
            ptr.withMemoryRebound(to: sockaddr.self, capacity: 1) { sa in
                Darwin.connect(fd, sa, socklen_t(MemoryLayout<sockaddr_un>.size))
            }
        }
        guard connectRes == 0 else {
            Darwin.close(fd)
            throw AgentClientError.socketUnavailable(socketPath)
        }

        var peerUid = uid_t.max
        var peerGid = gid_t.max
        guard Darwin.getpeereid(fd, &peerUid, &peerGid) == 0 else {
            Darwin.close(fd)
            throw AgentClientError.untrustedPeer("cannot read peer credentials at \(socketPath)")
        }
        guard Self.trustsPeer(uid: peerUid, at: socketPath, currentUID: Darwin.geteuid()) else {
            Darwin.close(fd)
            throw AgentClientError.untrustedPeer("unexpected uid \(peerUid) at \(socketPath)")
        }

        var enabled: Int32 = 1
        var sendTimeout = timeval(tv_sec: 10, tv_usec: 0)
        guard setsockopt(fd, SOL_SOCKET, SO_NOSIGPIPE, &enabled, socklen_t(MemoryLayout<Int32>.size)) == 0,
              setsockopt(fd, SOL_SOCKET, SO_SNDTIMEO, &sendTimeout, socklen_t(MemoryLayout<timeval>.size)) == 0 else {
            let err = String(cString: strerror(errno))
            Darwin.close(fd)
            throw AgentClientError.ioFailed("configure socket: \(err)")
        }
        if let receiveTimeoutSecs {
            var receiveTimeout = timeval(tv_sec: receiveTimeoutSecs, tv_usec: 0)
            guard setsockopt(fd, SOL_SOCKET, SO_RCVTIMEO, &receiveTimeout, socklen_t(MemoryLayout<timeval>.size)) == 0 else {
                let err = String(cString: strerror(errno))
                Darwin.close(fd)
                throw AgentClientError.ioFailed("configure socket: \(err)")
            }
        }
        return fd
    }

    private func writeAll(fd: Int32, data: Data) throws {
        try data.withUnsafeBytes { buf in
            guard let base = buf.baseAddress else { return }
            var offset = 0
            while offset < buf.count {
                let written = Darwin.write(fd, base.advanced(by: offset), buf.count - offset)
                if written < 0 && errno == EINTR { continue }
                guard written > 0 else {
                    throw AgentClientError.ioFailed("write: \(String(cString: strerror(errno)))")
                }
                offset += written
            }
        }
    }

    private func callRaw<T: Codable & Sendable>(method: String, params: [String: Any]) throws -> T {
        // Package scans and upgrades may take several minutes. Readiness probes should fail promptly.
        let receiveTimeoutSecs = method.hasPrefix("tools.") ? 900 : (method == "status" ? 5 : 60)
        let fd = try openSocket(receiveTimeoutSecs: receiveTimeoutSecs)
        defer { Darwin.close(fd) }

        let reqObj: [String: Any] = ["method": method, "params": params]
        var reqData = try JSONSerialization.data(withJSONObject: reqObj)
        reqData.append(0x0A)
        try writeAll(fd: fd, data: reqData)

        var response = Data()
        var chunk = [UInt8](repeating: 0, count: 4096)
        while true {
            let n = Darwin.read(fd, &chunk, chunk.count)
            if n < 0 && errno == EINTR { continue }
            guard n >= 0 else {
                throw AgentClientError.ioFailed("read: \(String(cString: strerror(errno)))")
            }
            guard n > 0 else {
                throw AgentClientError.ioFailed("Orbit Agent closed the socket before replying")
            }
            response.append(contentsOf: chunk[0 ..< n])
            if chunk[0 ..< n].contains(0x0A) { break }
        }

        let env = try JSONDecoder().decode(IpcEnvelope<T>.self, from: response)
        if env.ok, let value = env.data {
            return value
        }
        throw AgentClientError.daemonError(env.error ?? "unknown Orbit Agent error")
    }
}

private final class LockedFD: @unchecked Sendable {
    private let lock = NSLock()
    private var fd: Int32 = -1
    private var closed = false

    var isClosed: Bool {
        lock.lock()
        defer { lock.unlock() }
        return closed
    }

    func set(_ fd: Int32) {
        lock.lock()
        defer { lock.unlock() }
        if closed {
            Darwin.close(fd)
        } else {
            self.fd = fd
        }
    }

    func closeIfOpen() {
        lock.lock()
        let toClose = fd
        fd = -1
        closed = true
        lock.unlock()
        if toClose >= 0 {
            _ = Darwin.shutdown(toClose, SHUT_RDWR)
            Darwin.close(toClose)
        }
    }
}

/// Ignores arbitrary JSON values when a caller only checks `ok: true`.
private struct AnyCodableStub: Codable, Sendable {
    init(from decoder: Decoder) throws {
        _ = try? decoder.singleValueContainer()
    }
    func encode(to encoder: Encoder) throws {}
}
