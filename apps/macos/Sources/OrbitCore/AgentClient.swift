import Darwin
import Foundation

public enum AgentClientError: Error, LocalizedError, Sendable {
    case socketUnavailable(String)
    case ioFailed(String)
    case daemonError(String)
    case gatewayUnreachable(String)
    case endpointUnavailable(String)
    case unrecognizedIP(String?)

    public var errorDescription: String? {
        switch self {
        case .socketUnavailable(let path): "Orbit daemon socket not found at \(path)"
        case .ioFailed(let msg): "IPC I/O failed: \(msg)"
        case .daemonError(let msg): msg
        case .gatewayUnreachable(let msg): "Can't reach gateway.orbit: \(msg)"
        case .endpointUnavailable(let msg): msg
        case .unrecognizedIP(let msg):
            msg ?? "This Mac is not registered on the Gateway."
        }
    }
}

/// Pure-Swift client for `orbit-agent`'s local Unix socket IPC and `https://gateway.orbit/api/v1/nodes/whoami`.
public struct AgentClient: Sendable {
    public let socketPaths: [String]
    public let gatewayBaseURL: URL

    public init(
        socketPath: String? = nil,
        gatewayBaseURL: URL? = nil
    ) {
        if let socketPath {
            self.socketPaths = [socketPath]
        } else {
            var candidates: [String] = []
            if let env = ProcessInfo.processInfo.environment["ORBIT_IPC_SOCKET"], !env.isEmpty {
                candidates.append(env)
            }
            candidates.append("/var/run/orbit-agent.sock")
            candidates.append("/tmp/orbit-agent.sock")
            self.socketPaths = candidates
        }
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
                "Gateway at \(gatewayBaseURL.host ?? "gateway.orbit") does not expose /api/v1/nodes/whoami yet."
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
        try callRaw(method: "tools.scan", params: manual ? ["manual": true] : [:])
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

    private func resolvedSocket() throws -> String {
        for path in socketPaths where FileManager.default.fileExists(atPath: path) {
            return path
        }
        throw AgentClientError.socketUnavailable(socketPaths.first ?? "/var/run/orbit-agent.sock")
    }

    private func callRaw<T: Codable & Sendable>(method: String, params: [String: Any]) throws -> T {
        let socketPath = try resolvedSocket()
        let fd = Darwin.socket(AF_UNIX, SOCK_STREAM, 0)
        guard fd >= 0 else {
            throw AgentClientError.ioFailed("socket() failed")
        }
        defer { Darwin.close(fd) }

        var addr = sockaddr_un()
        addr.sun_family = sa_family_t(AF_UNIX)
        let maxLen = MemoryLayout.size(ofValue: addr.sun_path)
        let bytes = socketPath.utf8CString
        guard bytes.count <= maxLen else {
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
            throw AgentClientError.socketUnavailable(socketPath)
        }

        let reqObj: [String: Any] = ["method": method, "params": params]
        var reqData = try JSONSerialization.data(withJSONObject: reqObj)
        reqData.append(0x0A)
        try reqData.withUnsafeBytes { buf in
            guard let base = buf.baseAddress else { return }
            let written = Darwin.write(fd, base, buf.count)
            if written != buf.count {
                throw AgentClientError.ioFailed("short write")
            }
        }

        var response = Data()
        var chunk = [UInt8](repeating: 0, count: 4096)
        while true {
            let n = Darwin.read(fd, &chunk, chunk.count)
            if n <= 0 { break }
            response.append(contentsOf: chunk[0 ..< n])
            if chunk[0 ..< n].contains(0x0A) { break }
        }

        let env = try JSONDecoder().decode(IpcEnvelope<T>.self, from: response)
        if env.ok, let value = env.data {
            return value
        }
        throw AgentClientError.daemonError(env.error ?? "unknown daemon error")
    }
}

/// Ignores arbitrary JSON values when a caller only checks `ok: true`.
private struct AnyCodableStub: Codable, Sendable {
    init(from decoder: Decoder) throws {
        _ = try? decoder.singleValueContainer()
    }
    func encode(to encoder: Encoder) throws {}
}
