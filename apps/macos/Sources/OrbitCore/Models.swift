import Foundation

public struct HostMetrics: Codable, Sendable, Equatable {
    public let cpuPct: Int
    public let memPct: Int
    public let diskPct: Int

    enum CodingKeys: String, CodingKey {
        case cpuPct = "cpu_pct"
        case memPct = "mem_pct"
        case diskPct = "disk_pct"
    }

    public init(cpuPct: Int, memPct: Int, diskPct: Int) {
        self.cpuPct = cpuPct
        self.memPct = memPct
        self.diskPct = diskPct
    }
}

public struct NetworkProfile: Codable, Sendable, Equatable, Identifiable {
    public let id: String
    public let name: String
    public let ip: String?
    public let active: Bool

    public init(id: String, name: String, ip: String? = nil, active: Bool) {
        self.id = id
        self.name = name
        self.ip = ip
        self.active = active
    }
}

public struct ActivityEntry: Codable, Sendable, Equatable, Identifiable {
    public let id: String
    public let kind: String
    public let title: String
    public let detail: String?
    public let at: String
    public let status: String
}

public struct RemoteControlStatus: Codable, Sendable, Equatable {
    public enum Readiness: String, Codable, Sendable {
        case ready
        case needsPermissions = "needs_permissions"
        case notRunning = "not_running"
    }

    public struct Permissions: Codable, Sendable, Equatable {
        public let screenCapture: Bool
        public let accessibility: Bool
        public let postEvents: Bool

        enum CodingKeys: String, CodingKey {
            case screenCapture = "screen_capture"
            case accessibility
            case postEvents = "post_events"
        }
    }

    public let optedIn: Bool
    public let status: Readiness
    public let enabled: Bool
    public let permissions: Permissions?
    public let viewer: String?

    enum CodingKeys: String, CodingKey {
        case optedIn = "opted_in"
        case status, enabled, permissions, viewer
    }

    public var screenRecordingAllowed: Bool { permissions?.screenCapture == true }
    public var accessibilityAllowed: Bool {
        permissions?.accessibility == true && permissions?.postEvents == true
    }

    public var shouldKickstartHelper: Bool {
        guard optedIn, status != .ready, viewer == nil else { return false }
        guard permissions != nil else { return status == .needsPermissions }
        return !screenRecordingAllowed || !accessibilityAllowed
    }
}

/// The macOS permissions Orbit Agent needs to manage apps, as the agent itself observed them.
public struct AppPermissions: Codable, Sendable, Equatable {
    /// What a permission row shows.
    public enum Access: Sendable, Equatable {
        case allowed, denied
        /// Orbit Agent has no evidence either way.
        case notChecked
        /// Orbit Agent does not report this permission.
        case unavailable
    }

    public enum Permission: String, Sendable {
        case appManagement = "app_management"
        case automation
    }

    private let appManagement: String?
    private let automation: String?

    enum CodingKeys: String, CodingKey {
        case appManagement = "app_management"
        case automation
    }

    public func access(_ permission: Permission) -> Access {
        switch permission == .appManagement ? appManagement : automation {
        case nil: .unavailable
        case "allowed": .allowed
        case "denied": .denied
        // Also a state that only a newer agent knows.
        default: .notChecked
        }
    }
}

public struct AgentStatus: Codable, Sendable, Equatable {
    public let enrolled: Bool
    public let online: Bool
    public let node: String
    public let ip: String?
    public let version: String
    public let os: String
    public let arch: String
    public let osVersion: String?
    public let metrics: HostMetrics?
    public let autoMaintain: Bool
    public let networks: [NetworkProfile]
    public let activity: [ActivityEntry]
    public let remoteControl: RemoteControlStatus?
    /// `nil` from an agent older than the App management settings.
    public let appPermissions: AppPermissions?

    enum CodingKeys: String, CodingKey {
        case enrolled, online, node, ip, version, os, arch, metrics, networks, activity
        case osVersion = "os_version"
        case autoMaintain = "auto_maintain"
        case remoteControl = "remote_control"
        case appPermissions = "app_permissions"
    }
}

public struct ToolItem: Codable, Sendable, Equatable, Identifiable {
    public var id: String { "\(kind):\(package ?? name)" }
    public let name: String
    public let kind: String
    public let package: String?
    public let current: String
    public let latest: String
    public let outdated: Bool
    public let needsQuit: Bool
    /// The Hub's Tool status and failed operation, on apps Orbit installed itself. An older agent sends neither.
    public let status: String?
    public let failedOperation: String?

    /// Orbit delivered this app and updates it itself, so the app offers no update for it.
    public var isOrbitPackage: Bool { kind == "orbit" }

