import AppKit
import Darwin
import OrbitCore

struct RemoteControlSwitch: Codable {
    let enabled: Bool

    static var file: URL {
        URL.homeDirectory.appending(path: ".orbit/remote-control/config.json")
    }

    static func read(from url: URL = file) throws -> Self {
        try migrate(to: url)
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

    func write(to url: URL = file) throws {
        let directory = url.deletingLastPathComponent()
        let files = FileManager.default
        let privateMode: [FileAttributeKey: Any] = [.posixPermissions: 0o700]
        try files.createDirectory(at: directory, withIntermediateDirectories: true, attributes: privateMode)
        try files.setAttributes(privateMode, ofItemAtPath: directory.path)
        try Self.migrate(to: url)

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
