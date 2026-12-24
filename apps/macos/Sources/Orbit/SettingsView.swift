import AppKit
import OrbitCore
import SwiftUI

/// One row of the App management section.
struct AppPermissionRow: Equatable, Identifiable {
    let permission: AppPermissions.Permission
    let title: String
    /// The page in Privacy & Security.
    let pane: String
    let access: AppPermissions.Access

    var id: String { pane }

    /// The section's rows. They follow Orbit Agent alone, whatever Remote Control's state is.
    static func rows(for status: AgentStatus?) -> [Self] {
        func access(_ permission: AppPermissions.Permission) -> AppPermissions.Access {
            status?.appPermissions?.access(permission) ?? .unavailable
        }
        return [
            Self(
                permission: .appManagement, title: "App Management", pane: "Privacy_AppBundles",
                access: access(.appManagement)),
            Self(
                permission: .automation, title: "Automation (System Events)", pane: "Privacy_Automation",
                access: access(.automation)),
        ]
    }

    /// Words beside the row's buttons. "Allowed" has its own label.
    var note: String? {
        switch access {
        case .allowed: nil
        case .denied: "Not allowed"
        case .notChecked: "Not checked"
        case .unavailable: "Unavailable"
        }
    }

    var offersAllow: Bool { access == .denied || access == .notChecked }
}

func privacySettingsURL(_ pane: String) -> URL? {
    URL(string: "x-apple.systempreferences:com.apple.preference.security?\(pane)")
}

struct SettingsView: View {
    let state: OrbitState
    @Environment(\.appearsActive) private var active
    @State private var enabled = false
    @State private var requesting = false
    @State private var error: String?
    @State private var requestingApp = false
    @State private var appError: String?

    private var remote: RemoteControlStatus? { state.status?.remoteControl }

    var body: some View {
        VStack(alignment: .leading, spacing: 12) {
            Label("Remote Control", systemImage: "display")
                .font(.headline)
                .foregroundStyle(Color.orbitPrimary)

            if let remote, remote.optedIn {
                VStack(spacing: 0) {
                    Toggle(isOn: Binding(get: { enabled }, set: setEnabled)) {
                        Text("Allow Remote Control").font(.kitButton)
                        Text("Turning this off ends the current session and blocks new connections.")
                            .font(.callout)
                            .foregroundStyle(Color.orbitSecondary)
                            .fixedSize(horizontal: false, vertical: true)
                    }
                    .toggleStyle(.switch)
                    .padding(14)

                    separator
                    permissionRow(
                        "Screen Recording", allowed: remote.screenRecordingAllowed,
                        pane: "Privacy_ScreenCapture", error: $error, requesting: requesting,
                        allow: requestPermissions)
                    separator
                    permissionRow(
                        "Accessibility", allowed: remote.accessibilityAllowed,
                        pane: "Privacy_Accessibility", error: $error, requesting: requesting,
                        allow: requestPermissions)
                }
                .modifier(SettingsCard())

                Text("In Privacy & Security, grant both permissions to **Orbit Remote Control Helper**.")
                    .font(.callout)
                    .foregroundStyle(Color.orbitSecondary)
                if let error {
                    Text(error).font(.callout).foregroundStyle(Color.kitErrorText)
                }
            } else {
                Text(
                    remote == nil
                        ? "Remote Control status is unavailable from Orbit Agent."
                        : "Remote Control is off for this Mac. Enable it in Orbit Hub to manage local access here."
                )
                .foregroundStyle(Color.orbitSecondary)
                .fixedSize(horizontal: false, vertical: true)
            }

            appManagement
        }
        .padding(20)
        .frame(width: 472, alignment: .leading)
        .background(Color.kitContent)
        .onChange(of: remote?.enabled, initial: true) { _, _ in loadSwitch() }
        .onChange(of: remote?.optedIn) { _, _ in loadSwitch() }
        .onChange(of: active) { _, focused in
            guard focused else { return }
            readAutomation()
            loadSwitch()
            do {
                try RemoteControlHelper.refreshPermissions(for: remote)
            } catch {
                self.error = "Couldn’t refresh the helper’s permissions."
            }
        }
    }

