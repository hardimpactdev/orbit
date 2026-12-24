import Foundation
import Testing

@testable import OrbitCore

@Suite struct RemoteControlTests {
    @Test func decodesCurrentAndOlderAgentSnapshots() throws {
        func decode(_ fields: String) throws -> AgentStatus {
            let json = """
                {"enrolled":true,"online":true,"node":"host","version":"1","os":"macos","arch":"arm64",
                "auto_maintain":true,"networks":[],"activity":[]\(fields)}
                """
            return try JSONDecoder().decode(AgentStatus.self, from: Data(json.utf8))
        }

        #expect(try decode("").remoteControl == nil)
        let current = try decode(
            """
            ,"remote_control":{"opted_in":true,"enabled":true,"status":"ready","viewer":"guest",
            "permissions":{"screen_capture":true,"accessibility":true,"post_events":true}}
            """)
        let remote = try #require(current.remoteControl)
        #expect(remote.optedIn && remote.enabled)
        #expect(remote.status == .ready)
        #expect(remote.viewer == "guest")
        #expect(remote.screenRecordingAllowed && remote.accessibilityAllowed)
        let off = try decode(
            """
            ,"remote_control":{"opted_in":false,"enabled":false,"status":"not_running",
            "permissions":null,"viewer":null}
            """)
        #expect(off.remoteControl?.optedIn == false)
        #expect(off.remoteControl?.permissions == nil)
        #expect(off.remoteControl?.viewer == nil)
    }

    @Test(arguments: 0..<8)
    func mapsPermissionRowsIndependently(mask: Int) {
        let grants = RemoteControlStatus.Permissions(
            screenCapture: mask & 1 != 0, accessibility: mask & 2 != 0, postEvents: mask & 4 != 0)
        let paused = RemoteControlStatus(
            optedIn: true, status: .notRunning, enabled: false, permissions: grants, viewer: nil)
        #expect(paused.screenRecordingAllowed == (mask & 1 != 0))
        #expect(paused.accessibilityAllowed == (mask & 6 == 6))
        #expect(paused.shouldKickstartHelper == (mask != 7))
    }

    @Test func refreshRequiresMissingPermissionsAndNoViewer() {
        let missing = RemoteControlStatus.Permissions(
            screenCapture: true, accessibility: true, postEvents: false)
        func refresh(
            _ status: RemoteControlStatus.Readiness, optedIn: Bool = true, viewer: String? = nil,
            unknown: Bool = false
        ) -> Bool {
            RemoteControlStatus(
                optedIn: optedIn, status: status, enabled: true,
                permissions: unknown ? nil : missing, viewer: viewer
            ).shouldKickstartHelper
        }

        #expect(refresh(.needsPermissions))
        #expect(refresh(.needsPermissions, unknown: true))
        #expect(!refresh(.needsPermissions, optedIn: false))
        #expect(!refresh(.needsPermissions, viewer: "guest"))
        #expect(!refresh(.ready))
        #expect(!refresh(.notRunning, unknown: true))
    }
}
