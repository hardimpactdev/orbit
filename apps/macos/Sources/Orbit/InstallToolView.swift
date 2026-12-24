import OrbitCore
import SwiftUI

struct InstallToolView: View {
    private enum Mode { case search, exact, preferences }

    @Bindable var installer: ToolInstaller
    let close: () -> Void
    @State private var mode: Mode = .search
    @State private var query = ""
    @State private var scope: ToolPreferenceScope = .mac
    @State private var retry = 0

    var body: some View {
        VStack(alignment: .leading, spacing: 9) {
            HStack {
                Text(mode == .preferences ? "Manager preferences" : "Install tool")
                    .font(.kitButton)
                Spacer()
                Button("Done", action: close)
            }
            Picker("Mode", selection: $mode) {
                Text("Search").tag(Mode.search)
                Text("Exact package").tag(Mode.exact)
                Text("Managers").tag(Mode.preferences)
            }
            .labelsHidden()
            .pickerStyle(.segmented)
            .disabled(installer.saving)
            if mode != .preferences { feedback }
            Group {
                switch mode {
                case .search: search
                case .exact: exact
                case .preferences: preferences
                }
            }
            .id(retry)
        }
        .font(.system(size: 12))
        .foregroundStyle(Color.orbitPrimary)
        .controlSize(.small)
        .padding(12)
        .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
    }

