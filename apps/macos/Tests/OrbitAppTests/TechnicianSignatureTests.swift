import Foundation
@testable import OrbitApp
import Testing

// MARK: - Fixtures

private let testTeamID = "TEAMID1234"
private let testExpectedRequirement = TechnicianSignatureVerifier.designatedRequirement(teamID: testTeamID)

private func okOutput(stdout: String = "", stderr: String = "") -> Result<CodesignOutput, CodesignRunError> {
    .success(CodesignOutput(success: true, exitCode: 0, stdout: stdout, stderr: stderr))
}

private func failOutput(code: Int32, stderr: String) -> Result<CodesignOutput, CodesignRunError> {
    .success(CodesignOutput(success: false, exitCode: code, stdout: "", stderr: stderr))
}

private func validDetails(binary: String) -> String {
    """
    Executable=\(binary)
    Identifier=dev.hardimpact.orbit-agent
    Format=Mach-O thin (arm64)
    CodeDirectory v=20500 size=4096 flags=0x10000(runtime) hashes=120+2 location=embedded
    Signature size=9028
    Authority=Developer ID Application: Example Corp (\(testTeamID))
    Authority=Developer ID Certification Authority
    Authority=Apple Root CA
    Timestamp=Dec 15, 2026 at 12:00:00 PM
    Info.plist=not bound
    TeamIdentifier=\(testTeamID)
    Runtime Version=15.0.0
    Sealed Resources=none
    Internal requirements count=1 size=216
    """
}

private func validDesignatedRequirement() -> String {
    let req = testExpectedRequirement
        .replacingOccurrences(of: "exists", with: "/* exists */")
        .replacingOccurrences(of: "\"\(testTeamID)\"", with: testTeamID)
    return "designated => \(req)\n"
}

private func validRunner(
    binary: String,
    entitlementsStdout: String = ""
) -> ([String]) -> Result<CodesignOutput, CodesignRunError> {
    let details = validDetails(binary: binary)
    let requirement = validDesignatedRequirement()
    let exeStderr = "Executable=\(binary)\n"
    return { args in
        if args.count == 6,
           args[0] == "--verify",
           args[1] == "--strict",
           args[2] == "--verbose=2",
           args[3] == "--test-requirement"
        {
            return okOutput(stderr: "valid on disk\nexplicit requirement satisfied\n")
        }
        if args.count == 2, args[0] == "-dvv" {
            return okOutput(stderr: details)
        }
        if args.count == 3, args[0] == "-d", args[1] == "-r-" {
            return okOutput(stdout: requirement, stderr: exeStderr)
        }
        if args.count == 5,
           args[0] == "-d",
           args[1] == "--entitlements",
           args[2] == "-",
           args[3] == "--xml"
        {
            return okOutput(stdout: entitlementsStdout, stderr: exeStderr)
        }
        return .failure(.launchFailed)
    }
}

// MARK: - Unit tests

@Test func resolvesTrustedTeamIDFromSelfOrInfoPlistAndFailsClosed() {
    #expect(TechnicianSignatureVerifier.resolveTrustedTeamID(selfTeamID: testTeamID, plistTeamID: nil) == .success(testTeamID))
    #expect(TechnicianSignatureVerifier.resolveTrustedTeamID(selfTeamID: nil, plistTeamID: testTeamID) == .success(testTeamID))
    if case .failure = TechnicianSignatureVerifier.resolveTrustedTeamID(selfTeamID: nil, plistTeamID: nil) {
    } else {
        Issue.record("expected missing team ID to fail closed")
    }
    if case .failure = TechnicianSignatureVerifier.resolveTrustedTeamID(selfTeamID: "bad-team", plistTeamID: testTeamID) {
    } else {
        Issue.record("expected invalid self team ID to fail closed")
    }
}

@Test func validDeveloperIDSignaturePassesAndRunsExactChecks() {
    let binary = "/Applications/Orbit.app/Contents/MacOS/orbit-agent"
    let expectedTestReq = "=\(testExpectedRequirement)"
    var calls: [[String]] = []
    let runner = validRunner(binary: binary)

    let result = TechnicianSignatureVerifier.verify(binaryPath: binary, trustedTeamID: testTeamID) { args in
        calls.append(args)
        return runner(args)
    }

    #expect(result == .valid)
    #expect(
        calls == [
            [
                "--verify",
                "--strict",
                "--verbose=2",
                "--test-requirement",
                expectedTestReq,
                binary,
            ],
            ["-dvv", binary],
            ["-d", "-r-", binary],
            ["-d", "--entitlements", "-", "--xml", binary],
        ]
    )

    let emptyPlists = [
        """
        <?xml version="1.0" encoding="UTF-8"?>
        <!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
        <plist version="1.0">
        <dict/>
        </plist>
        """,
        "\u{FEFF}<plist version=\"1.0\"><dict>\n</dict></plist>",
    ]
    for plist in emptyPlists {
        #expect(
            TechnicianSignatureVerifier.verify(
                binaryPath: binary,
                trustedTeamID: testTeamID,
                run: validRunner(binary: binary, entitlementsStdout: plist)
            ) == .valid
        )
    }
}

