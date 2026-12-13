import AppKit
import Foundation
import Observation
import OrbitCore
import ServiceManagement
import UniformTypeIdentifiers

@Observable
@MainActor
final class OrbitState {
    var status: AgentStatus?
    var tools: [ToolItem] = []
    var processes: [ProcessItem] = []
    var updatesCheckedAt: String?
    var whoami: WhoAmIData?
    var gatewayReachable: Bool?
    var checkError: String?
    var lastError: String?
    var isUpdating = false
    var updatingTools: Set<String> = []
    var busyProcesses: Set<String> = []
    var connectingNetworkId: String?
    var hasBeenEnrolled = false
    var showingOnboardingDone = false

    let client: AgentClient
    let daemonPlistName = "dev.hardimpact.orbit-agent.plist"
    private var syncTask: Task<Void, Never>?

    init(client: AgentClient = AgentClient()) {
        self.client = client
        startSync()
    }

    var daemonRunning: Bool { status != nil }
    var isOnline: Bool { status?.online ?? false }
    var isEnrolled: Bool { status?.enrolled ?? false }
    var showFlyout: Bool { (isEnrolled || hasBeenEnrolled) && !showingOnboardingDone }
    var autoMaintain: Bool { status?.autoMaintain ?? true }
    var outdatedTools: [ToolItem] { tools.filter(\.outdated) }
    var installedTools: [ToolItem] { tools.filter { !$0.outdated } }
    var activeNetwork: NetworkProfile? { status?.networks.first(where: \.active) }

    var menuBarBadge: OrbitMenuBarImage.Badge {
        if isUpdating { return .updating }
        if !daemonRunning || !isOnline { return .warning }
        return .none
    }

    var macOSVersionString: String {
        let v = ProcessInfo.processInfo.operatingSystemVersion
        return "\(v.majorVersion).\(v.minorVersion)" + (v.patchVersion > 0 ? ".\(v.patchVersion)" : "")
    }

    /// Maintains one persistent push subscription to `orbit-agent` over local IPC, reconnecting
    /// automatically if the daemon restarts. Works identically online and offline.
    func startSync() {
        guard syncTask == nil else { return }
        syncTask = Task { [weak self] in
            while !Task.isCancelled {
                guard let self else { return }
                do {
                    for try await snap in self.client.subscribeSnapshots() {
                        self.apply(snap)
                    }
                    // Stream ended cleanly (daemon stopped/restarting); reconnect shortly.
                    self.status = nil
                } catch {
                    self.status = nil
                    self.lastError = error.localizedDescription
                }
                try? await Task.sleep(for: .seconds(2))
            }
        }
    }

    private func apply(_ snap: AgentSnapshot) {
        status = snap.status
        tools = snap.tools
        processes = snap.processes
        updatesCheckedAt = snap.updatesCheckedAt
        if snap.status.enrolled {
            hasBeenEnrolled = true
        }
        lastError = nil
    }

    func refresh() async {
        do {
            let s = try await Task.detached { [client] in try client.status() }.value
            status = s
            if s.enrolled {
                hasBeenEnrolled = true
            }
            lastError = nil
        } catch {
            status = nil
            lastError = error.localizedDescription
        }
    }

    func checkGateway() async {
        do {
            whoami = try await client.whoami()
            gatewayReachable = true
            checkError = nil
        } catch AgentClientError.endpointUnavailable {
            whoami = nil
            gatewayReachable = true
            checkError = "Gateway doesn't support /nodes/whoami yet"
        } catch AgentClientError.unrecognizedIP(let msg) {
            whoami = nil
            gatewayReachable = true
            if let ip = status?.ip {
                checkError = "No node matches \(ip)"
            } else {
                checkError = msg ?? "This Mac is not registered yet"
            }
        } catch {
            whoami = nil
            gatewayReachable = false
            checkError = error.localizedDescription
        }
    }

    func scanTools(manual: Bool = false) async {
        do {
            let scan = try await Task.detached { [client] in try client.scanTools(manual: manual) }.value
            tools = scan.tools
            processes = scan.processes
            updatesCheckedAt = scan.updatesCheckedAt
        } catch {
            lastError = error.localizedDescription
        }
    }

    func connectNetwork(_ net: NetworkProfile) async {
        connectingNetworkId = net.id
        defer { connectingNetworkId = nil }
        do {
            try await Task.detached { [client] in try client.connectNetwork(id: net.id) }.value
            await refresh()
        } catch {
            lastError = error.localizedDescription
        }
    }

    func disconnectNetwork() async {
        do {
            try await Task.detached { [client] in try client.disconnectNetwork() }.value
            await refresh()
        } catch {
            lastError = error.localizedDescription
        }
    }

    func importAndConnectNetwork(id: String, name: String, config: String) async throws {
        connectingNetworkId = id
        defer { connectingNetworkId = nil }
        try await Task.detached { [client] in
            try client.importNetwork(id: id, name: name, config: config)
            try client.connectNetwork(id: id)
        }.value
        await refresh()
    }

