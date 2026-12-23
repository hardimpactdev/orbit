import Darwin
import Foundation
import Security

/// Outcome of verifying a bundled `orbit-agent` executable against Orbit's closed
/// Apple Developer ID Application signing policy (`ApprovedBinary::DarwinTechnician`).
enum TechnicianSignatureResult: Equatable, Sendable {
    case valid
    case invalid(String)
}

/// Captured outcome of one `/usr/bin/codesign` invocation.
struct CodesignOutput: Equatable, Sendable {
    var success: Bool
    var exitCode: Int32?
    var stdout: String
    var stderr: String
}

/// Failure modes when spawning or bounding `/usr/bin/codesign`.
enum CodesignRunError: Error, Equatable, Sendable {
    case launchFailed
    case timedOut
    case outputLimitExceeded
}

/// Enforces the exact macOS Developer ID Application code-signature policy from
/// `crates/agent-tools/src/agent_install/macos_signature.rs` before registering a bundled
/// `orbit-agent` LaunchDaemon via `SMAppService`.
enum TechnicianSignatureVerifier {
    /// Exact macOS `codesign` binary path (never resolved from `PATH`).
    static let codesignPath = "/usr/bin/codesign"
    static let expectedIdentifier = "dev.hardimpact.orbit-agent"
    static let developerIDCAOID = "1.2.840.113635.100.6.2.6"
    static let developerIDApplicationOID = "1.2.840.113635.100.6.1.13"
    static let infoPlistTeamIDKey = "OrbitTrustedTeamID"

    static let commandTimeoutSeconds: TimeInterval = 15
    static let outputLimitBytes = 64 * 1024

    static func isValidTeamID(_ value: String) -> Bool {
        let scalars = Array(value.unicodeScalars)
        guard scalars.count == 10 else { return false }
        return scalars.allSatisfy { scalar in
            let v = scalar.value
            return (v >= 0x30 && v <= 0x39) || (v >= 0x41 && v <= 0x5A)
        }
    }

    static func designatedRequirement(
        identifier: String = expectedIdentifier,
        teamID: String
    ) -> String {
        "anchor apple generic and identifier \"\(identifier)\" "
            + "and certificate 1[field.\(developerIDCAOID)] exists "
            + "and certificate leaf[field.\(developerIDApplicationOID)] exists "
            + "and certificate leaf[subject.OU] = \"\(teamID)\""
    }

    struct TeamIDResolutionError: Error, Equatable, Sendable {
        let message: String
    }

    /// Resolves the trusted Apple Developer Team ID from the running `Orbit.app` code signature
    /// (`SecCodeCopySelf` -> `kSecCodeInfoTeamIdentifier`) or optional `Info.plist`
    /// `OrbitTrustedTeamID`. Fails closed if unsigned or missing.
    static func resolveTrustedTeamID(
        selfTeamID: String? = currentProcessTeamID(),
        plistTeamID: String? = Bundle.main.object(forInfoDictionaryKey: infoPlistTeamIDKey) as? String
    ) -> Result<String, TeamIDResolutionError> {
        if let raw = selfTeamID?.trimmingCharacters(in: .whitespacesAndNewlines),
           !raw.isEmpty
        {
            guard isValidTeamID(raw) else {
                return .failure(TeamIDResolutionError(
                    message: "The running Orbit.app signature reported an invalid TeamIdentifier."
                ))
            }
            return .success(raw)
        }
        if let raw = plistTeamID?.trimmingCharacters(in: .whitespacesAndNewlines),
           !raw.isEmpty
        {
            guard isValidTeamID(raw) else {
                return .failure(TeamIDResolutionError(
                    message: "Orbit.app Info.plist \(infoPlistTeamIDKey) is not a valid 10-character Apple Team ID."
                ))
            }
            return .success(raw)
        }
        return .failure(TeamIDResolutionError(
            message: "Cannot determine trusted Apple Team ID: Orbit.app is not signed with a TeamIdentifier and Info.plist \(infoPlistTeamIDKey) is unset."
        ))
    }

    static func currentProcessTeamID() -> String? {
        var code: SecCode?
        guard SecCodeCopySelf(SecCSFlags(), &code) == errSecSuccess, let selfCode = code else {
            return nil
        }
        var staticCode: SecStaticCode?
        guard SecCodeCopyStaticCode(selfCode, SecCSFlags(), &staticCode) == errSecSuccess,
              let resolvedStaticCode = staticCode
        else {
            return nil
        }
        var infoRef: CFDictionary?
        let status = SecCodeCopySigningInformation(
            resolvedStaticCode,
            SecCSFlags(rawValue: kSecCSSigningInformation),
            &infoRef
        )
        guard status == errSecSuccess,
              let info = infoRef as? [String: Any],
              let teamID = info[kSecCodeInfoTeamIdentifier as String] as? String,
              !teamID.isEmpty
        else {
            return nil
        }
        return teamID
    }