@Test func missingAndTamperedSignaturesFailAtStrictVerifyWithoutFurtherCalls() {
    let binary = "/Applications/Orbit.app/Contents/MacOS/orbit-agent"
    let cases: [(String, Int32, String)] = [
        ("missing signature", 1, "code object is not signed at all"),
        ("tampered binary", 1, "main executable failed strict validation"),
        ("ad-hoc refused by requirement", 3, "test-requirement: code failed to satisfy specified code requirement(s)"),
    ]
    for (label, exitCode, rawStderr) in cases {
        var calls = 0
        let result = TechnicianSignatureVerifier.verify(binaryPath: binary, trustedTeamID: testTeamID) { _ in
            calls += 1
            return failOutput(code: exitCode, stderr: rawStderr)
        }
        guard case .invalid(let reason) = result else {
            Issue.record("\(label): expected invalid result")
            continue
        }
        #expect(calls == 1, "\(label): must stop after --verify fails")
        #expect(!reason.contains(rawStderr), "\(label): raw codesign stderr must not leak")
    }

    for runError in [CodesignRunError.launchFailed, .timedOut, .outputLimitExceeded] {
        var calls = 0
        let result = TechnicianSignatureVerifier.verify(binaryPath: binary, trustedTeamID: testTeamID) { _ in
            calls += 1
            return .failure(runError)
        }
        guard case .invalid = result else {
            Issue.record("\(runError): expected invalid result")
            continue
        }
        #expect(calls == 1)
    }
}

@Test func adhocSignatureIsRejectedEvenInDetailAndRequirementParsers() {
    let binary = "/Applications/Orbit.app/Contents/MacOS/orbit-agent"
    let adhocDetails = """
    Executable=\(binary)
    Identifier=dev.hardimpact.orbit-agent
    CodeDirectory v=20400 size=420 flags=0x2(adhoc) hashes=7+2 location=embedded
    Signature=adhoc
    TeamIdentifier=not set
    """
    if case .invalid(let reason) = TechnicianSignatureVerifier.verifySignatureDetails(adhocDetails, trustedTeamID: testTeamID) {
        #expect(reason.contains("ad-hoc"))
    } else {
        Issue.record("expected ad-hoc signature to be rejected")
    }

    let adhocRuntime = validDetails(binary: binary)
        .replacingOccurrences(of: "flags=0x10000(runtime)", with: "flags=0x10002(adhoc,runtime)")
    if case .invalid(let reason) = TechnicianSignatureVerifier.verifySignatureDetails(adhocRuntime, trustedTeamID: testTeamID) {
        #expect(reason.contains("ad-hoc"))
    } else {
        Issue.record("expected ad-hoc+runtime signature to be rejected")
    }

    let cdhashReq = "designated => cdhash H\"0123456789abcdef0123456789abcdef01234567\"\n"
    #expect(TechnicianSignatureVerifier.verifyDesignatedRequirement(cdhashReq, expected: testExpectedRequirement) != .valid)
}