    func setAutoMaintain(_ enabled: Bool) async {
        do {
            try await Task.detached { [client] in try client.setAutoMaintain(enabled) }.value
            await refresh()
        } catch {
            lastError = error.localizedDescription
        }
    }

    func upgrade(names: [String] = []) async {
        let targets = names.isEmpty ? outdatedTools.map(\.upgradeTarget) : names
        isUpdating = true
        updatingTools.formUnion(targets)
        defer {
            isUpdating = false
            updatingTools.subtract(targets)
        }
        do {
            try await Task.detached { [client] in try client.upgradeTools(names: names) }.value
            await scanTools()
        } catch {
            lastError = error.localizedDescription
        }
    }

    func controlProcess(_ proc: ProcessItem, action: String) async {
        busyProcesses.insert(proc.label)
        defer { busyProcesses.remove(proc.label) }
        do {
            try await Task.detached { [client] in
                try client.controlProcess(label: proc.label, action: action)
            }.value
            await scanTools()
        } catch {
            lastError = error.localizedDescription
        }
    }

    /// Paths that show an externally managed `orbit-agent` (the `/opt/orbit-agent` install).
    static let externalDaemonPaths = [
        "/opt/orbit-agent/current/bin/orbit-agent",
        "/Library/LaunchDaemons/dev.hardimpact.orbit-agent.plist",
    ]

    static func externalDaemonInstalled(
        fileExists: (String) -> Bool = { FileManager.default.fileExists(atPath: $0) }
    ) -> Bool {
        externalDaemonPaths.contains(where: fileExists)
    }

    /// Returns the daemon status without ever registering a competing `SMAppService` daemon.
    /// A live socket wins. An external install is only waited on. Otherwise the bundled daemon
    /// is registered (fresh installs), and its socket may appear after registration returns.
    func readyDaemon() async throws -> AgentStatus {
        let service = SMAppService.daemon(plistName: daemonPlistName)
        return try await Self.readyDaemon(
            status: { [client] in try await Task.detached { try client.status() }.value },
            externalInstalled: { Self.externalDaemonInstalled() },
            approveBundledDaemon: {
                try Self.requireDaemonApproval(
                    status: { service.status },
                    register: { try service.register() },
                    openSettings: { SMAppService.openSystemSettingsLoginItems() }
                )
            }
        )
    }

    static func readyDaemon(
        status: () async throws -> AgentStatus,
        externalInstalled: () -> Bool,
        approveBundledDaemon: () throws -> Void,
        timeout: Duration = .seconds(5),
        pollInterval: Duration = .milliseconds(200)
    ) async throws -> AgentStatus {
        // Probe first: an answering socket needs no SMAppService at all.
        do {
            return try await status()
        } catch AgentClientError.socketUnavailable {}

        let external = externalInstalled()
        if !external {
            try approveBundledDaemon()
        }

        // The daemon may still be starting or restarting. Retry only connection failures.
        let deadline = ContinuousClock.now + timeout
        while true {
            do {
                return try await status()
            } catch AgentClientError.socketUnavailable where ContinuousClock.now < deadline {
                try await Task.sleep(for: pollInterval)
            } catch AgentClientError.socketUnavailable where external {
                throw AgentClientError.daemonError(
                    "The externally managed dev.hardimpact.orbit-agent daemon is not responding. Check that it is running, then try again."
                )
            }
        }
    }

    static func requireDaemonApproval(
        status: () -> SMAppService.Status,
        register: () throws -> Void,
        openSettings: () -> Void
    ) throws {
        if status() == .notRegistered {
            do {
                try register()
            } catch {
                guard [.requiresApproval, .enabled].contains(status()) else { throw error }
            }
        }
        switch status() {
        case .enabled:
            break
        case .requiresApproval:
            openSettings()
            throw AgentClientError.daemonError("Allow Orbit in Login Items, then try again.")
        default:
            throw AgentClientError.daemonError("Orbit's background service is unavailable. Check that Orbit is installed in Applications.")
        }
    }

    func enrollAndStartDaemon() async throws {
        let daemon = try await readyDaemon()
        if daemon.enrolled {
            status = daemon
            hasBeenEnrolled = true
            showingOnboardingDone = true
            return
        }
        let enrolled = try await client.selfEnroll()
        whoami = enrolled.data

        let user = NSUserName()
        try await Task.detached { [client] in
            try client.enroll(who: enrolled.data, natsSeed: enrolled.credentials.natsSeed, primaryUser: user)
        }.value
        showingOnboardingDone = true
        await refresh()
    }

    func pickWireGuardConfigFile() -> (filename: String, content: String)? {
        let panel = NSOpenPanel()
        panel.title = "Import WireGuard Configuration"
        panel.allowedContentTypes = [UTType(filenameExtension: "conf") ?? .plainText]
        panel.allowsMultipleSelection = false
        guard panel.runModal() == .OK, let url = panel.url,
              let content = try? String(contentsOf: url, encoding: .utf8)
        else { return nil }
        return (url.lastPathComponent, content)
    }
}
