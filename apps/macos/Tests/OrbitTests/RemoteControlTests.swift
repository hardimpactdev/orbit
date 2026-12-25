import AppKit
import OrbitCore
import Testing

@testable import Orbit

@MainActor
@Suite struct RemoteControlTests {
    @Test func viewingBadgeTakesPriorityAndClearsOnLinkLoss() throws {
        let state = OrbitState(sync: false)
        let json = """
            {"enrolled":true,"online":false,"node":"host","version":"1","os":"macos","arch":"arm64",
            "auto_maintain":true,"networks":[],"activity":[],"remote_control":{
            "opted_in":true,"enabled":true,"status":"ready","viewer":"guest","permissions":null}}
            """
        state.status = try JSONDecoder().decode(AgentStatus.self, from: Data(json.utf8))
        #expect(state.viewer == "guest")
        #expect(state.menuBarBadge == .viewing)
        state.isUpdating = true
        #expect(state.menuBarBadge == .viewing)
        state.status = nil
        #expect(state.viewer == nil)
        #expect(state.menuBarBadge == .updating)
        state.isUpdating = false
        #expect(state.menuBarBadge == .warning)
    }

    @Test func switchPublishesPrivateAtomicReplacements() throws {
        let files = FileManager.default
        let home = files.temporaryDirectory.appending(path: UUID().uuidString)
        defer { try? files.removeItem(at: home) }
        let directory = home.appending(path: ".orbit/remote-control")
        let url = directory.appending(path: "config.json")
        func mode(_ path: URL) throws -> Int? {
            try files.attributesOfItem(atPath: path.path)[.posixPermissions] as? Int
        }

        try RemoteControlSwitch(enabled: true).write(in: home)
        #expect(try mode(directory) == 0o700)
        #expect(try mode(url) == 0o600)
        let original = try FileHandle(forReadingFrom: url)
        defer { try? original.close() }
        try RemoteControlSwitch(enabled: false).write(in: home)
        #expect(try !RemoteControlSwitch.read(in: home).enabled)
        #expect(try mode(url) == 0o600)
        let bytes = try #require(try original.readToEnd())
        #expect(try JSONDecoder().decode(RemoteControlSwitch.self, from: bytes).enabled)
        #expect(try files.contentsOfDirectory(atPath: directory.path) == ["config.json"])
    }

    @Test func switchMovesFromScreenJSONWithoutReplacingAnything() throws {
        let files = FileManager.default
        let home = files.temporaryDirectory.appending(path: UUID().uuidString)
        defer { try? files.removeItem(at: home) }
        let directory = home.appending(path: ".orbit/remote-control")
        try files.createDirectory(at: directory, withIntermediateDirectories: true)
        let old = directory.appending(path: "screen.json")
        let url = directory.appending(path: "config.json")
        let trust = ["hub.pub", "instance.json", "node.json"]
        for name in trust {
            try Data(name.utf8).write(to: directory.appending(path: name))
        }
        #expect(throws: (any Error).self) { try RemoteControlSwitch.read(in: home) }

        let saved = Data(#"{"enabled":false}"#.utf8)
        try saved.write(to: old)
        #expect(try !RemoteControlSwitch.read(in: home).enabled)
        #expect(try Data(contentsOf: url) == saved)
        #expect(try files.attributesOfItem(atPath: url.path)[.posixPermissions] as? Int == 0o600)
        #expect(!files.fileExists(atPath: old.path))

        // config.json wins over a screen.json that turns up later.
        try Data(#"{"enabled":true}"#.utf8).write(to: old)
        #expect(try !RemoteControlSwitch.read(in: home).enabled)

        // Saving with only the old file present leaves the new state alone in config.json.
        try files.removeItem(at: url)
        try RemoteControlSwitch(enabled: false).write(in: home)
        #expect(try !RemoteControlSwitch.read(in: home).enabled)
        #expect(!files.fileExists(atPath: old.path))
        for name in trust {
            #expect(try Data(contentsOf: directory.appending(path: name)) == Data(name.utf8))
        }
    }

    /// The service's side is `host_installed_with_a_config_path_obeys_the_switch_saved_there` in
    /// `apps/remote-control/src/server_tests.rs`: it closes the viewer and refuses the next one.
    @Test func switchFollowsTheInstalledServicesConfigPath() throws {
        let files = FileManager.default
        let home = files.temporaryDirectory.appending(path: UUID().uuidString)
        defer { try? files.removeItem(at: home) }
        let agents = home.appending(path: "Library/LaunchAgents")
        let shared = home.appending(path: "shared")
        for directory in [agents, shared] {
            try files.createDirectory(
                at: directory, withIntermediateDirectories: true, attributes: [.posixPermissions: 0o755])
        }
        // The LaunchAgent as `install` writes it, from the template the bundle ships.
        // `scripts/test-ipc.sh` runs a copy of the tests outside the repository and names its root.
        var root = URL(filePath: #filePath)
        for _ in 0..<5 { root.deleteLastPathComponent() }
        if let named = ProcessInfo.processInfo.environment["ORBIT_REPOSITORY_ROOT"] {
            root = URL(filePath: named)
        }
        let name = "dev.hardimpact.orbit.remote-control.plist"
        let template = try String(
            contentsOf: root.appending(path: "apps/remote-control/resources/\(name)"), encoding: .utf8)
        func install(configPath: String) throws {
            try template.replacingOccurrences(of: "__CONFIG_PATH__", with: configPath)
                .write(to: agents.appending(path: name), atomically: true, encoding: .utf8)
        }
        let custom = shared.appending(path: "remote.json")
        let standard = home.appending(path: ".orbit/remote-control/config.json")
        try Data(#"{"enabled":true}"#.utf8).write(to: custom)
        // Not an earlier switch of ours: nothing is migrated beside a chosen file.
        try Data(#"{"enabled":false}"#.utf8).write(to: shared.appending(path: "screen.json"))

        try install(configPath: custom.path)
        #expect(try RemoteControlSwitch.read(in: home).enabled)
        try RemoteControlSwitch(enabled: false).write(in: home)
        #expect(try JSONDecoder().decode(RemoteControlSwitch.self, from: Data(contentsOf: custom)).enabled == false)
        #expect(try !RemoteControlSwitch.read(in: home).enabled)
        #expect(!files.fileExists(atPath: standard.path))
        #expect(try files.contentsOfDirectory(atPath: shared.path).sorted() == ["remote.json", "screen.json"])
        #expect(try files.attributesOfItem(atPath: shared.path)[.posixPermissions] as? Int == 0o755)
        #expect(try files.attributesOfItem(atPath: custom.path)[.posixPermissions] as? Int == 0o600)

        // An empty path is the standard file.
        try install(configPath: "")
        #expect(try RemoteControlSwitch.file(in: home) == standard)

        // Which switch the service uses is unknown: neither shown nor saved.
        try Data("<plist>".utf8).write(to: agents.appending(path: name))
        #expect(throws: (any Error).self) { try RemoteControlSwitch.read(in: home) }
        #expect(throws: (any Error).self) { try RemoteControlSwitch(enabled: false).write(in: home) }
    }

    @Test func allowOpensNewHelperBundleThroughLaunchServices() async throws {
        var opened = false
        try await RemoteControlHelper.requestPermissions { url, configuration in
            #expect(
                url.path == "/Applications/Orbit Remote Control.app/Contents/Helpers/Orbit Remote Control Helper.app")
            #expect(configuration.createsNewApplicationInstance)
            #expect(configuration.arguments == ["--request-permissions"])
            opened = true
        }
        #expect(opened)
    }
}