@Test func wrongTeamAndAuthorityChainAreRejected() {
    let binary = "/Applications/Orbit.app/Contents/MacOS/orbit-agent"
    let base = validDetails(binary: binary)

    let wrongTeam = base.replacingOccurrences(of: testTeamID, with: "OTHER12345")
    if case .invalid(let reason) = TechnicianSignatureVerifier.verifySignatureDetails(wrongTeam, trustedTeamID: testTeamID) {
        #expect(reason.contains("TeamIdentifier"))
    } else {
        Issue.record("expected wrong team to be rejected")
    }

    let wrongLeafTeam = base.replacingOccurrences(
        of: "Authority=Developer ID Application: Example Corp (\(testTeamID))",
        with: "Authority=Developer ID Application: Other Org (OTHER12345)"
    )
    if case .invalid(let reason) = TechnicianSignatureVerifier.verifySignatureDetails(wrongLeafTeam, trustedTeamID: testTeamID) {
        #expect(reason.contains("authority chain"))
    } else {
        Issue.record("expected wrong leaf team to be rejected")
    }

    let devCert = base.replacingOccurrences(
        of: "Authority=Developer ID Application: Example Corp (\(testTeamID))",
        with: "Authority=Apple Development: Example Corp (\(testTeamID))"
    )
    #expect(TechnicianSignatureVerifier.verifySignatureDetails(devCert, trustedTeamID: testTeamID) != .valid)

    let emptyOrg = base.replacingOccurrences(
        of: "Authority=Developer ID Application: Example Corp (\(testTeamID))",
        with: "Authority=Developer ID Application:   (\(testTeamID))"
    )
    #expect(TechnicianSignatureVerifier.verifySignatureDetails(emptyOrg, trustedTeamID: testTeamID) != .valid)

    let wrongIntermediate = base.replacingOccurrences(
        of: "Authority=Developer ID Certification Authority",
        with: "Authority=Apple Worldwide Developer Relations Certification Authority"
    )
    #expect(TechnicianSignatureVerifier.verifySignatureDetails(wrongIntermediate, trustedTeamID: testTeamID) != .valid)

    let wrongRoot = base.replacingOccurrences(
        of: "Authority=Apple Root CA",
        with: "Authority=Self Signed Root"
    )
    #expect(TechnicianSignatureVerifier.verifySignatureDetails(wrongRoot, trustedTeamID: testTeamID) != .valid)

    let wrongTeamReq = "designated => " + testExpectedRequirement
        .replacingOccurrences(of: testTeamID, with: "OTHER12345") + "\n"
    #expect(TechnicianSignatureVerifier.verifyDesignatedRequirement(wrongTeamReq, expected: testExpectedRequirement) != .valid)
}

@Test func wrongIdentifierAndDriftedDesignatedRequirementAreRejected() {
    let binary = "/Applications/Orbit.app/Contents/MacOS/orbit-agent"
    let base = validDetails(binary: binary)

    let wrongID = base.replacingOccurrences(
        of: "Identifier=dev.hardimpact.orbit-agent",
        with: "Identifier=dev.hardimpact.other-agent"
    )
    if case .invalid(let reason) = TechnicianSignatureVerifier.verifySignatureDetails(wrongID, trustedTeamID: testTeamID) {
        #expect(reason.contains("Identifier"))
    } else {
        Issue.record("expected wrong identifier to be rejected")
    }

    let duplicateID = base + "\nIdentifier=dev.hardimpact.orbit-agent\n"
    #expect(TechnicianSignatureVerifier.verifySignatureDetails(duplicateID, trustedTeamID: testTeamID) != .valid)

    let wrongIDReq = "designated => " + testExpectedRequirement
        .replacingOccurrences(of: "dev.hardimpact.orbit-agent", with: "orbit-agent") + "\n"
    #expect(TechnicianSignatureVerifier.verifyDesignatedRequirement(wrongIDReq, expected: testExpectedRequirement) != .valid)

    let broadened = "designated => anchor apple generic and identifier \"dev.hardimpact.orbit-agent\" and (certificate leaf[field.1.2.840.113635.100.6.1.9] /* exists */ or certificate 1[field.1.2.840.113635.100.6.2.6] /* exists */ and certificate leaf[field.1.2.840.113635.100.6.1.13] /* exists */ and certificate leaf[subject.OU] = \(testTeamID))"
    #expect(TechnicianSignatureVerifier.verifyDesignatedRequirement(broadened, expected: testExpectedRequirement) != .valid)

    #expect(TechnicianSignatureVerifier.verifyDesignatedRequirement("Executable=\(binary)\n", expected: testExpectedRequirement) != .valid)
}

@Test func missingHardenedRuntimeOrSecureTimestampIsRejected() {
    let binary = "/Applications/Orbit.app/Contents/MacOS/orbit-agent"
    let base = validDetails(binary: binary)

    let noRuntime = base.replacingOccurrences(
        of: "flags=0x10000(runtime)",
        with: "flags=0x0(none)"
    )
    if case .invalid(let reason) = TechnicianSignatureVerifier.verifySignatureDetails(noRuntime, trustedTeamID: testTeamID) {
        #expect(reason.contains("hardened runtime"))
    } else {
        Issue.record("expected missing hardened runtime to be rejected")
    }

    let spoofedPath = noRuntime.replacingOccurrences(
        of: "Executable=\(binary)",
        with: "Executable=/tmp/flags=0x10000(runtime)/orbit-agent"
    )
    #expect(TechnicianSignatureVerifier.verifySignatureDetails(spoofedPath, trustedTeamID: testTeamID) != .valid)

    let noTimestamp = base.replacingOccurrences(
        of: "Timestamp=Dec 15, 2026 at 12:00:00 PM",
        with: "Signed Time=Dec 15, 2026 at 12:00:00 PM"
    )
    if case .invalid(let reason) = TechnicianSignatureVerifier.verifySignatureDetails(noTimestamp, trustedTeamID: testTeamID) {
        #expect(reason.contains("secure timestamp"))
    } else {
        Issue.record("expected missing secure timestamp to be rejected")
    }

    let noneTimestamp = base.replacingOccurrences(
        of: "Timestamp=Dec 15, 2026 at 12:00:00 PM",
        with: "Timestamp=none"
    )
    #expect(TechnicianSignatureVerifier.verifySignatureDetails(noneTimestamp, trustedTeamID: testTeamID) != .valid)
}

