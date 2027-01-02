import Darwin
import Foundation

public enum AgentClientError: Error, LocalizedError, Sendable {
    case socketUnavailable(String)
    case untrustedPeer(String)
    case ioFailed(String)
    case daemonError(String)
    case hubUnreachable(String)
    case hubRequest(String)
    case endpointUnavailable(String)
    case unrecognizedIP(String?)

    public var errorDescription: String? {
        switch self {
        case .socketUnavailable(let path): "Orbit Agent socket not found at \(path)"
        case .untrustedPeer(let msg): "Cannot verify Orbit Agent: \(msg)"
        case .ioFailed(let msg): "IPC I/O failed: \(msg)"
        case .daemonError(let msg): msg
        case .hubUnreachable(let msg): "Can't reach the Hub at hub.orbit: \(msg)"
        case .endpointUnavailable(let msg), .hubRequest(let msg): msg
        case .unrecognizedIP(let msg):
            msg ?? "This Mac is not registered on the Hub."
        }
    }
}

/// Pure-Swift client for `orbit-agent`'s local Unix socket IPC and the Hub HTTP API.
public struct AgentClient: Sendable {
    static let daemonSocket = "/var/run/orbit-agent.sock"
    private let session: URLSession
    private let socketPath: String
    public var socketPaths: [String] { [socketPath] }
    public let hubBaseURL: URL

    public init(
        socketPath: String? = nil,
        hubBaseURL: URL? = nil,
        session: URLSession = .shared
    ) {
        self.session = session
        let override = socketPath ?? ProcessInfo.processInfo.environment["ORBIT_IPC_SOCKET"]
        self.socketPath = override.flatMap { $0.isEmpty ? nil : $0 } ?? Self.daemonSocket
        if let hubBaseURL {
            self.hubBaseURL = hubBaseURL
        } else if let env = ProcessInfo.processInfo.environment["ORBIT_HUB_URL"],
                  let url = URL(string: env)
        {
            self.hubBaseURL = url
        } else {
            self.hubBaseURL = URL(string: "https://hub.orbit")!
        }
    }

    public func whoami() async throws -> WhoAmIData {
        try await hub("GET", "api/v1/nodes/whoami", timeout: 4)
    }

    public func searchTools(_ query: String) async throws -> ToolSearchResults {
        try await hub("GET", "api/v1/tools/search", query: [localNode(), URLQueryItem(name: "q", value: query)])
    }

    public func managedTools() async throws -> [ManagedTool] {
        try await hub("GET", "api/v1/tools", query: [localNode()])
    }

    public func toolManagers() async throws -> [ToolManager] {
        struct Inventory: Codable, Sendable { let managers: [ToolManager] }
        let inventory: Inventory = try await hub("GET", "api/v1/tool-managers", query: [localNode()])
        return inventory.managers
    }

    /// Public packages start an operation. Orbit apps enroll for delivery immediately.
    public func installTool(_ package: ToolPackage) async throws -> ToolOperation? {
        let body = try await packageBody(package)
        if package.manager == "orbit" {
            struct Enrollment: Codable, Sendable { let id: Int }
            let _: Enrollment = try await hub("POST", "api/v1/tools", body: body)
            return nil
        }
        let operation: ToolOperation = try await hub("POST", "api/v1/tools", body: body)
        return operation
    }

    public func adoptTool(_ package: ToolPackage) async throws {
        struct Adoption: Codable, Sendable {
            struct Tool: Codable, Sendable { let id: Int }
            let tool: Tool
        }
        let _: Adoption = try await hub("POST", "api/v1/tools/adopt", body: packageBody(package))
    }

    public func toolOperation(_ id: UUID) async throws -> ToolOperation {
        try await hub("GET", "api/v1/operations/\(id.uuidString.lowercased())")
    }

    public func toolPreferences(_ scope: ToolPreferenceScope) async throws -> ToolPreferences {
        try await hub("GET", "api/v1/tool-preferences", query: [selector(scope)])
    }

    public func setToolPreferences(
        _ scope: ToolPreferenceScope, priority: [String], muted: [String]
    ) async throws -> ToolPreferences {
        let body = try JSONEncoder().encode(["priority": priority, "muted": muted])
        return try await hub("PUT", "api/v1/tool-preferences", query: [selector(scope)], body: body)
    }