    /// What failed last on an Orbit app, or nil.
    public var failure: String? {
        guard isOrbitPackage, status == "failed" else { return nil }
        return failedOperation == "update" ? "Update failed" : "Install failed"
    }

    /// The installed version. A full commit SHA is shortened.
    public var displayVersion: String {
        let isCommit = current.utf8.count == 40 && current.allSatisfy(\.isHexDigit)
        return isCommit ? String(current.prefix(7)) : current
    }

    /// The second line of an installed row: manager, version and, on an Orbit app, what is going on with it.
    public var installedDetail: String {
        guard isOrbitPackage else { return "\(kindLabel) · \(current)" }
        let state: String? = switch status {
        case "failed": failure
        case "pending": "Waiting to install"
        case "installing": "Installing…"
        case "updating": "Updating…"
        default: nil
        }
        return [kindLabel, displayVersion, state ?? ""].filter { !$0.isEmpty }.joined(separator: " · ")
    }

    public var upgradeTarget: String {
        switch kind {
        case "orbit": "orbit:\(package ?? name)"
        case "mas": "mas:\(package ?? name)"
        case "cask": "brew-cask:\(package ?? name)"
        case "composer": "composer:\(package ?? name)"
        case "bun": "bun:\(package ?? name)"
        case "vp": "vp:\(package ?? name)"
        case "uv": "uv:\(package ?? name)"
        case "cargo": "cargo:\(package ?? name)"
        case "pnpm": "pnpm:\(package ?? name)"
        case "npm": "npm:\(package ?? name)"
        default: "brew:\(package ?? name)"
        }
    }

    public var kindLabel: String {
        switch kind {
        case "orbit": "Orbit"
        case "mas": "App Store"
        case "cask": "App"
        case "composer": "Composer"
        case "bun": "Bun"
        case "vp": "Vite+"
        case "uv": "uv"
        case "cargo": "Cargo"
        case "pnpm": "pnpm"
        case "npm": "npm"
        default: "Formula"
        }
    }

    enum CodingKeys: String, CodingKey {
        case name, kind, package, current, latest, outdated, status
        case needsQuit = "needs_quit"
        case failedOperation = "failed_operation"
    }
}

public struct ProcessItem: Codable, Sendable, Equatable, Identifiable {
    public var id: String { label }
    public let label: String
    public let name: String
    public let scope: String
    public let status: String
    public let pid: UInt32?
}

public struct ScanResult: Codable, Sendable, Equatable {
    public let tools: [ToolItem]
    public let processes: [ProcessItem]
    public let updatesCheckedAt: String?

    enum CodingKeys: String, CodingKey {
        case tools, processes
        case updatesCheckedAt = "updates_checked_at"
    }
}

public struct AgentSnapshot: Codable, Sendable, Equatable {
    public let status: AgentStatus
    public let tools: [ToolItem]
    public let processes: [ProcessItem]
    public let updatesCheckedAt: String?

    enum CodingKeys: String, CodingKey {
        case status, tools, processes
        case updatesCheckedAt = "updates_checked_at"
    }
}

public struct WhoAmIData: Codable, Sendable, Equatable {
    /// The node's identity, which the agent stores. A Hub from before identities answers none.
    public var id: String? = nil
    public let node: String
    public let ip: String
    public var natsUrl: String? = nil
    public let subjectPrefix: String
    /// The Hub's HTTP origin. A Hub that has none configured answers none.
    public var hubUrl: String? = nil
    /// The Hub's ed25519 public key, which the agent pins. A Hub from before the key answers none.
    public var hubPublicKey: String? = nil

    enum CodingKeys: String, CodingKey {
        case id, node, ip
        case natsUrl = "nats_url"
        case subjectPrefix = "subject_prefix"
        case hubUrl = "hub_url"
        case hubPublicKey = "hub_public_key"
    }
}

/// The node's one private key, under either name or both.
public struct SelfEnrollCredentials: Codable, Sendable, Equatable {
    public var natsSeed: String? = nil
    public var nodeSeed: String? = nil

    enum CodingKeys: String, CodingKey {
        case natsSeed = "nats_seed"
        case nodeSeed = "node_seed"
    }
}

/// An enrollment the agent can use. Decoding refuses any other, and no refusal repeats a value from the answer.
public struct SelfEnrollEnvelope: Codable, Sendable, Equatable {
    public let data: WhoAmIData
    public let credentials: SelfEnrollCredentials

    public init(from decoder: Decoder) throws {
        let answer = try decoder.container(keyedBy: CodingKeys.self)
        data = try answer.decode(WhoAmIData.self, forKey: .data)
        credentials = try answer.decodeIfPresent(SelfEnrollCredentials.self, forKey: .credentials) ?? .init()
        if let problem { throw AgentClientError.hubRequest(problem) }
    }

