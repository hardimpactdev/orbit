import XCTest
@testable import Conn

/// The Project names and icon faces the Inbox, thread links, Tasks and the project picker draw
/// (`ProjectIdentity`, `ProjectFaviconView`). The faces and monograms come from conn-ffi; these
/// tests check that Swift carries them through unchanged and never derives its own. They need the
/// app target (DesignKit), so they run on the maintainer's Mac (6Z-2); the Foundation-only part,
/// `ProjectIconStyle`, also runs in CI (`scripts/test_project_identity.py`).
final class ProjectIdentityTests: XCTestCase {
    private func summary(
        slug: String? = nil, label: String? = nil, icon: FfiOrbitProjectIconFace? = nil, project: String = "p1"
    ) -> FfiThreadSummary {
        FfiThreadSummary(
            orderGroup: 0, orderKey: "a", orderTimeMs: 0, sidebarProjectKey: project, orbitProjectSlug: slug,
            id: "t1", projectId: project, title: "Thread", branch: nil, activity: .idle, updatedAt: nil,
            settled: false, pinned: false, unread: false, failureMessage: nil, usageLimited: false,
            provider: nil, model: nil, effort: nil, rowStatus: nil, agents: [],
            orbitProjectLabel: label, orbitProjectIcon: icon)
    }

    private let station = FfiProject(id: "p1", title: "Station title", workspaceRoot: "/srv/p1")

    // MARK: - The three Hub faces

    func testHubLucideIconShowsTheHubLabelAndItsSymbolInItsColor() {
        let identity = ProjectIdentity.thread(
            summary(slug: "acme", label: "Acme", icon: .lucide(name: "rocket", color: .sky)), project: station)
        XCTAssertEqual(identity.label, "Acme")
        XCTAssertEqual(identity.icon, .symbol("paperplane", .sky))
    }

    func testHubEmojiIconShowsTheEmoji() {
        let identity = ProjectIdentity.thread(
            summary(slug: "acme", label: "Acme", icon: .emoji(emoji: "🚀")), project: station)
        XCTAssertEqual(identity.label, "Acme")
        XCTAssertEqual(identity.icon, .emoji("🚀"))
    }

    func testHubMonogramIconKeepsRustsTextAndColor() {
        let identity = ProjectIdentity.thread(
            summary(slug: "acme", label: "Acme", icon: .monogram(text: "Q7", color: .rose)), project: station)
        XCTAssertEqual(identity.icon, .monogram("Q7", .rose))
    }

    // MARK: - Fallbacks, all through the shared rule

    func testStationSlugWithoutAHubIdentityShowsTheSharedMonogramOfTheSlug() {
        let identity = ProjectIdentity.thread(summary(slug: "beta"), project: station)
        XCTAssertEqual(identity.label, "beta")
        XCTAssertEqual(identity.icon, ProjectIconGlyph(orbitProjectIconFace(name: "beta", slug: "", icon: nil)))
        guard case let .monogram(text, _) = identity.icon else { return XCTFail("expected a monogram") }
        XCTAssertEqual(text, orbitProjectMonogram(projectName: "beta"))
    }

    func testUnfiledThreadShowsItsConnProjectsMonogram() {
        let identity = ProjectIdentity.thread(summary(), project: station)
        XCTAssertEqual(identity.label, "Station title")
        XCTAssertEqual(identity.icon, ProjectIconGlyph(orbitProjectIconFace(name: "Station title", slug: "", icon: nil)))
    }

    func testUnfiledThreadWithoutAProjectIsGeneral() {
        XCTAssertEqual(ProjectIdentity.thread(summary(), project: nil), .general)
        XCTAssertEqual(ProjectIdentity.title("  "), .general)
        XCTAssertEqual(ProjectIdentity.title(nil), .general)
    }

    /// Sign-out, an account or Hub switch and a 401/403 withdraw the Hub identity in Rust: the
    /// next summary carries no Hub label or icon, and the row falls back to Station's filing.
    func testWithdrawnHubIdentityRedrawsStationsFiling() {
        let shown = ProjectIdentity.thread(
            summary(slug: "acme", label: "Acme Corp", icon: .emoji(emoji: "🚀")), project: station)
        let withdrawn = ProjectIdentity.thread(summary(slug: "acme"), project: station)
        XCTAssertNotEqual(shown, withdrawn)
        XCTAssertEqual(withdrawn.label, "acme")
        XCTAssertEqual(withdrawn, ProjectIdentity.title("acme"))
    }

    func testTaskProjectUsesItsNameElseItsSlug() {
        XCTAssertEqual(ProjectIdentity.hub(name: "Acme", slug: "acme").label, "Acme")
        let unnamed = ProjectIdentity.hub(name: "", slug: "beta")
        XCTAssertEqual(unnamed.label, "beta")
        XCTAssertEqual(unnamed.icon, ProjectIconGlyph(orbitProjectIconFace(name: "", slug: "beta", icon: nil)))
        XCTAssertEqual(ProjectIdentity.hub(name: " ", slug: ""), .general)
    }

    func testEveryFfiColorMapsToTheToneInTheSameOrder() {
        let colors: [FfiOrbitProjectIconColor] = [
            .gray, .red, .orange, .amber, .yellow, .lime, .green, .emerald, .teal, .cyan, .sky, .blue,
            .indigo, .violet, .purple, .fuchsia, .pink, .rose,
        ]
        XCTAssertEqual(colors.map { ProjectIconTone($0) }, ProjectIconTone.allCases)
    }

    // MARK: - Session cache lifecycle

    func testSessionShowsNoHubIdentityUntilAHubAnswerConfirmsOne() throws {
        let session = try ConnSession(gatewayUrl: "https://127.0.0.1:1", cacheDirectory: nil, listener: NullListener())
        XCTAssertThrowsError(try session.setProjectCacheDirectory(directory: "relative/path"))
        let folder = FileManager.default.temporaryDirectory.appending(path: "project-identity-" + UUID().uuidString)
        defer { try? FileManager.default.removeItem(at: folder) }
        try session.setProjectCacheDirectory(directory: folder.path)
        XCTAssertEqual(session.projectIdentityStatus(), FfiProjectIdentityStatus(confirmed: false, shown: nil))
        session.signOut()
        session.resetProjectIdentity()
        XCTAssertEqual(session.projectIdentityStatus(), FfiProjectIdentityStatus(confirmed: false, shown: nil))
    }

    func testUnreachableHubLeavesNothingShown() async throws {
        let session = try ConnSession(gatewayUrl: "https://127.0.0.1:1", cacheDirectory: nil, listener: NullListener())
        do {
            _ = try await session.refreshProjectIdentity()
            XCTFail("an unreachable Hub confirms nothing")
        } catch {}
        XCTAssertNil(session.projectIdentityStatus().shown)
    }
}

private final class NullListener: SessionListener, @unchecked Sendable {
    func onState(state: FfiSessionState) {}
    func onSave(session: FfiSavedSession?) {}
    func onShellChanged(connectionId: UInt64) {}
    func onThread(connectionId: UInt64, snapshot: FfiThreadSnapshot) {}
    func onError(message: String) {}
    func onProvidersChanged() {}
    func onThreadDeleted(connectionId: UInt64, threadId: String) {}
}