    @ViewBuilder private var search: some View {
        HStack(spacing: 6) {
            KitIconImage(.search, size: 13)
            TextField("Search public packages", text: $query)
                .textFieldStyle(.plain)
                .autocorrectionDisabled()
            if !query.isEmpty {
                Button {
                    query = ""
                } label: {
                    KitIconImage(.clear, size: 14)
                }
                .buttonStyle(.plain)
                .accessibilityLabel("Clear search")
            }
        }
        .padding(7)
        .background(Color.kitSurface, in: RoundedRectangle(cornerRadius: 7))
        .task(id: query) { await installer.search(query) }

        if query.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
            hint("Search by name, or use Exact package for a tap or package ID.")
        } else if let error = installer.searchError {
            failure(error)
        } else if let results = installer.results {
            ScrollView {
                LazyVStack(alignment: .leading, spacing: 7) {
                    ForEach(results.warnings.indices, id: \.self) { index in
                        let warning = results.warnings[index]
                        Label("\(warning.manager) · \(warning.message)", systemImage: "exclamationmark.triangle")
                            .foregroundStyle(Color.orbitSecondary)
                    }
                    if results.groups.isEmpty { hint("No matches. Try Exact package or check muted managers.") }
                    ForEach(results.groups.indices, id: \.self) { index in
                        let group = results.groups[index]
                        if let option = installer.selection(in: group) {
                            result(group, option: option)
                        }
                    }
                }
            }
        } else {
            loading("Searching…")
        }
    }

    private func result(_ group: ToolSearchGroup, option: ToolSearchOption) -> some View {
        let installed = installer.installed(option)
        let action = installed ? "Installed" : (option.state == .unmanaged ? "Adopt" : "Install")
        return VStack(alignment: .leading, spacing: 6) {
            HStack {
                Text(group.name).font(.kitButton).lineLimit(1)
                if let version = option.version {
                    Text(version).foregroundStyle(Color.orbitSecondary).lineLimit(1)
                }
                Spacer(minLength: 0)
                if !option.warnings.isEmpty {
                    Label("Warning", systemImage: "exclamationmark.triangle.fill")
                        .font(.caption)
                        .padding(.horizontal, 6)
                        .padding(.vertical, 2)
                        .background(Color.orbitWarning.opacity(0.18), in: Capsule())
                        .fixedSize()
                }
            }
            if !option.warnings.isEmpty {
                Text(option.warnings.joined(separator: " · ")).font(.caption)
                    .fixedSize(horizontal: false, vertical: true)
            }
            HStack {
                Picker(
                    "Manager",
                    selection: Binding(
                        get: { option.id },
                        set: { installer.select($0, in: group) }
                    )
                ) {
                    ForEach(group.options) { item in
                        let suffix =
                            !item.activeOnNode ? " (inactive)" : (item.id == group.recommended ? " (preferred)" : "")
                        Text("\(item.manager) · \(item.package)\(suffix)")
                            .tag(item.id)
                            .disabled(!item.activeOnNode)
                    }
                }
                .labelsHidden()
                .frame(minWidth: 0, maxWidth: .infinity)
                .disabled(installer.busy || !option.activeOnNode)
                Button(action) { Task { await installer.submit(option) } }
                    .disabled(installed || !option.activeOnNode || installer.busy)
                    .fixedSize()
            }
        }
        .padding(9)
        .background(Color.kitSurface, in: RoundedRectangle(cornerRadius: 9))
    }

    private var exact: some View {
        VStack(alignment: .leading, spacing: 10) {
            if let error = installer.managerError {
                failure(error)
            } else if let managers = installer.managers {
                if managers.isEmpty {
                    hint("No active managers can install packages on this Mac.")
                } else {
                    Picker("Manager", selection: $installer.exactManager) {
                        ForEach(managers, id: \.manager) { Text($0.manager).tag($0.manager) }
                    }
                    TextField("Package ID or owner/tap/package", text: $installer.exactPackage)
                        .autocorrectionDisabled()
                    HStack {
                        Spacer()
                        Button("Install") { Task { await installer.installExact() } }
                            .disabled(installer.exactTarget == nil)
                    }
                    .buttonStyle(.borderedProminent)
                }
            } else {
                loading("Checking managers on this Mac…")
            }
        }
        .disabled(installer.busy)
        .task { await installer.loadManagers() }
    }

    @ViewBuilder private var preferences: some View {
        Picker("Scope", selection: $scope) {
            Text("This Mac").tag(ToolPreferenceScope.mac)
            Text("Fleet macOS default").tag(ToolPreferenceScope.fleet)
        }
        .labelsHidden()
        .pickerStyle(.segmented)
        .disabled(installer.saving)
        .task(id: scope) { await installer.loadPreferences(scope) }

        if let error = installer.preferenceError {
            if installer.preferences == nil {
                failure(error)
            } else {
                Text(error).foregroundStyle(Color.kitErrorText)
            }
        }
        if let preferences = installer.preferences, installer.scope == scope {
            hint(
                scope == .fleet
                    ? "Applies to Macs without an override. Muted managers stay out of search."
                    : preferences.source == .node
                        ? "This Mac has its own search preferences."
                        : "Using fleet defaults. Save changes to override them on this Mac.")
            ScrollView {
                VStack(spacing: 0) {
                    ForEach(installer.priority, id: \.self) { manager in
                        managerRow(manager)
                    }
                }
                .padding(.horizontal, 8)
            }
            .background(Color.kitSurface, in: RoundedRectangle(cornerRadius: 9))
            .disabled(installer.saving)
            HStack {
                if scope == .mac, preferences.source == .node {
                    Button("Reset to fleet default") { Task { await installer.savePreferences(reset: true) } }
                }
                Spacer()
                if installer.saving { KitStatusIcon(.working, size: 14) }
                Button(scope == .mac ? "Save for this Mac" : "Save fleet default") {
                    Task { await installer.savePreferences() }
                }
                .buttonStyle(.borderedProminent)
                .disabled(!installer.edited)
            }
            .disabled(installer.saving)
        } else if installer.preferenceError == nil {
            loading("Loading preferences…")
        }
    }

    private func managerRow(_ manager: String) -> some View {
        HStack(spacing: 12) {
            Text(manager).font(.kitButton)
            Spacer()
            Button {
                installer.move(manager, by: -1)
            } label: {
                Image(systemName: "chevron.up")
            }
            .disabled(manager == installer.priority.first)
            .accessibilityLabel("Move \(manager) up")
            Button {
                installer.move(manager, by: 1)
            } label: {
                Image(systemName: "chevron.down")
            }
            .disabled(manager == installer.priority.last)
            .accessibilityLabel("Move \(manager) down")
            Toggle(
                "Mute",
                isOn: Binding(
                    get: { installer.muted.contains(manager) },
                    set: { _ in installer.toggleMute(manager) }
                )
            )
            .toggleStyle(.checkbox)
            .accessibilityLabel("Mute \(manager) in search")
        }
        .buttonStyle(.borderless)
        .frame(height: 29)
    }

    @ViewBuilder private var feedback: some View {
        if let progress = installer.progress {
            loading(progress)
        } else if let text = installer.actionError ?? installer.confirmation {
            HStack {
                KitStatusIcon(installer.actionError == nil ? .ok : .error, size: 15)
                Text(text).fixedSize(horizontal: false, vertical: true)
                Spacer(minLength: 0)
                if installer.canResume {
                    Button("Check status") { Task { await installer.resume() } }
                }
                Button("Dismiss", action: installer.dismissFeedback)
                    .help(
                        installer.canResume ? "Stop checking status. Installation may continue on this Mac." : "Dismiss"
                    )
            }
        }
    }

    private func failure(_ text: String) -> some View {
        HStack {
            KitStatusIcon(.error, size: 15)
            Text(text).foregroundStyle(Color.kitErrorText).fixedSize(horizontal: false, vertical: true)
            Spacer(minLength: 0)
            Button("Retry") { retry += 1 }
        }
    }

    private func hint(_ text: String) -> some View {
        Text(text).foregroundStyle(Color.orbitSecondary).fixedSize(horizontal: false, vertical: true)
    }

    private func loading(_ text: String) -> some View {
        HStack {
            KitStatusIcon(.working, size: 15)
            Text(text)
        }
    }
}