    /// The agent's own rule (`HubAccess` in `crates/agent/src/macos/ipc.rs`), told before anything reaches the agent.
    private var problem: String? {
        func missing(_ text: String?) -> Bool { text?.isEmpty ?? true }
        let (natsSeed, nodeSeed) = (credentials.natsSeed, credentials.nodeSeed)
        if missing(natsSeed), missing(nodeSeed) { return "The Hub's enrollment answer has no node key." }
        if let natsSeed, let nodeSeed, natsSeed != nodeSeed {
            return "The Hub's enrollment answer has two different node keys."
        }
        if let url = data.hubUrl, !HubOrigin.isValid(url) {
            return "The Hub's enrollment answer has an invalid Hub address."
        }
        if missing(data.natsUrl) || missing(natsSeed) {
            if missing(data.hubUrl) { return "The Hub's enrollment answer has no Hub address." }
            if missing(data.hubPublicKey) { return "The Hub's enrollment answer has no Hub public key." }
            if missing(nodeSeed) { return "The Hub's enrollment answer has no node key." }
        }
        return nil
    }
}

public struct ApiEnvelope<T: Codable & Sendable>: Codable, Sendable {
    public let data: T
}

public struct IpcEnvelope<T: Codable & Sendable>: Codable, Sendable {
    public let ok: Bool
    public let data: T?
    public let error: String?
}

public struct IpcEventEnvelope<T: Codable & Sendable>: Codable, Sendable {
    public let ok: Bool
    public let event: String?
    public let data: T?
    public let error: String?
}

// MARK: - Hub tools

public struct ToolPackage: Codable, Hashable, Sendable {
    public let manager: String
    public let package: String

    public init(manager: String, package: String) {
        self.manager = manager
        self.package = package
    }
}

public struct ToolSearchOption: Codable, Sendable, Identifiable {
    public enum State: String, Codable, Sendable {
        case available, unmanaged, managed
    }

    public let manager: String
    public let package: String
    public let name: String
    public let version: String?
    public let activeOnNode: Bool
    public let state: State
    public let toolID: Int?
    public let warnings: [String]
    public var id: ToolPackage { ToolPackage(manager: manager, package: package) }

    enum CodingKeys: String, CodingKey {
        case manager, package, name, version, state, warnings
        case activeOnNode = "active_on_node"
        case toolID = "tool_id"
    }
}

public struct ToolSearchGroup: Codable, Sendable {
    public let name: String
    public let recommended: ToolPackage?
    public let options: [ToolSearchOption]
}

public struct ToolSearchResults: Codable, Sendable {
    public struct Warning: Codable, Sendable {
        public let manager: String
        public let message: String
    }

    public let groups: [ToolSearchGroup]
    public let warnings: [Warning]
}

/// Search reports ownership of a record. The tool list reports its lifecycle.
public struct ManagedTool: Codable, Sendable, Identifiable {
    public enum Status: String, Codable, Sendable {
        case pending, installing, installed, updating, removing, failed
    }

    public let id: Int
    public let manager: String
    public let package: String
    public let status: Status
    public let failedOperation: String?
    public let owned: Bool

    enum CodingKeys: String, CodingKey {
        case id, manager, package, status, owned
        case failedOperation = "failed_operation"
    }
}

public struct ToolManager: Codable, Sendable {
    public let manager: String
    public let state: String
    public let writes: Bool
    public var canInstall: Bool { state == "active" && writes }
}

public enum ToolPreferenceScope: Sendable {
    case mac, fleet
}

public struct ToolPreferences: Codable, Sendable, Equatable {
    public enum Source: String, Codable, Sendable {
        case `default`, fleet, node
    }

    public let source: Source
    public let priority: [String]
    public let muted: [String]

    /// The Hub appends omitted managers in platform order when ranking search results.
    public var rankedManagers: [String] {
        let defaults = ["orbit", "brew-cask", "brew", "vp", "bun", "uv", "cargo", "mas", "npm", "pnpm", "composer"]
        return priority + defaults.filter { !priority.contains($0) }
    }
}

public struct ToolOperation: Codable, Sendable {
    public enum Status: String, Codable, Sendable {
        case queued, running, succeeded, failed, cancelled
    }

    public let id: UUID
    public let status: Status
    public let pollAfterSeconds: Int?
    let errorCode: String?

    enum CodingKeys: String, CodingKey {
        case id, status
        case pollAfterSeconds = "poll_after_seconds"
        case errorCode = "error_code"
    }
}
