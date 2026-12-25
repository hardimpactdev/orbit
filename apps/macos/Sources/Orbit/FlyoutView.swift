import AppKit
import OrbitCore
import SwiftUI

enum FlyoutTab: String, CaseIterable, Identifiable {
    case overview = "Overview"
    case tools = "Tools"
    case processes = "Processes"
    case activity = "Activity"

    var id: String { rawValue }
}

private enum StatusKind {
    case ok, offline, attention, updating, connecting
}

/// The viewer banner adds 34 pt above the standard 352 × 411 pt panel.
struct FlyoutView: View {
    @Bindable var state: OrbitState
    @State private var tab: FlyoutTab = .overview
    @State private var showingInstaller = false
    @State private var confirmQuitApps: [ToolItem] = []
    @State private var pendingUpgradeNames: [String] = []
    @State private var copiedField: String?
    @Environment(\.openWindow) private var openWindow

    var body: some View {
        ZStack {
            VStack(spacing: 0) {
                // Single 54 pt top bar: fitted Liquid Glass pill tabs + "…" toolbar menu.
                HStack(spacing: 12) {
                    LiquidGlassTabs(selection: $tab)
                        .frame(maxWidth: .infinity, alignment: .leading)
                    KitToolbarGroup {
                        KitToolbarMenu {
                            menuItems
                        }
                    }
                }
                .padding(.horizontal, 12)
                .frame(height: 54)
                .overlay(alignment: .bottom) {
                    hairline
                }

                if let viewer = state.viewer {
                    HStack(spacing: 8) {
                        Circle().fill(.red).frame(width: 8, height: 8)
                        Text("Viewed by \(viewer)")
                            .font(.kitButton)
                            .foregroundStyle(Color.orbitPrimary)
                            .lineLimit(1)
                            .truncationMode(.middle)
                    }
                    .padding(.horizontal, 14)
                    .frame(maxWidth: .infinity, minHeight: 34, alignment: .leading)
                    .background(Color.red.opacity(0.08))
                    .overlay(alignment: .bottom) { hairline }
                }

                // Overview fits the exact panel height with no scrolling or bottom void;
                // Tools, Processes, and Activity scroll inside the same frame.
                if tab == .overview {
                    VStack(alignment: .leading, spacing: 0) {
                        overviewContent
                    }
                    .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .top)
                } else if tab == .tools && showingInstaller {
                    InstallToolView(installer: state.installer) {
                        showingInstaller = false
                    }
                } else {
                    if tab == .tools, let error = state.upgradeError {
                        upgradeErrorBanner(error)
                        hairline
                    }
                    ScrollView {
                        VStack(alignment: .leading, spacing: 0) {
                            switch tab {
                            case .tools:
                                toolsContent
                            case .processes:
                                processesContent
                            case .activity:
                                activityContent
                            case .overview:
                                EmptyView()
                            }
                        }
                    }
                    .scrollIndicators(.never)
                }
            }
            .frame(width: 352, height: state.viewer == nil ? 411 : 445)
            .background(Color.kitContent)

            if !confirmQuitApps.isEmpty {
                confirmQuitOverlay
            }
        }
        .task {
            state.startSync()
        }
    }

    // MARK: - "…" Toolbar Menu (matches OrbitFlyout.tsx)

    @ViewBuilder
    private var menuItems: some View {
        if tab == .tools {
            Button("Update All") {
                requestUpdate(state.outdatedTools.map(\.upgradeTarget))
            }
            .disabled(!state.daemonRunning || state.outdatedTools.isEmpty || state.isUpdating)
            Button("Check for Updates") {
                Task { await state.scanTools(manual: true) }
            }
            Divider()
        } else if tab == .overview {
            Section("Network") {
                if let nets = state.status?.networks, !nets.isEmpty {
                    ForEach(nets) { net in
                        Button {
                            Task {
                                if !net.active { await state.connectNetwork(net) }
                            }
                        } label: {
                            if net.active {
                                Label(net.name, systemImage: "checkmark")
                            } else {
                                Text(net.name)
                            }
                        }
                    }
                    if state.activeNetwork != nil {
                        Button("Disconnect") {
                            Task { await state.disconnectNetwork() }
                        }
                    }
                }
                Button("Add Network…") {
                    openWindow(id: "onboarding")
                    NSApp.activate(ignoringOtherApps: true)
                }
            }
            Divider()
        } else {
            Button("Check for Updates") {
                Task { await state.scanTools(manual: true) }
            }
            Divider()
        }

        Button {
            Task { await state.setAutoMaintain(!state.autoMaintain) }
        } label: {
            if state.autoMaintain {
                Label("Automatic Maintenance", systemImage: "checkmark")
            } else {
                Text("Automatic Maintenance")
            }
        }

        Divider()

        Button("Settings…") {
            openWindow(id: "settings")
            NSApp.activate()
        }
        .keyboardShortcut(",")

        Button("Orbit Setup…") {
            openWindow(id: "onboarding")
            NSApp.activate(ignoringOtherApps: true)
        }
        Text("Orbit Agent \(state.status?.version ?? "offline")")
        Button("Quit Orbit") {
            NSApp.terminate(nil)
        }
        .keyboardShortcut("q")
    }

    // MARK: - Overview Tab (matches OverviewTab.tsx)

    @ViewBuilder
    private var overviewContent: some View {
        // Resources row: equal, airy spacing across all 4 stats (Status, CPU, Mem, Disk)
        HStack(spacing: 0) {
            statusStat
            Spacer(minLength: 12)
            meterRing("CPU", value: state.status?.metrics?.cpuPct ?? 0)
            Spacer(minLength: 12)
            meterRing("Mem", value: state.status?.metrics?.memPct ?? 0)
            Spacer(minLength: 12)
            meterRing("Disk", value: state.status?.metrics?.diskPct ?? 0)
        }
        .padding(.vertical, 12)
        .padding(.horizontal, 14)

        hairline

        VStack(spacing: 0) {
            factRow(
                leading: { OrbitTile(source: .orbit) },
                title: "Orbit",
                value: orbitNetworkValue,
                copyable: false
            )
            hairline
            factRow(
                leading: { OrbitTile(source: .kit(.desktop)) },
                title: "Node",
                value: state.status?.node ?? "Not enrolled",
                copyable: state.status != nil
            )
            hairline
            factRow(
                leading: { OrbitTile(source: .kit(.globe)) },
                title: "IP address",
                value: state.status?.ip ?? "—",
                copyable: state.status?.ip != nil
            )
            hairline
            factRow(
                leading: { OrbitTile(source: .kit(.info)) },
                title: "macOS",
                value: state.status?.osVersion ?? state.macOSVersionString,
                copyable: true
            )
            hairline
            countRow(
                icon: .hero("wrench-screwdriver"),
                title: "Tools",
                count: state.tools.count,
                pending: state.outdatedTools.count
            ) {
                tab = .tools
            }
            hairline
            countRow(
                icon: .hero("server-stack"),
                title: "Processes",
                count: state.processes.count,
                pending: 0
            ) {
                tab = .processes
            }
        }
    }

    private var orbitNetworkValue: String {
        if state.connectingNetworkId != nil { return "Connecting…" }
        if let active = state.activeNetwork {
            return state.isOnline ? active.name : "Can't reach gateway.orbit"
        }
        if state.isOnline { return "Connected" }
        return "Not connected"
    }

    private var currentStatus: StatusKind {
        if state.connectingNetworkId != nil { return .connecting }
        if !state.daemonRunning || !state.isOnline { return .offline }
        if state.isUpdating { return .updating }
        return .ok
    }

    private var statusStat: some View {
        let kind = currentStatus
        let (color, label): (Color, String) = switch kind {
        case .connecting: (.orbitSecondary, "Connecting")
        case .offline: (.orbitWarning, "Offline")
        case .attention: (.orbitWarning, "Attention")
        case .updating: (.orbitSecondary, "Updating")
        case .ok: (.orbitSuccess, "OK")
        }

        return HStack(spacing: 8) {
            // 26 pt status light matching OverviewTab.tsx: outer translucent rim meets inner filled disc.
            ZStack {
                Circle()
                    .stroke(color.opacity(0.3), lineWidth: 2.7)
                    .frame(width: 21.6, height: 21.6)
                Circle()
                    .fill(color)
                    .frame(width: 19, height: 19)

                switch kind {
                case .ok:
                    Path { p in
                        p.move(to: CGPoint(x: 9.1, y: 13.2))
                        p.addLine(to: CGPoint(x: 11.8, y: 15.9))
                        p.addLine(to: CGPoint(x: 16.9, y: 10.3))
                    }
                    .stroke(Color.white, style: StrokeStyle(lineWidth: 2.0, lineCap: .round, lineJoin: .round))
                case .offline, .attention:
                    // Dark exclamation mark on yellow — never white!
                    ZStack {
                        RoundedRectangle(cornerRadius: 1.1)
                            .fill(Color.black.opacity(0.78))
                            .frame(width: 2.2, height: 6.2)
                            .offset(y: -2.0)
                        Circle()
                            .fill(Color.black.opacity(0.78))
                            .frame(width: 2.6, height: 2.6)
                            .offset(y: 4.1)
                    }
                case .updating, .connecting:
                    EmptyView()
                }
            }
            .frame(width: 26, height: 26)

            VStack(alignment: .leading, spacing: 0) {
                Text("Status")
                    .font(.system(size: 11))
                    .foregroundStyle(Color.orbitSecondary)
                Text(label)
                    .font(.system(size: 13))
                    .foregroundStyle(Color.orbitPrimary)
                    .lineLimit(1)
            }
            .frame(minWidth: 38, alignment: .leading)
        }
    }

    private func meterRing(_ label: String, value: Int) -> some View {
        let high = value >= 85
        let color = high ? Color.orbitWarning : Color.orbitMeter
        return HStack(spacing: 7) {
            ZStack {
                Circle()
                    .stroke(Color.kitTile, lineWidth: 2.2)
                Circle()
                    .trim(from: 0, to: CGFloat(min(max(value, 0), 100)) / 100.0)
                    .stroke(color, style: StrokeStyle(lineWidth: 2.2, lineCap: .round))
                    .rotationEffect(.degrees(-90))
            }
            .frame(width: 17.5, height: 17.5)

            VStack(alignment: .leading, spacing: 0) {
                Text(label)
                    .font(.system(size: 11))
                    .foregroundStyle(Color.orbitSecondary)
                Text("\(value)%")
                    .font(.system(size: 13).monospacedDigit())
                    .foregroundStyle(high ? Color.orbitWarning : Color.orbitPrimary)
            }
        }
    }

    // MARK: - Tools Tab (matches ToolsTab.tsx)

    private func upgradeErrorBanner(_ message: String) -> some View {
        let detail = Text(message)
            .font(.system(size: 12))
            .foregroundStyle(Color.orbitPrimary)
            .fixedSize(horizontal: false, vertical: true)
            .textSelection(.enabled)
        return HStack(alignment: .top, spacing: 8) {
            KitStatusIcon(.error, size: 16)
            VStack(alignment: .leading, spacing: 3) {
                Text("Update failed")
                    .font(.system(size: 13, weight: .semibold))
                    .foregroundStyle(Color.kitErrorText)
                ViewThatFits(in: .vertical) {
                    detail
                    ScrollView { detail }
                }
                .frame(maxHeight: 90, alignment: .topLeading)
                .fixedSize(horizontal: false, vertical: true)
            }
            .frame(maxWidth: .infinity, alignment: .leading)
            Button("Dismiss", action: state.dismissUpgradeError)
                .controlSize(.small)
        }
        .padding(12)
        .background(Color.kitSurface)
    }

    @ViewBuilder
    private var toolsContent: some View {
        Button {
            showingInstaller = true
        } label: {
            rowItem(
                leading: { OrbitTile(source: .kit(.search)) },
                title: "Install tool",
                detail: state.installer.progress ?? (state.installer.canResume ? "Check installation status" : nil)
            ) {
                Image(systemName: "chevron.right")
                    .font(.caption.bold())
                    .foregroundStyle(Color.orbitSecondary)
            }
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        hairline
        if state.tools.isEmpty {
            if !state.daemonRunning {
                emptyLine("Start Orbit Agent to view tools.")
            } else if !state.isOnline {
                emptyLine("Connecting to the Hub…")
            } else {
                emptyLine("No adopted tools yet.")
            }
        } else {
            if !state.outdatedTools.isEmpty {
                let conflicts = state.conflictingToolIDs
                sectionLabel("Updates", first: true)
                ForEach(Array(state.outdatedTools.enumerated()), id: \.element.id) { idx, tool in
                    if idx > 0 { hairline }
                    let busy = state.updatingTools.contains(tool.upgradeTarget)
                    let version = busy ? "Updating to \(tool.latest)…" : "\(tool.current) → \(tool.latest)"
                    rowItem(
                        leading: { ToolIconTile(name: tool.name, kind: tool.kind) },
                        title: tool.name,
                        detail: "\(tool.kindLabel) · \(version)"
                    ) {
                        if conflicts.contains(tool.id) {
                            HStack(spacing: 4) {
                                KitIconImage(.warning, size: 12)
                                    .foregroundStyle(Color.orbitWarning)
                                Text("Duplicate")
                                    .font(.system(size: 11))
                                    .foregroundStyle(Color.orbitPrimary)
                            }
                            .fixedSize()
                            .help("Installed with multiple package managers")
                        }
                        if busy {
                            KitStatusIcon(.working, size: 16)
                                .frame(width: 28, height: 28)
                        } else {
                            OrbitIconButton(
                                icon: .hero("arrow-down-circle"),
                                help: "Update \(tool.name) (\(tool.kindLabel))",
                                disabled: !state.daemonRunning
                            ) {
                                requestUpdate([tool.upgradeTarget])
                            }
                        }
                    }
                }
            }

            if !state.installedTools.isEmpty {
                sectionLabel("Installed", first: state.outdatedTools.isEmpty)
                ForEach(Array(state.installedTools.enumerated()), id: \.element.id) { idx, tool in
                    if idx > 0 { hairline }
                    rowItem(
                        leading: { ToolIconTile(name: tool.name, kind: tool.kind, installed: !tool.current.isEmpty) },
                        title: tool.name,
                        detail: tool.installedDetail
                    ) {
                        if let failure = tool.failure {
                            HStack(spacing: 4) {
                                KitIconImage(.warning, size: 12)
                                    .foregroundStyle(Color.orbitWarning)
                                Text("Failed")
                                    .font(.system(size: 11))
                                    .foregroundStyle(Color.orbitPrimary)
                            }
                            .fixedSize()
                            .help(failure)
                        }
                    }
                }
            }
        }
    }

    // MARK: - Processes Tab (matches ProcessesTab.tsx)

    @ViewBuilder
    private var processesContent: some View {
        if state.processes.isEmpty {
            if !state.daemonRunning {
                emptyLine("Start Orbit Agent to view processes.")
            } else if !state.isOnline {
                emptyLine("Connecting to the Hub…")
            } else {
                emptyLine("No adopted processes yet.")
            }
        } else {
            let sorted = state.processes.sorted { $0.name.localizedCaseInsensitiveCompare($1.name) == .orderedAscending }
            ForEach(Array(sorted.enumerated()), id: \.element.id) { idx, proc in
                if idx > 0 { hairline }
                let busy = state.busyProcesses.contains(proc.label)
                let running = proc.status == "running"
                rowItem(
                    leading: { BrandProcessTile(name: proc.name) },
                    title: proc.name,
                    detail: running ? (proc.pid.map { "Running · pid \($0)" } ?? "Running") : "Stopped"
                ) {
                    if busy {
                        KitStatusIcon(.working, size: 16)
                    } else if running {
                        HStack(spacing: 2) {
                            OrbitIconButton(icon: .kit(.sync), help: "Restart \(proc.name)") {
                                Task { await state.controlProcess(proc, action: "restart") }
                            }
                            OrbitIconButton(icon: .kit(.stop), help: "Stop \(proc.name)") {
                                Task { await state.controlProcess(proc, action: "stop") }
                            }
                        }
                    } else {
                        OrbitIconButton(icon: .kit(.play), help: "Start \(proc.name)") {
                            Task { await state.controlProcess(proc, action: "start") }
                        }
                    }
                }
            }
        }
    }

    // MARK: - Activity Tab (matches ActivityTab.tsx)

    @ViewBuilder
    private var activityContent: some View {
        let items = state.status?.activity ?? []
        if items.isEmpty {
            emptyLine("No activity yet.")
        } else {
            sectionLabel("Today", first: true)
            ForEach(Array(items.enumerated()), id: \.element.id) { idx, item in
                if idx > 0 { hairline }
                rowItem(
                    leading: {
                        if item.status == "error" {
                            OrbitTile(source: .kit(.clear), color: .kitErrorText)
                        } else {
                            switch item.kind {
                            case "scan": OrbitTile(source: .kit(.search))
                            case "update": OrbitTile(source: .hero("arrow-down-circle"))
                            case "restart": OrbitTile(source: .kit(.sync))
                            case "reconnect": OrbitTile(source: .kit(.desktop))
                            default: OrbitTile(source: .kit(.done))
                            }
                        }
                    },
                    title: item.title,
                    detail: item.detail
                ) {
                    EmptyView()
                }
            }
        }
    }

    // MARK: - ConfirmQuit Dialog (matches ConfirmQuit.tsx)

    private var confirmQuitOverlay: some View {
        let names = confirmQuitApps.map(\.name).joined(separator: ", ")
        return ZStack {
            Color.black.opacity(0.35)
                .onTapGesture { confirmQuitApps = [] }
            VStack(spacing: 0) {
                HStack(spacing: 8) {
                    ForEach(confirmQuitApps) { app in
                        ToolIconTile(name: app.name, kind: app.kind)
                            .scaleEffect(1.35)
                    }
                }
                Text("Update \(names)?")
                    .font(.system(size: 13, weight: .semibold))
                    .foregroundStyle(Color.orbitPrimary)
                    .multilineTextAlignment(.center)
                    .padding(.top, 18)
                Text(confirmQuitApps.count == 1
                    ? "Save your work and make sure the app is closed before updating."
                    : "Save your work and make sure these apps are closed before updating.")
                    .font(.system(size: 12))
                    .foregroundStyle(Color.orbitSecondary)
                    .multilineTextAlignment(.center)
                    .padding(.top, 6)
                HStack(spacing: 8) {
                    Button {
                        confirmQuitApps = []
                        pendingUpgradeNames = []
                    } label: {
                        Text("Cancel")
                            .font(.system(size: 12, weight: .medium))
                            .foregroundStyle(Color.orbitPrimary)
                            .frame(maxWidth: .infinity)
                            .frame(height: 30)
                            .background(
                                Capsule()
                                    .fill(Color.kitRaised)
                                    .overlay(Capsule().strokeBorder(Color.kitBorder, lineWidth: 0.5))
                            )
                    }
                    .buttonStyle(.plain)

                    Button {
                        let namesToRun = pendingUpgradeNames
                        confirmQuitApps = []
                        pendingUpgradeNames = []
                        Task { await state.upgrade(names: namesToRun) }
                    } label: {
                        Text("Update")
                            .font(.system(size: 12, weight: .medium))
                            .foregroundStyle(Color.kitOnInk)
                            .frame(maxWidth: .infinity)
                            .frame(height: 30)
                            .background(Capsule().fill(Color.kitInk))
                    }
                    .buttonStyle(.plain)
                }
                .padding(.top, 18)
            }
            .padding(20)
            .frame(maxWidth: 304)
            .background(
                RoundedRectangle(cornerRadius: 14, style: .continuous)
                    .fill(Color.kitSurface)
                    .overlay(
                        RoundedRectangle(cornerRadius: 14, style: .continuous)
                            .strokeBorder(Color.kitSeparator, lineWidth: 0.5)
                    )
            )
            .shadow(color: .black.opacity(0.35), radius: 20, y: 10)
        }
    }

    // MARK: - Row Primitives (exact `kit.tsx` metrics: 50 pt single-line row, 32 pt leading col)

    private func requestUpdate(_ targets: [String]) {
        let quitNeeded = state.outdatedTools.filter { $0.needsQuit && targets.contains($0.upgradeTarget) }
        if !quitNeeded.isEmpty {
            confirmQuitApps = quitNeeded
            pendingUpgradeNames = targets
        } else {
            Task { await state.upgrade(names: targets) }
        }
    }

    private var hairline: some View {
        Rectangle().fill(Color.kitSeparator).frame(height: 0.5)
    }

    private func sectionLabel(_ title: String, first: Bool) -> some View {
        Text(title)
            .font(.system(size: 11, weight: .semibold))
            .foregroundStyle(Color.orbitSecondary)
            .padding(.leading, 15)
            .padding(.top, first ? 12 : 24)
            .padding(.bottom, 4)
    }

    private func emptyLine(_ text: String) -> some View {
        Text(text)
            .font(.system(size: 12))
            .foregroundStyle(Color.orbitSecondary)
            .frame(maxWidth: .infinity)
            .padding(.top, 64)
    }

    private func factRow<Leading: View>(
        @ViewBuilder leading: () -> Leading,
        title: String,
        value: String,
        copyable: Bool
    ) -> some View {
        let leadingView = leading()
        let isCopied = copiedField == title
        return HoverRow(interactive: copyable) {
            if copyable {
                NSPasteboard.general.clearContents()
                NSPasteboard.general.setString(value, forType: .string)
                copiedField = title
                Task {
                    try? await Task.sleep(for: .milliseconds(1200))
                    if copiedField == title { copiedField = nil }
                }
            }
        } content: {
            HStack(spacing: 8) {
                leadingView
                    .frame(width: 32)
                Text(title)
                    .font(.system(size: 13))
                    .foregroundStyle(Color.orbitPrimary)
                Spacer(minLength: 8)
                Text(isCopied ? "Copied" : value)
                    .font(.system(size: 13).monospacedDigit())
                    .foregroundStyle(isCopied ? Color.orbitPrimary : Color.orbitSecondary)
                    .lineLimit(1)
            }
            .padding(.horizontal, 12)
            .frame(height: 50)
        }
    }

    private func countRow(
        icon: OrbitTile.Source,
        title: String,
        count: Int,
        pending: Int,
        action: @escaping () -> Void
    ) -> some View {
        HoverRow(interactive: true, action: action) {
            HStack(spacing: 8) {
                OrbitTile(source: icon)
                    .frame(width: 32)
                Text(title)
                    .font(.system(size: 13))
                    .foregroundStyle(Color.orbitPrimary)
                Spacer(minLength: 8)
                HStack(spacing: 6) {
                    Text("\(count)")
                    if pending > 0 {
                        Text("/").foregroundStyle(Color.orbitTertiary)
                        HStack(spacing: 4) {
                            KitIconImage(named: "arrow-down-circle", size: 11)
                            Text("\(pending)")
                        }
                    }
                }
                .font(.system(size: 13).monospacedDigit())
                .foregroundStyle(Color.orbitSecondary)
            }
            .padding(.horizontal, 12)
            .frame(height: 50)
        }
    }

    private func rowItem<Leading: View, Trailing: View>(
        @ViewBuilder leading: () -> Leading,
        title: String,
        detail: String?,
        @ViewBuilder trailing: () -> Trailing
    ) -> some View {
        HStack(spacing: 8) {
            leading()
                .frame(width: 32)
            VStack(alignment: .leading, spacing: 2) {
                Text(title)
                    .font(.system(size: 13))
                    .foregroundStyle(Color.orbitPrimary)
                    .lineLimit(1)
                if let detail, !detail.isEmpty {
                    Text(detail)
                        .font(.system(size: 11).monospacedDigit())
                        .foregroundStyle(Color.orbitSecondary)
                        .lineLimit(1)
                }
            }
            Spacer(minLength: 6)
            trailing()
        }
        .padding(.horizontal, 12)
        .padding(.vertical, 12)
    }
}

