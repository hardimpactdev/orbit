import Darwin
import Foundation
import OrbitCore
import ServiceManagement

/// What the running Orbit.app knows about its own bundle. These facts decide only whether this
/// copy may offer a fresh daemon registration. None of them proves who owns an existing daemon.
struct AppBundleIdentity: Equatable, Sendable {
    /// The bundle path the app was launched from, as reported by `Bundle.main`.
    var path: String?
    /// `path` with every symlink resolved.
    var resolvedPath: String?
    var bundleIdentifier: String?
    /// Resolved paths of the parts Service Management would use: the app executable, the bundled
    /// `orbit-agent` and its LaunchDaemon plist. `nil` marks a part that could not be resolved.
    var resolvedParts: [String: String?]

    static let canonicalPath = "/Applications/Orbit.app"
    static let canonicalBundleIdentifier = SingleInstanceLock.defaultBundleIdentifier
    static let bundledAgentPart = "Contents/MacOS/orbit-agent"
    static let registeredParts = [
        bundledAgentPart,
        "Contents/Library/LaunchDaemons/\(OrbitState.daemonPlistName)",
    ]

    static func current(bundle: Bundle = .main) -> AppBundleIdentity {
        let url = bundle.bundleURL
        var parts: [String: String?] = [:]
        if let executable = bundle.executableURL {
            parts["Contents/MacOS/\(executable.lastPathComponent)"] = resolve(executable.path)
        }
        for part in registeredParts {
            parts[part] = resolve(url.appendingPathComponent(part).path)
        }
        return AppBundleIdentity(
            path: url.path,
            resolvedPath: resolve(url.path),
            bundleIdentifier: bundle.bundleIdentifier,
            resolvedParts: parts
        )
    }

    private static func resolve(_ path: String) -> String? {
        guard let resolved = Darwin.realpath(path, nil) else { return nil }
        defer { free(resolved) }
        return String(cString: resolved)
    }
}

/// Whether this copy of Orbit.app may register the bundled `dev.hardimpact.orbit-agent` daemon.
enum RegistrationEligibility: Equatable, Sendable {
    case eligible
    case refused(String)

    var refusal: String? {
        if case .refused(let message) = self { message } else { nil }
    }

    static func evaluate(_ bundle: AppBundleIdentity) -> RegistrationEligibility {
        let canonical = AppBundleIdentity.canonicalPath
        guard let path = bundle.path, let identifier = bundle.bundleIdentifier else {
            return refuse("Orbit can't tell where this copy is installed.")
        }
        if path.contains("/AppTranslocation/") {
            return refuse("macOS is running this copy of Orbit from a temporary location. Move Orbit to the Applications folder, then open it from there.")
        }
        guard path == canonical else {
            return refuse("This copy of Orbit runs from \(path), not \(canonical).")
        }
        guard bundle.resolvedPath == canonical else {
            return refuse("\(canonical) points to another location, so Orbit can't confirm it is the installed app.")
        }
        guard identifier == AppBundleIdentity.canonicalBundleIdentifier else {
            return refuse("This copy of Orbit has the bundle ID \(identifier), not \(AppBundleIdentity.canonicalBundleIdentifier).")
        }
        let required = AppBundleIdentity.registeredParts
        guard required.allSatisfy({ bundle.resolvedParts.keys.contains($0) }),
              bundle.resolvedParts.values.allSatisfy({ $0?.hasPrefix(canonical + "/Contents/") == true })
        else {
            return refuse("Parts of \(canonical) are missing or point outside the app, so Orbit can't confirm it is the installed app.")
        }
        return .eligible
    }

    static func evaluate(
        _ bundle: AppBundleIdentity,
        verifyBundledAgent: (String) async -> TechnicianSignatureResult
    ) async -> RegistrationEligibility {
        let base = evaluate(bundle)
        guard base == .eligible else { return base }
        guard let agentPath = bundle.resolvedParts[AppBundleIdentity.bundledAgentPart] ?? nil,
              agentPath.hasPrefix(AppBundleIdentity.canonicalPath + "/Contents/")
        else {
            return refuse("The bundled orbit-agent binary is missing from \(AppBundleIdentity.canonicalPath).")
        }
        switch await verifyBundledAgent(agentPath) {
        case .valid:
            return .eligible
        case .invalid(let reason):
            return refuse(reason)
        }
    }

    private static func refuse(_ reason: String) -> RegistrationEligibility {
        .refused(
            "\(reason) Only Orbit installed at \(AppBundleIdentity.canonicalPath) with a Developer ID signed orbit-agent can set up the Orbit background service, so this copy did not register it. "
                + "If an Orbit agent is already installed on this Mac, make sure it is running, then try again."
        )
    }
}

/// Everything onboarding touches to bring up the daemon. Production uses `.system`; tests use
/// fixtures so no Service Management or host state is involved.
struct DaemonEffects {
    var status: () async throws -> AgentStatus
    var externalInstalled: () -> Bool
    var bundle: () -> AppBundleIdentity
    var verifyBundledAgent: @Sendable (String) async -> TechnicianSignatureResult
    var serviceStatus: () -> SMAppService.Status
    var register: () throws -> Void
    var openSettings: () -> Void
    var timeout: Duration = .seconds(5)
    var pollInterval: Duration = .milliseconds(200)

    static func system(client: AgentClient, plistName: String) -> DaemonEffects {
        // The service is looked up only when used, so a refused copy never reaches it.
        DaemonEffects(
            status: { try await Task.detached { try client.status() }.value },
            externalInstalled: { OrbitState.externalDaemonInstalled() },
            bundle: { AppBundleIdentity.current() },
            verifyBundledAgent: { path in
                await Task.detached {
                    TechnicianSignatureVerifier.verify(binaryPath: path)
                }.value
            },
            serviceStatus: { SMAppService.daemon(plistName: plistName).status },
            register: { try SMAppService.daemon(plistName: plistName).register() },
            openSettings: { SMAppService.openSystemSettingsLoginItems() }
        )
    }
}