    /// Verifies that `binaryPath` is a regular non-symlink file carrying a valid Apple Developer ID
    /// Application signature matching Orbit's Darwin Technician signing policy.
    static func verify(binaryPath: String) -> TechnicianSignatureResult {
        guard isRegularNonSymlinkFile(binaryPath) else {
            return .invalid("The bundled orbit-agent binary is missing or not a regular file.")
        }
        let trustedTeamID: String
        switch resolveTrustedTeamID() {
        case .success(let id):
            trustedTeamID = id
        case .failure(let error):
            return .invalid(error.message)
        }
        return verify(binaryPath: binaryPath, trustedTeamID: trustedTeamID, run: runCodesign)
    }

    /// Runs the 4-step Developer ID Application verification sequence using `run`.
    static func verify(
        binaryPath: String,
        trustedTeamID: String,
        run: ([String]) -> Result<CodesignOutput, CodesignRunError>
    ) -> TechnicianSignatureResult {
        guard isValidTeamID(trustedTeamID) else {
            return .invalid("Trusted Apple Team ID must be 10 uppercase ASCII alphanumeric characters.")
        }
        let expectedReq = designatedRequirement(identifier: expectedIdentifier, teamID: trustedTeamID)
        let testRequirement = "=\(expectedReq)"

        // 1. Cryptographically verify signature integrity, Apple anchor, Developer ID CA
        //    intermediate OID, Developer ID Application leaf OID, trusted team, and identifier.
        switch runChecked(
            run,
            arguments: [
                "--verify",
                "--strict",
                "--verbose=2",
                "--test-requirement",
                testRequirement,
                binaryPath,
            ],
            step: "codesign --verify --strict"
        ) {
        case .success:
            break
        case .failure(.failed(let message)):
            return .invalid(message)
        }

        // 2. Inspect signature metadata: reject ad-hoc signatures and require exact Identifier,
        //    TeamIdentifier, hardened runtime, secure timestamp, and 3-cert Apple Developer ID chain.
        let details: CodesignOutput
        switch runChecked(run, arguments: ["-dvv", binaryPath], step: "codesign -dvv") {
        case .success(let output):
            details = output
        case .failure(.failed(let message)):
            return .invalid(message)
        }
        let detailsResult = verifySignatureDetails(
            "\(details.stdout)\n\(details.stderr)",
            expectedIdentifier: expectedIdentifier,
            trustedTeamID: trustedTeamID
        )
        if case .invalid = detailsResult {
            return detailsResult
        }

        // 3. Verify the embedded designated requirement matches the approved canonical requirement.
        let requirement: CodesignOutput
        switch runChecked(run, arguments: ["-d", "-r-", binaryPath], step: "codesign -d -r-") {
        case .success(let output):
            requirement = output
        case .failure(.failed(let message)):
            return .invalid(message)
        }
        let requirementResult = verifyDesignatedRequirement(
            "\(requirement.stdout)\n\(requirement.stderr)",
            expected: expectedReq
        )
        if case .invalid = requirementResult {
            return requirementResult
        }

        // 4. Verify zero entitlements are embedded in the binary.
        let entitlements: CodesignOutput
        switch runChecked(
            run,
            arguments: ["-d", "--entitlements", "-", "--xml", binaryPath],
            step: "codesign -d --entitlements - --xml"
        ) {
        case .success(let output):
            entitlements = output
        case .failure(.failed(let message)):
            return .invalid(message)
        }
        return verifyNoEntitlements(entitlements.stdout)
    }