    private var separator: some View {
        Rectangle().fill(Color.kitSeparator).frame(height: 1).padding(.horizontal, 14)
    }

    @ViewBuilder private var appManagement: some View {
        Label("App management", systemImage: "square.stack.3d.up")
            .font(.headline)
            .foregroundStyle(Color.orbitPrimary)
            .padding(.top, 8)

        let rows = AppPermissionRow.rows(for: state.status)
        VStack(spacing: 0) {
            ForEach(rows) { row in
                if row != rows.first { separator }
                permissionRow(
                    row.title, allowed: row.access == .allowed, note: row.note, pane: row.pane,
                    error: $appError, requesting: requestingApp,
                    allow: row.offersAllow ? { request(row.permission) } : nil)
            }
        }
        .modifier(SettingsCard())

        Text(
            "These permissions let Orbit install, adopt, update and remove apps on this Mac. In Privacy & Security, grant both to **Orbit Agent**. After you change App Management there, click Allow to check it again."
        )
        .font(.callout)
        .foregroundStyle(Color.orbitSecondary)
        .fixedSize(horizontal: false, vertical: true)
        if let appError {
            Text(appError)
                .font(.callout)
                .foregroundStyle(Color.kitErrorText)
                .fixedSize(horizontal: false, vertical: true)
        }
    }

    /// A permission's status, "Allow" when `allow` is set and it is not allowed, and its Privacy & Security page.
    private func permissionRow(
        _ title: String, allowed: Bool, note: String? = nil, pane: String, error: Binding<String?>,
        requesting: Bool, allow: (() -> Void)?
    ) -> some View {
        HStack(spacing: 10) {
            Text(title).foregroundStyle(Color.orbitPrimary).fixedSize()
            Spacer()
            if allowed {
                Label("Allowed", systemImage: "checkmark.circle.fill")
                    .foregroundStyle(Color.orbitSuccess)
            } else {
                if let note {
                    Text(note).foregroundStyle(Color.orbitSecondary)
                }
                if let allow {
                    Button("Allow", action: allow)
                        .disabled(requesting)
                        .accessibilityLabel("Allow \(title)")
                }
            }
            Button("Open Settings") {
                guard let url = privacySettingsURL(pane), NSWorkspace.shared.open(url) else {
                    error.wrappedValue = "Couldn’t open Privacy & Security."
                    return
                }
                error.wrappedValue = nil
            }
            .accessibilityLabel("Open \(title) Settings")
        }
        .controlSize(.small)
        .padding(.horizontal, 14)
        .frame(height: 46)
    }

    /// Orbit Agent pushes the result as a new status.
    private func request(_ permission: AppPermissions.Permission) {
        requestingApp = true
        appError = nil
        Task {
            defer { requestingApp = false }
            do {
                try await Task.detached { [client = state.client] in
                    try client.requestPermission(permission)
                }.value
            } catch {
                appError = error.localizedDescription
            }
        }
    }

    /// Silent, and only for an agent that reports permissions. App Management is never tested here.
    private func readAutomation() {
        guard state.status?.appPermissions != nil else { return }
        Task.detached { [client = state.client] in try? client.readAutomationPermission() }
    }

    private func loadSwitch() {
        guard let remote, remote.optedIn else { return }
        enabled = (try? RemoteControlSwitch.read().enabled) ?? remote.enabled
    }

    private func setEnabled(_ value: Bool) {
        guard remote?.optedIn == true else { return }
        do {
            try RemoteControlSwitch(enabled: value).write()
            enabled = value
            error = nil
        } catch {
            self.error = "Couldn’t save the Remote Control setting."
        }
    }

    private func requestPermissions() {
        guard remote?.optedIn == true else { return }
        requesting = true
        error = nil
        Task {
            defer { requesting = false }
            do {
                try await RemoteControlHelper.requestPermissions()
            } catch {
                self.error = "Couldn’t open Orbit Remote Control Helper. Check that Remote Control is installed."
            }
        }
    }
}

private struct SettingsCard: ViewModifier {
    func body(content: Content) -> some View {
        content
            .background(Color.kitSurface, in: RoundedRectangle(cornerRadius: 12))
            .overlay(RoundedRectangle(cornerRadius: 12).strokeBorder(Color.kitSeparator))
    }
}
