import AppKit
import OrbitCore
import SwiftUI

struct SettingsView: View {
    let state: OrbitState
    @Environment(\.appearsActive) private var active
    @State private var enabled = false
    @State private var requesting = false
    @State private var error: String?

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
                        pane: "Privacy_ScreenCapture")
                    separator
                    permissionRow(
                        "Accessibility", allowed: remote.accessibilityAllowed,
                        pane: "Privacy_Accessibility")
                }
                .background(Color.kitSurface, in: RoundedRectangle(cornerRadius: 12))
                .overlay(RoundedRectangle(cornerRadius: 12).strokeBorder(Color.kitSeparator))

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
        }
        .padding(20)
        .frame(width: 472, alignment: .leading)
        .background(Color.kitContent)
        .onChange(of: remote?.enabled, initial: true) { _, _ in loadSwitch() }
        .onChange(of: remote?.optedIn) { _, _ in loadSwitch() }
        .onChange(of: active) { _, focused in
            guard focused else { return }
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

    private func permissionRow(_ title: String, allowed: Bool, pane: String) -> some View {
        HStack(spacing: 10) {
            Text(title).foregroundStyle(Color.orbitPrimary)
            Spacer()
            if allowed {
                Label("Allowed", systemImage: "checkmark.circle.fill")
                    .foregroundStyle(Color.orbitSuccess)
            } else {
                Button("Allow", action: requestPermissions)
                    .disabled(requesting)
                    .accessibilityLabel("Allow \(title)")
            }
            Button("Open Settings") {
                guard let url = URL(string: "x-apple.systempreferences:com.apple.preference.security?\(pane)"),
                    NSWorkspace.shared.open(url)
                else {
                    error = "Couldn’t open Privacy & Security."
                    return
                }
                error = nil
            }
            .accessibilityLabel("Open \(title) Settings")
        }
        .controlSize(.small)
        .padding(.horizontal, 14)
        .frame(height: 46)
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