    static func verifySignatureDetails(
        _ details: String,
        expectedIdentifier: String = expectedIdentifier,
        trustedTeamID: String
    ) -> TechnicianSignatureResult {
        guard isValidTeamID(trustedTeamID) else {
            return .invalid("Trusted Apple Team ID must be 10 uppercase ASCII alphanumeric characters.")
        }
        var identifiers: [String] = []
        var teams: [String] = []
        var authorities: [String] = []
        var timestamps: [String] = []
        var codeDirectories = 0
        var allCodeDirectoriesHaveRuntime = true
        var isAdHoc = false

        for raw in splitLines(details) {
            let line = raw.trimmingCharacters(in: .whitespacesAndNewlines)
            if line.hasPrefix("Identifier=") {
                identifiers.append(String(line.dropFirst("Identifier=".count)))
            } else if line.hasPrefix("TeamIdentifier=") {
                teams.append(String(line.dropFirst("TeamIdentifier=".count)))
            } else if line.hasPrefix("Authority=") {
                authorities.append(String(line.dropFirst("Authority=".count)))
            } else if line == "Signature=adhoc" {
                isAdHoc = true
            } else if line.hasPrefix("Timestamp=") {
                let ts = String(line.dropFirst("Timestamp=".count))
                    .trimmingCharacters(in: .whitespacesAndNewlines)
                timestamps.append(ts)
            } else if line.hasPrefix("CodeDirectory ") {
                codeDirectories += 1
                if hasCodesignFlag(line, wanted: "adhoc") {
                    isAdHoc = true
                }
                if !hasCodesignFlag(line, wanted: "runtime") {
                    allCodeDirectoriesHaveRuntime = false
                }
            }
        }

        if isAdHoc {
            return .invalid(
                "The bundled orbit-agent signature is ad-hoc; an Apple Developer ID Application signature is required."
            )
        }
        if identifiers.count != 1 || identifiers[0] != expectedIdentifier {
            return .invalid(
                "The bundled orbit-agent signature Identifier did not match \(expectedIdentifier)."
            )
        }
        if teams.count != 1 || teams[0] != trustedTeamID {
            return .invalid(
                "The bundled orbit-agent signature TeamIdentifier did not match trusted team \(trustedTeamID)."
            )
        }
        if codeDirectories == 0 || !allCodeDirectoriesHaveRuntime {
            return .invalid(
                "The bundled orbit-agent signature does not enable hardened runtime."
            )
        }
        if timestamps.count != 1
            || timestamps[0].isEmpty
            || timestamps[0].caseInsensitiveCompare("none") == .orderedSame
        {
            return .invalid(
                "The bundled orbit-agent signature does not carry a secure timestamp."
            )
        }

        let leafPrefix = "Developer ID Application: "
        let leafSuffix = " (\(trustedTeamID))"
        let leafOK: Bool
        if let leaf = authorities.first,
           leaf.hasPrefix(leafPrefix),
           leaf.hasSuffix(leafSuffix),
           leaf.count > leafPrefix.count + leafSuffix.count
        {
            let orgStart = leaf.index(leaf.startIndex, offsetBy: leafPrefix.count)
            let orgEnd = leaf.index(leaf.endIndex, offsetBy: -leafSuffix.count)
            leafOK = !leaf[orgStart..<orgEnd]
                .trimmingCharacters(in: .whitespacesAndNewlines)
                .isEmpty
        } else {
            leafOK = false
        }

        if authorities.count != 3
            || !leafOK
            || authorities[1] != "Developer ID Certification Authority"
            || authorities[2] != "Apple Root CA"
        {
            return .invalid(
                "The bundled orbit-agent signature has an unexpected authority chain (expected Apple Developer ID Application for team \(trustedTeamID))."
            )
        }

        return .valid
    }

    static func canonicalRequirement(_ text: String) -> String {
        // Normalize `/* exists */` comments printed by `codesign -d -r-` back to `exists`.
        var normalized = ""
        normalized.reserveCapacity(text.count)
        var rest = text[...]
        while let start = rest.range(of: "/*") {
            normalized.append(contentsOf: rest[..<start.lowerBound])
            let after = rest[start.upperBound...]
            if let end = after.range(of: "*/") {
                let inside = after[..<end.lowerBound].trimmingCharacters(in: .whitespacesAndNewlines)
                if inside == "exists" {
                    normalized.append("exists")
                } else {
                    normalized.append("/*")
                    normalized.append(contentsOf: after[..<end.lowerBound])
                    normalized.append("*/")
                }
                rest = after[end.upperBound...]
            } else {
                normalized.append(contentsOf: rest[start.lowerBound...])
                rest = rest[rest.endIndex...]
                break
            }
        }
        normalized.append(contentsOf: rest)

        // Strip quotes around plain `[A-Za-z0-9.-]+` tokens.
        var unquoted = ""
        unquoted.reserveCapacity(normalized.count)
        let scalars = Array(normalized.unicodeScalars)
        var index = 0
        while index < scalars.count {
            if scalars[index] == "\"" {
                var endQuote = index + 1
                while endQuote < scalars.count && scalars[endQuote] != "\"" {
                    endQuote += 1
                }
                if endQuote < scalars.count {
                    let token = scalars[(index + 1)..<endQuote]
                    let isPlainToken = !token.isEmpty && token.allSatisfy { scalar in
                        let v = scalar.value
                        return (v >= 0x30 && v <= 0x39)      // 0-9
                            || (v >= 0x41 && v <= 0x5A)      // A-Z
                            || (v >= 0x61 && v <= 0x7A)      // a-z
                            || v == 0x2E                     // .
                            || v == 0x2D                     // -
                    }
                    if isPlainToken {
                        unquoted.unicodeScalars.append(contentsOf: token)
                        index = endQuote + 1
                        continue
                    }
                }
            }
            unquoted.unicodeScalars.append(scalars[index])
            index += 1
        }

        return unquoted
            .components(separatedBy: .whitespacesAndNewlines)
            .filter { !$0.isEmpty }
            .joined(separator: " ")
    }

