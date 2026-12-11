import DesignKit
import OrbitCore
import SwiftUI

enum SetupStep: Int {
    case join = 0
    case check = 1
    case allow = 2
    case done = 3
}

/// 340 × 312 pt fixed-height onboarding window matching `tools/design-labs/lab-macos/src/components/OnboardingWindow.tsx` 1:1.
struct OnboardingView: View {
    @Bindable var state: OrbitState
    @State private var step: SetupStep = .check
    @State private var needsJoin = false
    @State private var importedFile: (filename: String, content: String)?
    @State private var connectionName = "Home Orbit"
    @State private var actionError: String?
    @State private var busy = false
    @Namespace private var stepNS
    @Environment(\.dismiss) private var dismiss

    private var visibleSteps: [(SetupStep, String)] {
        needsJoin
            ? [(.join, "Join"), (.check, "Check"), (.allow, "Allow")]
            : [(.check, "Check"), (.allow, "Allow")]
    }

    var body: some View {
        VStack(spacing: 0) {
            // 54 pt header: Orbit mark left, centred Liquid Glass steps, solid check-circle right
            HStack(spacing: 12) {
                OrbitMark(width: 17, height: 9.5)
                    .foregroundStyle(Color.orbitPrimary)
                    .frame(width: 30, height: 30)

                GlassEffectContainer(spacing: 2) {
                    HStack(spacing: 2) {
                        ForEach(Array(visibleSteps.enumerated()), id: \.offset) { idx, item in
                            let chosen = step == item.0
                            let canBack = !busy && item.0.rawValue < step.rawValue && step != .done
                            Button {
                                if canBack {
                                    withAnimation(Kit.Motion.base) { step = item.0 }
                                }
                            } label: {
                                let label = HStack(spacing: 5) {
                                    Text("\(idx + 1)")
                                        .foregroundStyle(Color.orbitTertiary)
                                        .monospacedDigit()
                                    Text(item.1)
                                        .foregroundStyle(chosen ? Color.orbitPrimary : Color.orbitSecondary)
                                }
                                .font(.system(size: 13, weight: .medium))
                                .padding(.horizontal, 9)
                                .frame(height: 30)
                                .contentShape(Capsule())
                                if chosen {
                                    label
                                        .glassEffect(.regular.interactive(), in: Capsule())
                                        .glassEffectID("onboard-step-pill", in: stepNS)
                                } else {
                                    label
                                }
                            }
                            .buttonStyle(.plain)
                        }
                    }
                }
                .frame(maxWidth: .infinity)

                doneMark
            }
            .padding(.horizontal, 12)
            .frame(height: 54)
            .overlay(alignment: .bottom) {
                hairline
            }

            // Fixed 202 pt body (centred vertically, matching OnboardingWindow.tsx)
            VStack(spacing: 0) {
                switch step {
                case .join:
                    joinBody
                case .check:
                    checkBody
                case .allow:
                    allowBody
                case .done:
                    doneBody
                }
            }
            .frame(height: 202)
            .frame(maxWidth: .infinity)

            // 54 pt footer
            HStack(spacing: 8) {
                HStack(spacing: 8) {
                    if step == .join && importedFile == nil {
                        KitStatusIcon(.working, size: 13)
                    }
                    Text(footerStatus)
                        .font(.system(size: 12))
                        .foregroundStyle(Color.orbitSecondary)
                        .lineLimit(1)
                }
                .padding(.leading, 3)
                Spacer()
                footerActions
            }
            .padding(.horizontal, 12)
            .frame(height: 54)
            .overlay(alignment: .top) {
                hairline
            }
        }
        .frame(width: 340, height: 312)
        .background(Color.kitContent)
        .task {
            await probeGateway()
        }
    }

    private var doneMark: some View {
        ZStack {
            if step == .done {
                Circle()
                    .stroke(Color.orbitSuccess.opacity(0.3), lineWidth: 2.5)
                    .frame(width: 19, height: 19)
                Circle()
                    .fill(Color.orbitSuccess)
                    .frame(width: 16.5, height: 16.5)
                Path { p in
                    p.move(to: CGPoint(x: 11.4, y: 15.2))
                    p.addLine(to: CGPoint(x: 13.9, y: 17.7))
                    p.addLine(to: CGPoint(x: 18.6, y: 12.5))
                }
                .stroke(Color.white, style: StrokeStyle(lineWidth: 1.9, lineCap: .round, lineJoin: .round))
            } else {
                KitIconImage(.done, size: 18)
                    .foregroundStyle(Color.orbitTertiary)
            }
        }
        .frame(width: 30, height: 30)
    }

    // MARK: - Step Bodies