@Test func extraEntitlementsAndMalformedPlistAreRejected() {
    let binary = "/Applications/Orbit.app/Contents/MacOS/orbit-agent"
    let badEntitlements = [
        """
        <?xml version="1.0" encoding="UTF-8"?>
        <plist version="1.0">
        <dict>
            <key>com.apple.security.cs.allow-jit</key>
            <true/>
        </dict>
        </plist>
        """,
        "<plist version=\"1.0\"><dict><key>com.apple.security.get-task-allow</key><true/></dict></plist>",
        "<plist version=\"1.0\"><dict><key>com.apple.security.cs.disable-library-validation</key><true/></dict></plist>",
        "not xml at all",
        "<plist version=\"1.0\"><dict/></plist>trailing",
        "<plist version=\"1.0\"><array/></plist>",
    ]
    for payload in badEntitlements {
        #expect(
            TechnicianSignatureVerifier.verify(
                binaryPath: binary,
                trustedTeamID: testTeamID,
                run: validRunner(binary: binary, entitlementsStdout: payload)
            ) != .valid,
            "must reject entitlements: \(payload)"
        )
    }
}

// MARK: - Native /usr/bin/codesign coverage

@Test func realNativeCodesignRejectsMissingSymlinkUnsignedAdhocAndSystemBinaries() throws {
    let dir = FileManager.default.temporaryDirectory
        .appendingPathComponent("orbit-sig-test-\(UUID().uuidString)", isDirectory: true)
    try FileManager.default.createDirectory(
        at: dir,
        withIntermediateDirectories: true,
        attributes: [.posixPermissions: 0o700]
    )
    defer { try? FileManager.default.removeItem(at: dir) }

    // 1. Missing binary fails closed before invoking codesign.
    let missing = dir.appendingPathComponent("missing-orbit-agent").path
    #expect(TechnicianSignatureVerifier.verify(binaryPath: missing) != .valid)

    // 2. Symlink fails closed before invoking codesign.
    let link = dir.appendingPathComponent("symlink-orbit-agent").path
    try FileManager.default.createSymbolicLink(atPath: link, withDestinationPath: "/usr/bin/true")
    #expect(TechnicianSignatureVerifier.verify(binaryPath: link) != .valid)

    // 3. Real Apple-signed system binary (wrong identifier and team) is refused by real codesign.
    #expect(TechnicianSignatureVerifier.verify(binaryPath: "/usr/bin/true") != .valid)

    // 4. Real unsigned Mach-O binary is refused by real codesign.
    let unsignedCopy = dir.appendingPathComponent("unsigned-orbit-agent")
    try FileManager.default.copyItem(at: URL(fileURLWithPath: "/usr/bin/true"), to: unsignedCopy)
    try runNativeCodesign(["--remove-signature", unsignedCopy.path])
    #expect(TechnicianSignatureVerifier.verify(binaryPath: unsignedCopy.path) != .valid)

    // 5. Real ad-hoc signed Mach-O carrying the expected identifier is still refused by real codesign.
    let adhocCopy = dir.appendingPathComponent("adhoc-orbit-agent")
    try FileManager.default.copyItem(at: URL(fileURLWithPath: "/usr/bin/true"), to: adhocCopy)
    try runNativeCodesign([
        "--force",
        "--sign", "-",
        "--identifier", TechnicianSignatureVerifier.expectedIdentifier,
        adhocCopy.path,
    ])
    #expect(TechnicianSignatureVerifier.verify(binaryPath: adhocCopy.path) != .valid)
}

private func runNativeCodesign(_ arguments: [String]) throws {
    let proc = Process()
    proc.executableURL = URL(fileURLWithPath: TechnicianSignatureVerifier.codesignPath)
    proc.arguments = arguments
    proc.standardOutput = FileHandle.nullDevice
    proc.standardError = FileHandle.nullDevice
    try proc.run()
    proc.waitUntilExit()
    try #require(proc.terminationReason == .exit && proc.terminationStatus == 0)
}