    static func verifyDesignatedRequirement(
        _ output: String,
        expected: String
    ) -> TechnicianSignatureResult {
        let prefix = "designated => "
        let lines = splitLines(output).compactMap { raw -> String? in
            let trimmed = raw.trimmingCharacters(in: .whitespacesAndNewlines)
            guard trimmed.hasPrefix(prefix) else { return nil }
            return String(trimmed.dropFirst(prefix.count))
        }
        guard lines.count == 1 else {
            return .invalid(
                "The bundled orbit-agent expected one designated requirement, found \(lines.count)."
            )
        }
        guard canonicalRequirement(lines[0]) == canonicalRequirement(expected) else {
            return .invalid(
                "The bundled orbit-agent embedded designated requirement did not match the approved Developer ID requirement."
            )
        }
        return .valid
    }

    static func verifyNoEntitlements(_ stdout: String) -> TechnicianSignatureResult {
        var scalars = stdout.unicodeScalars[...]
        while scalars.first == "\u{FEFF}" {
            scalars.removeFirst()
        }
        let text = String(scalars).trimmingCharacters(in: .whitespacesAndNewlines)
        if text.isEmpty {
            return .valid
        }
        if text.contains("<key>") {
            return .invalid(
                "The bundled orbit-agent signature carries entitlements outside policy (expected none)."
            )
        }
        guard let plistRange = text.range(of: "<plist") else {
            return .invalid(
                "The bundled orbit-agent entitlements output is not an empty property list."
            )
        }
        let afterOpen = text[plistRange.lowerBound...]
        guard let tagEnd = afterOpen.range(of: ">") else {
            return .invalid(
                "The bundled orbit-agent has a malformed entitlements property list."
            )
        }
        guard let closeRange = afterOpen.range(of: "</plist>", options: .backwards),
              closeRange.lowerBound >= tagEnd.upperBound
        else {
            return .invalid(
                "The bundled orbit-agent has an unclosed entitlements property list."
            )
        }
        if !afterOpen[closeRange.upperBound...]
            .trimmingCharacters(in: .whitespacesAndNewlines)
            .isEmpty
        {
            return .invalid(
                "The bundled orbit-agent entitlements property list has trailing content."
            )
        }
        let inner = afterOpen[tagEnd.upperBound..<closeRange.lowerBound]
        let collapsed = String(inner.filter { !$0.isWhitespace })
        if collapsed == "<dict/>" || collapsed == "<dict></dict>" {
            return .valid
        }
        return .invalid(
            "The bundled orbit-agent entitlements property list is not empty."
        )
    }

    // MARK: - Helpers

    private enum CheckedError: Error {
        case failed(String)
    }

    private static func runChecked(
        _ run: ([String]) -> Result<CodesignOutput, CodesignRunError>,
        arguments: [String],
        step: String
    ) -> Result<CodesignOutput, CheckedError> {
        switch run(arguments) {
        case .failure(.launchFailed):
            return .failure(.failed("\(step) could not run."))
        case .failure(.timedOut):
            return .failure(.failed("\(step) timed out."))
        case .failure(.outputLimitExceeded):
            return .failure(.failed("\(step) output exceeded the safety limit."))
        case .success(let output):
            if output.success {
                return .success(output)
            }
            let code = output.exitCode.map(String.init) ?? "signal"
            // Never echo raw codesign output into UI errors or logs.
            return .failure(
                .failed("\(step) refused the bundled orbit-agent (exit status \(code)).")
            )
        }
    }

    private static func hasCodesignFlag(_ line: String, wanted: String) -> Bool {
        guard let range = line.range(of: "flags=0x") else { return false }
        let rest = line[range.upperBound...]
        var cursor = rest.startIndex
        while cursor < rest.endIndex, isASCIIHexDigit(rest[cursor]) {
            cursor = rest.index(after: cursor)
        }
        guard cursor > rest.startIndex else { return false }
        let afterHex = rest[cursor...]
        guard afterHex.first == "(" else { return false }
        let insideStart = afterHex.index(after: afterHex.startIndex)
        guard let close = afterHex[insideStart...].firstIndex(of: ")") else { return false }
        let inner = afterHex[insideStart..<close]
        return inner.split(separator: ",").contains { flag in
            flag.trimmingCharacters(in: .whitespacesAndNewlines) == wanted
        }
    }

