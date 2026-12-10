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
    private var pollTask: Task<Void, Never>?
    private var hasScannedOnline = false
    private var lastScannedGeneration: Int?
    private var lastScanAt: Date?
    private var isScanning = false
    private static let backgroundScanInterval: TimeInterval = 15 * 60

    init(client: AgentClient = AgentClient()) {
        self.client = client
        startPolling()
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

    func startPolling() {
        guard pollTask == nil else { return }
        pollTask = Task { [weak self] in
            while !Task.isCancelled {
                await self?.refresh()
                try? await Task.sleep(for: .seconds(3))
            }
        }
    }

    func refresh() async {
        do {
            let s = try await Task.detached { [client] in try client.status() }.value
            status = s
            if s.enrolled {
                hasBeenEnrolled = true
            }
            lastError = nil
            if s.online {
                let generationChanged = s.toolsGeneration != nil && s.toolsGeneration != lastScannedGeneration
                let stale = lastScanAt.map { Date().timeIntervalSince($0) >= Self.backgroundScanInterval } ?? true
                if !hasScannedOnline || generationChanged || stale {
                    hasScannedOnline = true
                    await scanTools()
                }
            } else {
                hasScannedOnline = false
                lastScannedGeneration = nil
                lastScanAt = nil
            }
        } catch {
            status = nil
            hasScannedOnline = false
            lastScannedGeneration = nil
            lastScanAt = nil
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
        guard !isScanning else { return }
        isScanning = true
        let generationAtStart = status?.toolsGeneration
        defer { isScanning = false }
        do {
            let scan = try await Task.detached { [client] in try client.scanTools(manual: manual) }.value
            tools = scan.tools
            processes = scan.processes
            lastScanAt = Date()
            if let generationAtStart {
                lastScannedGeneration = generationAtStart
            }
        } catch {
            lastError = error.localizedDescription
        }
    }

    func scanToolsIfStale(maxAge: TimeInterval = 30) async {
        guard isOnline else { return }
        if let lastScanAt, Date().timeIntervalSince(lastScanAt) < maxAge {
            return
        }
        await scanTools()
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

    func enrollAndStartDaemon() async throws {
        // 1. Self-enroll with Gateway over WireGuard IP to obtain this Mac's per-node NATS nkey seed.
        let enrolled = try await client.selfEnroll()
        whoami = enrolled.data

        // 2. Register LaunchDaemon via SMAppService (native macOS approval).
        let service = SMAppService.daemon(plistName: daemonPlistName)
        try? service.register()

        // 3. Hand config + one-time NATS seed to orbit-agent over local IPC (written mode 0600).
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
