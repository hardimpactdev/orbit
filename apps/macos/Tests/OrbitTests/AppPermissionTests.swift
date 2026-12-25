import AppKit
import OrbitCore
import SwiftUI
import Testing

@testable import Orbit

@MainActor
@Suite struct AppPermissionTests {
    private func status(_ fields: String = "") throws -> AgentStatus {
        let json = """
            {"enrolled":true,"online":true,"node":"host","version":"1","os":"macos","arch":"arm64",
            "auto_maintain":true,"networks":[],"activity":[]\(fields)}
            """
        return try JSONDecoder().decode(AgentStatus.self, from: Data(json.utf8))
    }

    private func permissions(_ appManagement: String, _ automation: String) -> String {
        #","app_permissions":{"app_management":"\#(appManagement)","automation":"\#(automation)"}"#
    }

    private nonisolated static let remoteControl = [
        "",
        #","remote_control":{"opted_in":false,"enabled":false,"status":"not_running","permissions":null,"viewer":null}"#,
        #","remote_control":{"opted_in":true,"enabled":true,"status":"ready","permissions":null,"viewer":null}"#,
    ]

    /// Each height is more than the window has without the section.
    @Test(arguments: zip(remoteControl, [200.0, 200, 400]))
    func rowsShowWhateverRemoteControlIs(remote: String, height: Double) throws {
        let rows = AppPermissionRow.rows(for: try status(remote + permissions("allowed", "denied")))
        #expect(rows.map(\.title) == ["App Management", "Automation (System Events)"])
        #expect(rows.map(\.access) == [.allowed, .denied])

        let state = OrbitState(sync: false)
        state.status = try status(remote + permissions("allowed", "denied"))
        let view = NSHostingView(rootView: SettingsView(state: state))
        #expect(view.fittingSize.height > height)
    }

    @Test func eachRowMapsItsOwnStatus() throws {
        func rows(_ fields: String) throws -> [AppPermissionRow] {
            AppPermissionRow.rows(for: try status(fields))
        }
        let expected: [(String, AppPermissions.Access, String?, Bool)] = [
            ("allowed", .allowed, nil, false),
            ("denied", .denied, "Not allowed", true),
            ("unknown", .notChecked, "Not checked", true),
            // A state only a newer agent knows is never "Allowed".
            ("allowed_once", .notChecked, "Not checked", true),
        ]
        for (value, access, note, offersAllow) in expected {
            let first = try rows(permissions(value, "unknown"))
            #expect(first.map(\.access) == [access, .notChecked])
            #expect(first[0].note == note)
            #expect(first[0].offersAllow == offersAllow)
            #expect(try rows(permissions("unknown", value)).map(\.access) == [.notChecked, access])
        }

        // An older agent, one that reports a single permission, and no agent at all.
        #expect(try rows("").map(\.access) == [.unavailable, .unavailable])
        #expect(try rows(#","app_permissions":{"automation":"denied"}"#).map(\.access) == [.unavailable, .denied])
        let missing = AppPermissionRow.rows(for: nil)
        #expect(missing.map(\.note) == ["Unavailable", "Unavailable"])
        #expect(missing.allSatisfy { !$0.offersAllow })
    }

    @Test func eachRowOpensItsOwnPage() {
        let pages = AppPermissionRow.rows(for: nil).map { privacySettingsURL($0.pane)?.absoluteString }
        let page = "x-apple.systempreferences:com.apple.preference.security?"
        #expect(pages == [page + "Privacy_AppBundles", page + "Privacy_Automation"])
    }

    /// Opt-in: writes a picture of the window for each Remote Control state.
    @Test(.enabled(if: ProcessInfo.processInfo.environment["ORBIT_TEST_SETTINGS_PNG"] != nil))
    func rendersSettings() throws {
        let folder = URL(filePath: ProcessInfo.processInfo.environment["ORBIT_TEST_SETTINGS_PNG"]!)
        let shown = [permissions("denied", "allowed"), permissions("allowed", "unknown"), ""]
        for (index, remote) in Self.remoteControl.enumerated() {
            let state = OrbitState(sync: false)
            state.status = try status(remote + shown[index])
            let view = NSHostingView(rootView: SettingsView(state: state))
            view.frame.size = view.fittingSize
            view.layoutSubtreeIfNeeded()
            let image = try #require(view.bitmapImageRepForCachingDisplay(in: view.bounds))
            view.cacheDisplay(in: view.bounds, to: image)
            try image.representation(using: .png, properties: [:])?
                .write(to: folder.appending(path: "settings-\(index).png"))
        }
    }
}
