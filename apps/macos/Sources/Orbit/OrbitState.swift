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
    private(set) var upgradeError: String?
    var isUpdating = false
    var updatingTools: Set<String> = []
    var busyProcesses: Set<String> = []
    var connectingNetworkId: String?
    var hasBeenEnrolled = false
    var showingOnboardingDone = false

    let installer: ToolInstaller
    let client: AgentClient
    nonisolated static let daemonPlistName = "dev.hardimpact.orbit-agent.plist"
    let daemonEffects: DaemonEffects
    private var syncTask: Task<Void, Never>?

    init(client: AgentClient = AgentClient(), daemonEffects: DaemonEffects? = nil, sync: Bool = true) {
        self.client = client
        installer = ToolInstaller(hub: client)
        self.daemonEffects = daemonEffects ?? .system(client: client, plistName: Self.daemonPlistName)
        if sync { startSync() }
    }

    var daemonRunning: Bool { status != nil }
    var isOnline: Bool { status?.online ?? false }
    var isEnrolled: Bool { status?.enrolled ?? false }
    var showFlyout: Bool { (isEnrolled || hasBeenEnrolled) && !showingOnboardingDone }
    var autoMaintain: Bool { status?.autoMaintain ?? true }
    /// The tools this app can update. Orbit updates its own apps, so they always stay in `installedTools`.
    var outdatedTools: [ToolItem] { tools.filter { $0.outdated && !$0.isOrbitApp } }
    var installedTools: [ToolItem] { tools.filter { !$0.outdated || $0.isOrbitApp } }
    var activeNetwork: NetworkProfile? { status?.networks.first(where: \.active) }

    var conflictingToolIDs: Set<String> {
        // An Orbit app can share its name with an unrelated package.
        let packages = Dictionary(grouping: tools.filter { !$0.isOrbitApp }) { $0.package ?? $0.name }
        let conflicts = packages.values.filter { Set($0.map(\.kind)).count > 1 }
        return Set(conflicts.joined().map(\.id))
    }

    var viewer: String? { status?.remoteControl?.viewer }

    var menuBarBadge: OrbitMenuBarImage.Badge {
        if viewer != nil { return .viewing }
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

    func apply(_ snap: AgentSnapshot) {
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
            let s = try await daemonEffects.status()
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
            checkError = "The Hub doesn't support /nodes/whoami yet"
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

    func dismissUpgradeError() {
        upgradeError = nil
    }

    func upgrade(names: [String] = []) async {
        await performUpgrade(names: names) {
            try await Task.detached { [client] in try client.upgradeTools(names: names) }.value
        }
    }

    func performUpgrade(names: [String], operation: () async throws -> Void) async {
        let targets = names.isEmpty ? outdatedTools.map(\.upgradeTarget) : names
        upgradeError = nil
        isUpdating = true
        updatingTools.formUnion(targets)
        defer {
            isUpdating = false
            updatingTools.subtract(targets)
        }
        do {
            try await operation()
            await scanTools()
        } catch {
            upgradeError = error.localizedDescription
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
    nonisolated static let externalDaemonPaths = [
        "/opt/orbit-agent/current/bin/orbit-agent",
        "/Library/LaunchDaemons/dev.hardimpact.orbit-agent.plist",
    ]

    nonisolated static func externalDaemonInstalled(
        fileExists: (String) -> Bool = { FileManager.default.fileExists(atPath: $0) }
    ) -> Bool {
        externalDaemonPaths.contains(where: fileExists)
    }

    /// Returns the daemon status without ever registering a competing `SMAppService` daemon.
    /// A live socket wins for every build. A managed install is only waited on. Otherwise only the
    /// canonical installed Orbit.app with a verified Developer ID signed `orbit-agent` may register
    /// its bundled daemon; any other copy waits and then refuses without touching Service Management.
    func readyDaemon() async throws -> AgentStatus {
        let effects = daemonEffects
        return try await Self.readyDaemon(
            status: { try await effects.status() },
            externalInstalled: { effects.externalInstalled() },
            registrationEligibility: {
                await RegistrationEligibility.evaluate(
                    effects.bundle(),
                    verifyBundledAgent: effects.verifyBundledAgent
                )
            },
            approveBundledDaemon: {
                try Self.requireDaemonApproval(
                    status: { effects.serviceStatus() },
                    register: { try effects.register() },
                    openSettings: { effects.openSettings() }
                )
            },
            timeout: effects.timeout,
            pollInterval: effects.pollInterval
        )
    }

    static func readyDaemon(
        status: () async throws -> AgentStatus,
        externalInstalled: () -> Bool,
        registrationEligibility: () async -> RegistrationEligibility,
        approveBundledDaemon: () throws -> Void,
        timeout: Duration = .seconds(5),
        pollInterval: Duration = .milliseconds(200)
    ) async throws -> AgentStatus {
        // Probe first: an answering socket needs no SMAppService at all, whoever started it.
        do {
            return try await status()
        } catch AgentClientError.socketUnavailable {}

        let external = externalInstalled()
        // Eligibility is decided only when registration is otherwise on the table. It never
        // claims ownership of an existing daemon; it only says whether this copy may register.
        let refusal: String?
        if external {
            refusal = nil
        } else {
            refusal = await registrationEligibility().refusal
        }
        if !external, refusal == nil {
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
                    "The externally managed Orbit Agent (dev.hardimpact.orbit-agent) is not responding. Check that it is running, then try again."
                )
            } catch AgentClientError.socketUnavailable where refusal != nil {
                throw AgentClientError.daemonError(refusal ?? "")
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

    /// Save and Connect: bring up the daemon under the shared registration policy, then import
    /// and connect the WireGuard profile through it.
    func saveAndConnect(id: String, name: String, config: String) async throws {
        _ = try await readyDaemon()
        try await importAndConnectNetwork(id: id, name: name, config: config)
    }

    /// Allow: bring up the daemon under the shared registration policy, then enroll if needed.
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