    @ViewBuilder
    private var joinBody: some View {
        if let file = importedFile {
            VStack(spacing: 0) {
                factRow(source: .kit(.copy), title: "File", value: file.filename)
                hairline
                HStack(spacing: 8) {
                    OrbitTile(source: .kit(.globe)).frame(width: 32)
                    Text("Name")
                        .font(.system(size: 13))
                        .foregroundStyle(Color.orbitPrimary)
                    Spacer()
                    TextField("Home Orbit", text: $connectionName)
                        .textFieldStyle(.plain)
                        .multilineTextAlignment(.trailing)
                        .font(.system(size: 13))
                        .foregroundStyle(Color.orbitPrimary)
                        .padding(.horizontal, 8)
                        .frame(width: 150, height: 26)
                        .background(RoundedRectangle(cornerRadius: 7, style: .continuous).fill(Color.kitTile))
                }
                .padding(.horizontal, 12)
                .frame(height: 50)

                if let actionError {
                    Text(actionError)
                        .font(.system(size: 11))
                        .foregroundStyle(Color.kitErrorText)
                        .padding(.top, 8)
                }
            }
        } else {
            hero(
                icon: .warning,
                iconColor: .orbitWarning,
                title: "Can't reach gateway.orbit",
                detail: "Import a WireGuard configuration to join your Orbit network. Orbit runs the tunnel itself."
            )
        }
    }

    @ViewBuilder
    private var checkBody: some View {
        if let who = state.whoami {
            VStack(spacing: 0) {
                factRow(source: .kit(.desktop), title: "Node", value: who.node)
                hairline
                factRow(source: .kit(.globe), title: "IP address", value: who.ip)
                hairline
                factRow(source: .kit(.info), title: "macOS", value: state.macOSVersionString)
                hairline
                factRow(source: .kit(.lock), title: "User", value: NSUserName())
            }
        } else {
            hero(
                icon: .warning,
                iconColor: .orbitWarning,
                title: state.checkError ?? "Checking gateway.orbit…",
                detail: state.checkError?.contains("/nodes/whoami") == true
                    ? "Update the Orbit Gateway to enable /api/v1/nodes/whoami, then try again."
                    : "Add this Mac's IP address to a node on the Gateway, then try again."
            )
        }
    }

    private var allowBody: some View {
        VStack(spacing: 8) {
            hero(
                icon: .lock,
                iconColor: .orbitSecondary,
                title: "Allow Orbit to run in the background",
                detail: "The Orbit agent runs before you log in, so Orbit can keep this Mac up to date. macOS asks you to allow it in System Settings."
            )
            if let actionError {
                Text(actionError)
                    .font(.system(size: 11))
                    .foregroundStyle(Color.kitErrorText)
                    .padding(.horizontal, 20)
            }
        }
    }

    private var doneBody: some View {
        VStack(spacing: 0) {
            ZStack {
                Circle()
                    .stroke(Color.orbitSuccess.opacity(0.3), lineWidth: 4.5)
                    .frame(width: 37, height: 37)
                Circle()
                    .fill(Color.orbitSuccess)
                    .frame(width: 32, height: 32)
                Path { p in
                    p.move(to: CGPoint(x: 15.4, y: 22.4))
                    p.addLine(to: CGPoint(x: 20.0, y: 27.0))
                    p.addLine(to: CGPoint(x: 28.6, y: 17.5))
                }
                .stroke(Color.white, style: StrokeStyle(lineWidth: 3.0, lineCap: .round, lineJoin: .round))
            }
            .frame(width: 44, height: 44)

            Text("\(state.whoami?.node ?? "This Mac") is enrolled")
                .font(.system(size: 13, weight: .semibold))
                .foregroundStyle(Color.orbitPrimary)
                .padding(.top, 16)
            Text("Orbit now lives in your menu bar.")
                .font(.system(size: 12))
                .foregroundStyle(Color.orbitSecondary)
                .padding(.top, 6)
        }
        .multilineTextAlignment(.center)
        .padding(.horizontal, 32)
    }

    // MARK: - Footer

    private var footerStatus: String {
        switch step {
        case .join:
            importedFile == nil ? "Waiting for gateway.orbit…" : ""
        case .check:
            state.gatewayReachable == true ? "Connected to gateway.orbit" : "Checking gateway.orbit…"
        case .allow, .done:
            ""
        }
    }