    public func resetToolPreferences(_ scope: ToolPreferenceScope) async throws -> ToolPreferences {
        try await hub("DELETE", "api/v1/tool-preferences", query: [selector(scope)])
    }

    private func localNode() async throws -> URLQueryItem {
        try await URLQueryItem(name: "node", value: whoami().node)
    }

    private func selector(_ scope: ToolPreferenceScope) async throws -> URLQueryItem {
        switch scope {
        case .mac: try await localNode()
        case .fleet: URLQueryItem(name: "platform", value: "macos")
        }
    }

    private func packageBody(_ package: ToolPackage) async throws -> Data {
        try await JSONEncoder().encode([
            "node": whoami().node, "manager": package.manager, "package": package.package,
        ])
    }

    private func hub<T: Codable & Sendable>(
        _ method: String, _ path: String, query: [URLQueryItem] = [],
        body: Data? = nil, timeout: TimeInterval = 30
    ) async throws -> T {
        try Task.checkCancellation()
        let url = hubBaseURL.appendingPathComponent(path)
        guard var parts = URLComponents(url: url, resolvingAgainstBaseURL: false) else {
            throw AgentClientError.hubUnreachable("Invalid Hub address.")
        }
        if !query.isEmpty {
            parts.queryItems = query
            // The Hub parses form-style queries, where a literal plus would become a space.
            parts.percentEncodedQuery = parts.percentEncodedQuery?.replacingOccurrences(of: "+", with: "%2B")
        }
        guard let endpoint = parts.url else {
            throw AgentClientError.hubUnreachable("Invalid Hub address.")
        }
        var request = URLRequest(url: endpoint, cachePolicy: .reloadIgnoringLocalCacheData, timeoutInterval: timeout)
        request.httpMethod = method
        request.httpBody = body
        if body != nil { request.setValue("application/json", forHTTPHeaderField: "Content-Type") }

        let (data, response): (Data, URLResponse)
        do {
            (data, response) = try await session.data(for: request)
        } catch {
            try Task.checkCancellation()
            throw AgentClientError.hubUnreachable("Check your connection and try again.")
        }
        guard let http = response as? HTTPURLResponse else {
            throw AgentClientError.hubUnreachable("Invalid HTTP response.")
        }
        if path.hasSuffix("/nodes/whoami") {
            if http.statusCode == 403 { throw AgentClientError.unrecognizedIP(nil) }
            if http.statusCode == 404 {
                throw AgentClientError.endpointUnavailable("The Hub doesn't support /nodes/whoami yet.")
            }
        }
        guard (200 ..< 300).contains(http.statusCode) else {
            // Server messages, failing URLs and transport errors can contain credentials.
            let code = try? JSONDecoder().decode(HubFailure.self, from: data).error.code
            throw AgentClientError.toolFailure(code, status: http.statusCode)
        }
        do {
            return try JSONDecoder().decode(ApiEnvelope<T>.self, from: data).data
        } catch {
            throw AgentClientError.hubRequest("The Hub returned an unexpected response.")
        }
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

    /// Asks the Hub once for this Mac's identity. `primaryUser` is the account the Hub may store as the Mac's login user.
    /// One it can't store stays out of the request, and the Mac still enrolls.
    public func selfEnroll(primaryUser: String) async throws -> SelfEnrollEnvelope {
        let url = hubBaseURL.appendingPathComponent("api/v1/nodes/whoami/enroll")
        var req = URLRequest(url: url)
        req.httpMethod = "POST"
        req.timeoutInterval = 10
        if Self.isLoginUser(primaryUser) {
            req.httpBody = try JSONEncoder().encode(["primary_user": primaryUser])
            req.setValue("application/json", forHTTPHeaderField: "Content-Type")
        }
        let (data, resp): (Data, URLResponse)
        do {
            (data, resp) = try await session.data(for: req)
        } catch {
            throw AgentClientError.hubUnreachable(error.localizedDescription)
        }
        guard let http = resp as? HTTPURLResponse, (200 ..< 300).contains(http.statusCode) else {
            let msg = (try? JSONSerialization.jsonObject(with: data) as? [String: Any])
                .flatMap { ($0["error"] as? [String: Any])?["message"] as? String }
            throw AgentClientError.daemonError(msg ?? "Self-enrollment failed")
        }
        do {
            return try JSONDecoder().decode(SelfEnrollEnvelope.self, from: data)
        } catch let error as AgentClientError {
            throw error
        } catch {
            throw AgentClientError.hubRequest("The Hub returned an unexpected response.")
        }
    }

    /// The Hub's rule for a node's login user (`is_login_user` in `crates/proto`).
    static func isLoginUser(_ user: String) -> Bool {
        user != "root" && user.range(of: #"\A[a-z_][a-z0-9_-]{0,31}\z"#, options: .regularExpression) != nil
    }

    /// Hands the agent what the Hub answered, as the Hub wrote it. A field the Hub left out stays out.
    public func enroll(_ enrollment: SelfEnrollEnvelope, primaryUser: String) throws {
        let (who, credentials) = (enrollment.data, enrollment.credentials)
        var params: [String: Any] = [
            "node": who.node,
            "subject_prefix": who.subjectPrefix,
            "primary_user": primaryUser,
        ]
        params["node_id"] = who.id
        params["nats_url"] = who.natsUrl
        params["nats_seed"] = credentials.natsSeed
        params["hub_url"] = who.hubUrl
        params["hub_public_key"] = who.hubPublicKey
        params["node_seed"] = credentials.nodeSeed
        let _: [String: AnyCodableStub] = try callRaw(method: "enroll", params: params)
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

    /// The user clicked "Allow": Orbit Agent tests App Management, or macOS asks about Automation.
    public func requestPermission(_ permission: AppPermissions.Permission) throws {
        let _: [String: AppPermissions] = try callRaw(
            method: "permissions.request", params: ["permission": permission.rawValue])
    }

    /// Reads Automation without a prompt. It never tests App Management.
    public func readAutomationPermission() throws {
        let _: [String: AppPermissions] = try callRaw(method: "permissions.read_automation", params: [:])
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
        let receiveTimeoutSecs =
            switch method {
            // Package scans and upgrades may take several minutes.
            case _ where method.hasPrefix("tools."): 900
            // Readiness probes should fail promptly.
            case "status": 5
            // Orbit Agent waits 110 seconds for the user to answer macOS.
            case "permissions.request": 120
            default: 60
            }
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

private struct HubFailure: Decodable {
    struct Detail: Decodable { let code: String }
    let error: Detail
}

extension ToolOperation {
    public var failure: AgentClientError? {
        switch status {
        case .cancelled: .hubRequest("The installation was cancelled.")
        case .failed: .toolFailure(errorCode)
        default: nil
        }
    }
}

extension AgentClientError {
    fileprivate static func toolFailure(_ code: String?, status: Int? = nil) -> Self {
        let message =
            switch code {
            case "node.busy": "This Mac is busy. Try again when the current operation finishes."
            case "node.unavailable", "tool.node_offline": "This Mac is offline. Check Orbit Agent and try again."
            case "tool.node_unmanaged": "Register this Mac with the Hub first."
            case "tool.package_invalid": "Check the package name or tap for this manager."
            case "tool.manager_unsupported": "This Mac doesn't support that manager."
            case "tool.package_already_installed": "Already installed. Search again to adopt this package."
            case "tool.app_management_denied":
                "macOS blocked this change. Allow App Management for Orbit Agent in Orbit's Settings, then try again."
            case "tool.package_absent", "tool.not_observed": "Orbit hasn't detected this package on this Mac."
            default:
                switch status {
                case 403: "The Hub denied access to this action."
                case 404: "The Hub couldn't find the requested resource."
                case 409: "The request conflicts with the current Hub state. Refresh and try again."
                case 422: "The Hub couldn't validate the request. Check your entries."
                case nil: "Installation failed. Check Activity for details."
                case let status?: "The Hub couldn't complete the request (HTTP \(status))."
                }
            }
        return .hubRequest(message)
    }
}
