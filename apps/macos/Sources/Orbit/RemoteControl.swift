import AppKit
import Darwin
import OrbitCore

/// The host's Remote Control switch, in the file the installed service reads.
struct RemoteControlSwitch: Codable {
    let enabled: Bool

    private struct LaunchAgent: Decodable {
        let environment: [String: String]?

        enum CodingKeys: String, CodingKey { case environment = "EnvironmentVariables" }
    }

    private static func standardFile(in home: URL) -> URL {
        home.appending(path: ".orbit/remote-control/config.json")
    }

    /// The `config.json` the service's LaunchAgent names, or the standard one. An unreadable LaunchAgent is an
    /// error: a switch saved to a file the service does not read would show the wrong state.
    static func file(in home: URL = .homeDirectory) throws -> URL {
        let agent = home.appending(path: "Library/LaunchAgents/dev.hardimpact.orbit.remote-control.plist")
        let data: Data
        do {
            data = try Data(contentsOf: agent)
        } catch CocoaError.fileReadNoSuchFile {
            return standardFile(in: home)
        }
        let environment = try PropertyListDecoder().decode(LaunchAgent.self, from: data).environment
        guard let path = environment?["ORBIT_REMOTE_CONTROL_CONFIG_PATH"], !path.isEmpty else {
            return standardFile(in: home)
        }
        guard path.hasPrefix("/") else { throw CocoaError(.fileReadInvalidFileName) }
        return URL(filePath: path)
    }

    static func read(in home: URL = .homeDirectory) throws -> Self {
        let url = try file(in: home)
        if url == standardFile(in: home) { try migrate(to: url) }
        return try JSONDecoder().decode(Self.self, from: Data(contentsOf: url))
    }

    /// Moves the switch an earlier version kept in `screen.json` to a missing `config.json`, in one step
    /// that never replaces a file the Remote Control service or its installer made first.
    private static func migrate(to url: URL) throws {
        let old = url.deletingLastPathComponent().appending(path: "screen.json")
        guard renamex_np(old.path, url.path, UInt32(RENAME_EXCL)) != 0 else {
            try FileManager.default.setAttributes([.posixPermissions: 0o600], ofItemAtPath: url.path)
            return
        }
        guard errno == ENOENT || errno == EEXIST else {
            throw POSIXError(POSIXErrorCode(rawValue: errno) ?? .EIO)
        }
    }

    func write(in home: URL = .homeDirectory) throws {
        let url = try Self.file(in: home)
        let directory = url.deletingLastPathComponent()
        let files = FileManager.default
        let privateMode: [FileAttributeKey: Any] = [.posixPermissions: 0o700]
        try files.createDirectory(at: directory, withIntermediateDirectories: true, attributes: privateMode)
        // Only the standard folder is Orbit's own. A folder someone chose keeps its mode.
        if url == Self.standardFile(in: home) {
            try files.setAttributes(privateMode, ofItemAtPath: directory.path)
            try Self.migrate(to: url)
        }

        // Publish only after the complete file has its final permissions.
        let temporary = directory.appending(path: ".config-\(UUID().uuidString)")
        defer { try? files.removeItem(at: temporary) }
        try JSONEncoder().encode(self).write(to: temporary, options: .withoutOverwriting)
        try files.setAttributes([.posixPermissions: 0o600], ofItemAtPath: temporary.path)
        guard rename(temporary.path, url.path) == 0 else {
            throw POSIXError(POSIXErrorCode(rawValue: errno) ?? .EIO)
        }
    }
}

@MainActor
enum RemoteControlHelper {
    static func requestPermissions(
        open: (URL, NSWorkspace.OpenConfiguration) async throws -> Void = { url, configuration in
            _ = try await NSWorkspace.shared.openApplication(at: url, configuration: configuration)
        }
    ) async throws {
        // LaunchServices gives the helper bundle its own TCC identity.
        let helper = URL(
            fileURLWithPath:
                "/Applications/Orbit Remote Control.app/Contents/Helpers/Orbit Remote Control Helper.app")
        let configuration = NSWorkspace.OpenConfiguration()
        configuration.createsNewApplicationInstance = true
        configuration.arguments = ["--request-permissions"]
        try await open(helper, configuration)
    }

    static func refreshPermissions(for remote: RemoteControlStatus?) throws {
        guard remote?.shouldKickstartHelper == true else { return }
        let launchctl = Process()
        launchctl.executableURL = URL(fileURLWithPath: "/bin/launchctl")
        launchctl.arguments = ["kickstart", "-k", "gui/\(getuid())/dev.hardimpact.orbit.remote-control.helper"]
        launchctl.standardOutput = FileHandle.nullDevice
        launchctl.standardError = FileHandle.nullDevice
        try launchctl.run()
    }
}