    @ViewBuilder
    private var footerActions: some View {
        switch step {
        case .join:
            if let file = importedFile {
                secondaryButton("Cancel", disabled: busy) {
                    importedFile = nil
                    actionError = nil
                }
                primaryButton("Save and Connect", disabled: connectionName.trimmingCharacters(in: .whitespaces).isEmpty || busy) {
                    let slug = connectionName
                        .lowercased()
                        .replacingOccurrences(of: " ", with: "-")
                        .filter { $0.isASCII && ($0.isLetter || $0.isNumber || $0 == "-") }
                    let id = slug.isEmpty ? "orbit" : String(slug.prefix(32))
                    Task {
                        busy = true
                        defer { busy = false }
                        do {
                            _ = try await state.readyDaemon()
                            try await state.importAndConnectNetwork(id: id, name: connectionName, config: file.content)
                            actionError = nil
                            await probeGateway()
                        } catch {
                            actionError = error.localizedDescription
                        }
                    }
                }
            } else {
                primaryButton("Import Config…") {
                    if let picked = state.pickWireGuardConfigFile() {
                        importedFile = picked
                        let base = (picked.filename as NSString).deletingPathExtension
                        if !base.isEmpty { connectionName = base }
                    }
                }
            }

        case .check:
            if state.whoami != nil {
                primaryButton("Continue") {
                    withAnimation(Kit.Motion.base) { step = .allow }
                }
            } else {
                secondaryButton(busy ? "Checking…" : "Try Again", disabled: busy) {
                    Task { await probeGateway() }
                }
            }

        case .allow:
            secondaryButton("Back", disabled: busy) {
                withAnimation(Kit.Motion.base) { step = .check }
            }
            primaryButton("Allow", disabled: busy) {
                Task {
                    busy = true
                    defer { busy = false }
                    do {
                        try await state.enrollAndStartDaemon()
                        actionError = nil
                        withAnimation(Kit.Motion.base) { step = .done }
                    } catch {
                        actionError = error.localizedDescription
                    }
                }
            }

        case .done:
            primaryButton("Done") {
                state.showingOnboardingDone = false
                dismiss()
            }
        }
    }

    // MARK: - Helpers

    private var hairline: some View {
        Rectangle().fill(Color.kitSeparator).frame(height: 0.5)
    }

    private func probeGateway() async {
        busy = true
        defer { busy = false }
        await state.checkGateway()
        if state.gatewayReachable == false {
            needsJoin = true
            step = .join
        } else {
            if step == .join || step == .check {
                needsJoin = false
            }
            step = .check
        }
    }

    private func factRow(source: OrbitTile.Source, title: String, value: String) -> some View {
        HStack(spacing: 8) {
            OrbitTile(source: source).frame(width: 32)
            Text(title)
                .font(.system(size: 13))
                .foregroundStyle(Color.orbitPrimary)
            Spacer()
            Text(value)
                .font(.system(size: 13).monospacedDigit())
                .foregroundStyle(Color.orbitSecondary)
        }
        .padding(.horizontal, 12)
        .frame(height: 50)
    }

    private func hero(icon: KitIcon, iconColor: Color, title: String, detail: String) -> some View {
        VStack(spacing: 0) {
            ZStack {
                RoundedRectangle(cornerRadius: 10, style: .continuous)
                    .fill(Color.kitTile)
                    .frame(width: 44, height: 44)
                KitIconImage(icon, size: 20)
                    .foregroundStyle(iconColor)
            }
            Text(title)
                .font(.system(size: 13, weight: .semibold))
                .foregroundStyle(Color.orbitPrimary)
                .multilineTextAlignment(.center)
                .padding(.top, 16)
            Text(detail)
                .font(.system(size: 12))
                .foregroundStyle(Color.orbitSecondary)
                .multilineTextAlignment(.center)
                .padding(.top, 6)
        }
        .padding(.horizontal, 32)
    }

    private func primaryButton(_ title: String, disabled: Bool = false, action: @escaping () -> Void) -> some View {
        Button(action: action) {
            Text(title)
                .font(.system(size: 12, weight: .medium))
                .foregroundStyle(disabled ? Color.orbitTertiary : Color.kitOnInk)
                .padding(.horizontal, 16)
                .frame(height: 30)
                .background(Capsule().fill(disabled ? Color.kitTile : Color.kitInk))
        }
        .buttonStyle(.plain)
        .disabled(disabled)
    }

    private func secondaryButton(_ title: String, disabled: Bool = false, action: @escaping () -> Void) -> some View {
        Button(action: action) {
            Text(title)
                .font(.system(size: 12, weight: .medium))
                .foregroundStyle(Color.orbitPrimary)
                .padding(.horizontal, 16)
                .frame(height: 30)
                .background(
                    Capsule()
                        .fill(Color.kitRaised)
                        .overlay(Capsule().strokeBorder(Color.kitBorder, lineWidth: 0.5))
                )
        }
        .buttonStyle(.plain)
        .disabled(disabled)
    }
}