    private static func isASCIIHexDigit(_ ch: Character) -> Bool {
        guard let scalar = ch.unicodeScalars.first, ch.unicodeScalars.count == 1 else {
            return false
        }
        let v = scalar.value
        return (v >= 0x30 && v <= 0x39)
            || (v >= 0x41 && v <= 0x46)
            || (v >= 0x61 && v <= 0x66)
    }

    private static func splitLines(_ text: String) -> [Substring] {
        text.split(omittingEmptySubsequences: false) { $0 == "\n" || $0 == "\r\n" || $0 == "\r" }
    }

    private static func isRegularNonSymlinkFile(_ path: String) -> Bool {
        var info = stat()
        guard Darwin.lstat(path, &info) == 0 else { return false }
        return (info.st_mode & S_IFMT) == S_IFREG
    }

    private static func runCodesign(arguments: [String]) -> Result<CodesignOutput, CodesignRunError> {
        let process = Process()
        process.executableURL = URL(fileURLWithPath: codesignPath)
        process.arguments = arguments
        process.standardInput = FileHandle.nullDevice

        let stdoutPipe = Pipe()
        let stderrPipe = Pipe()
        process.standardOutput = stdoutPipe
        process.standardError = stderrPipe

        let group = DispatchGroup()
        group.enter()
        process.terminationHandler = { _ in
            group.leave()
        }

        do {
            try process.run()
        } catch {
            group.leave()
            return .failure(.launchFailed)
        }

        let pid = process.processIdentifier
        let stdoutFD = stdoutPipe.fileHandleForReading.fileDescriptor
        let stderrFD = stderrPipe.fileHandleForReading.fileDescriptor
        let stdoutBuffer = LockedOutputBuffer(limit: outputLimitBytes)
        let stderrBuffer = LockedOutputBuffer(limit: outputLimitBytes)

        let drain: @Sendable (Int32, LockedOutputBuffer) -> Void = { fd, buffer in
            defer { group.leave() }
            var chunk = [UInt8](repeating: 0, count: 4096)
            while true {
                let n = Darwin.read(fd, &chunk, chunk.count)
                if n < 0 && errno == EINTR { continue }
                if n <= 0 { break }
                if !buffer.append(chunk[0..<n]) {
                    if pid > 0 {
                        _ = Darwin.kill(pid, SIGKILL)
                    }
                    break
                }
            }
        }

        group.enter()
        DispatchQueue.global(qos: .userInitiated).async {
            drain(stdoutFD, stdoutBuffer)
        }
        group.enter()
        DispatchQueue.global(qos: .userInitiated).async {
            drain(stderrFD, stderrBuffer)
        }

        let waitResult = withExtendedLifetime((stdoutPipe, stderrPipe, process)) {
            let result = group.wait(timeout: .now() + commandTimeoutSeconds)
            if result == .timedOut {
                if pid > 0 {
                    _ = Darwin.kill(pid, SIGKILL)
                }
                group.wait()
            }
            return result
        }

        if waitResult == .timedOut {
            return .failure(.timedOut)
        }
        if stdoutBuffer.overflowed || stderrBuffer.overflowed {
            return .failure(.outputLimitExceeded)
        }

        let exitCode: Int32? = process.terminationReason == .exit ? process.terminationStatus : nil
        let success = process.terminationReason == .exit && process.terminationStatus == 0
        return .success(
            CodesignOutput(
                success: success,
                exitCode: exitCode,
                stdout: String(decoding: stdoutBuffer.snapshot(), as: UTF8.self),
                stderr: String(decoding: stderrBuffer.snapshot(), as: UTF8.self)
            )
        )
    }
}

private final class LockedOutputBuffer: @unchecked Sendable {
    private let lock = NSLock()
    private let limit: Int
    private var data = Data()
    private var didOverflow = false

    init(limit: Int) {
        self.limit = limit
    }

    var overflowed: Bool {
        lock.lock()
        defer { lock.unlock() }
        return didOverflow
    }

    func append(_ slice: ArraySlice<UInt8>) -> Bool {
        lock.lock()
        defer { lock.unlock() }
        if data.count + slice.count > limit {
            didOverflow = true
            return false
        }
        data.append(contentsOf: slice)
        return true
    }

    func snapshot() -> Data {
        lock.lock()
        defer { lock.unlock() }
        return data
    }
}