private struct HoverRow<Content: View>: View {
    let interactive: Bool
    let action: () -> Void
    @ViewBuilder let content: () -> Content
    @State private var hovering = false

    var body: some View {
        if interactive {
            Button(action: action) {
                content()
                    .background(hovering ? Color.kitHover : .clear)
                    .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .onHover { hovering = $0 }
        } else {
            content()
        }
    }
}

/// Fitted-width macOS 26 Liquid Glass tabs matching `GlassSegmented(..., bare: true, fit: true)`.
private struct LiquidGlassTabs: View {
    @Binding var selection: FlyoutTab
    @Namespace private var ns
    @State private var hovered: FlyoutTab?

    var body: some View {
        GlassEffectContainer(spacing: 2) {
            HStack(spacing: 2) {
                ForEach(FlyoutTab.allCases) { item in
                    let chosen = selection == item
                    Button {
                        withAnimation(Kit.Motion.base) {
                            selection = item
                        }
                    } label: {
                        let label = Text(item.rawValue)
                            .font(.system(size: 13, weight: .medium))
                            .foregroundStyle(chosen || hovered == item ? Color.orbitPrimary : Color.orbitSecondary)
                            .padding(.horizontal, 9)
                            .frame(height: 30)
                            .contentShape(Capsule())
                        if chosen {
                            label
                                .glassEffect(.regular.interactive(), in: Capsule())
                                .glassEffectID("orbit-tab-pill", in: ns)
                        } else {
                            label
                        }
                    }
                    .buttonStyle(.plain)
                    .onHover { hovered = $0 ? item : (hovered == item ? nil : hovered) }
                }
            }
        }
    }
}
