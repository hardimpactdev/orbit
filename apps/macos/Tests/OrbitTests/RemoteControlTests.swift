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

        try RemoteControlSwitch(enabled: true).write(to: url)
        #expect(try mode(directory) == 0o700)
        #expect(try mode(url) == 0o600)
        let original = try FileHandle(forReadingFrom: url)
        defer { try? original.close() }
        try RemoteControlSwitch(enabled: false).write(to: url)
        #expect(try !RemoteControlSwitch.read(from: url).enabled)
        #expect(try mode(url) == 0o600)
        let bytes = try #require(try original.readToEnd())
        #expect(try JSONDecoder().decode(RemoteControlSwitch.self, from: bytes).enabled)
        #expect(try files.contentsOfDirectory(atPath: directory.path) == ["config.json"])
    }

    @Test func switchMovesFromScreenJSONWithoutReplacingAnything() throws {
        let files = FileManager.default
        let directory = files.temporaryDirectory.appending(path: UUID().uuidString)
        defer { try? files.removeItem(at: directory) }
        try files.createDirectory(at: directory, withIntermediateDirectories: true)
        let old = directory.appending(path: "screen.json")
        let url = directory.appending(path: "config.json")
        let trust = ["hub.pub", "instance.json", "node.json"]
        for name in trust {
            try Data(name.utf8).write(to: directory.appending(path: name))
        }
        #expect(throws: (any Error).self) { try RemoteControlSwitch.read(from: url) }

        let saved = Data(#"{"enabled":false}"#.utf8)
        try saved.write(to: old)
        #expect(try !RemoteControlSwitch.read(from: url).enabled)
        #expect(try Data(contentsOf: url) == saved)
        #expect(try files.attributesOfItem(atPath: url.path)[.posixPermissions] as? Int == 0o600)
        #expect(!files.fileExists(atPath: old.path))

        // config.json wins over a screen.json that turns up later.
        try Data(#"{"enabled":true}"#.utf8).write(to: old)
        #expect(try !RemoteControlSwitch.read(from: url).enabled)

        // Saving with only the old file present leaves the new state alone in config.json.
        try files.removeItem(at: url)
        try RemoteControlSwitch(enabled: false).write(to: url)
        #expect(try !RemoteControlSwitch.read(from: url).enabled)
        #expect(!files.fileExists(atPath: old.path))
        for name in trust {
            #expect(try Data(contentsOf: directory.appending(path: name)) == Data(name.utf8))
        }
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
