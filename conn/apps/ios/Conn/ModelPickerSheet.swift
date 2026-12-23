import SwiftUI
import UIKit

extension FfiModelPickerRow {
    var details: [String] {
        [subtitle.isEmpty ? nil : subtitle, updateHint].compactMap { $0 }
    }

    var accessibilityLabel: String {
        let name = [label, version].compactMap { $0 }.joined(separator: " ")
        return ([name] + details).joined(separator: ", ")
    }
}

struct ModelPickerDraft {
    var query = ""
    var useDefault = false
    private(set) var pending: (instanceId: String, model: String)?
    private(set) var optionChanges: [String: String] = [:]

    func hasChanges(in picker: FfiModelPicker?) -> Bool {
        useDefault || (pending != nil && (picker?.hasPending == true || !optionChanges.isEmpty))
    }

    mutating func choose(_ row: FfiModelPickerRow) {
        query = ""
        // Keep a checked release pinned even if the family advances before Save.
        guard !row.selected else { return }
        optionChanges = [:]
        pending = (row.instanceId, row.model)
    }

    mutating func set(_ control: FfiModelControl, to value: String, for row: FfiModelPickerRow) {
        pending = (row.instanceId, row.model)
        optionChanges[control.id] = value == control.current ? nil : value
    }
}

@MainActor
enum ModelPickerDestination {
    case thread(String)
    case new(ComposerDraft)

    var target: FfiModelPickerTarget {
        switch self {
        case let .thread(id): .thread(threadId: id)
        case let .new(composer): composer.pickerTarget
        }
    }

    var canReset: Bool {
        guard case let .new(composer) = self else { return false }
        return composer.selection != nil && !composer.locked
    }

    func save(_ edits: ModelPickerDraft, in store: CoreStore) async -> FfiModelSave? {
        if edits.useDefault {
            guard case let .new(composer) = self, canReset else { return .unavailable }
            return composer.saveModel(nil, for: target) ? .saved : .unavailable
        }
        guard let pending = edits.pending else { return .unchanged }
        switch self {
        case let .new(composer):
            return await store.saveDraftModel(composer, instanceId: pending.instanceId,
                                              model: pending.model, changes: edits.optionChanges)
        case let .thread(id):
            return await store.saveThreadModel(threadId: id, instanceId: pending.instanceId,
                                               model: pending.model, changes: edits.optionChanges)
        }
    }
}

struct ModelPickerSheet: View {
    @Bindable var store: CoreStore
    let destination: ModelPickerDestination

    @Environment(\.dismiss) private var dismiss
    @Environment(\.connTheme) private var theme
    private enum Page: Hashable { case providers, models(String, String) }
    @State private var pages: [Page] = []
    @State private var draft = ModelPickerDraft()
    @State private var toggled: [String] = []
    @State private var picker: FfiModelPicker?
    @State private var steer = false
    @State private var saving = false
    @State private var showingUnavailable = false
    @State private var loadedKey: Int?

    private var snapshot: FfiThreadSnapshot? {
        guard case let .thread(id) = destination, store.openThread?.threadId == id else { return nil }
        return store.openThread
    }

    private var scanKey: Int {
        let revision = if case .new = destination { store.draftScopeRevision } else { 0 }
        return feedSignature(destination.target, store.identityEpoch, store.providersRevision, revision)
    }

    private var reloadKey: Int {
        feedSignature(scanKey, toggled, draft.query,
                      draft.pending?.instanceId, draft.pending?.model, snapshot?.modelInstanceId, snapshot?.modelLabel)
    }

    var body: some View {
        NavigationStack(path: $pages) {
            ScrollView {
                VStack(alignment: .leading, spacing: 24) {
                    if let detail = ComposerModel.runningDetail(snapshot?.activeExecutedModel) {
                        Text(detail).font(.subheadline).textSelection(.enabled)
                            .accessibilityIdentifier("modelPicker.running")
                    }
                    if let picker, picker.loaded {
                        let row = picker.editingRow
                        let section = picker.sections.first { $0.instanceId == row?.instanceId }
                        if picker.sections.isEmpty {
                            Text("No models available.").foregroundStyle(.secondary)
                        } else {
                            PhoneSettingsGroup {
                                Button { pages.append(.providers) } label: {
                                    PhoneOptionRow(title: "Provider", value: section?.label ?? "Select", provider: section?.driver)
                                }
                                if let section, let row {
                                    Button { browse(section) } label: {
                                        HStack {
                                            Text("Model")
                                            Spacer()
                                            ModelRowLabel(row: row, alignment: .trailing)
                                            ThreadGlyph(name: "chevron-right", size: 14)
                                                .foregroundStyle(theme.mutedForeground)
                                        }.font(.system(size: 16)).contentShape(Rectangle())
                                    }
                                    .accessibilityLabel("Model, " + row.accessibilityLabel)
                                    ForEach(row.controls, id: \.id) { control in
                                        let current = draft.optionChanges[control.id] ?? control.current
                                        let label = control.toggle || control.id == "serviceTier" ? "Speed" : "Effort"
                                        Menu {
                                            ForEach(Array(zip(control.values, control.labels)), id: \.0) { value, name in
                                                Button {
                                                    draft.set(control, to: value, for: row)
                                                } label: {
                                                    if current == value { Label(name, systemImage: "checkmark") } else { Text(name) }
                                                }
                                            }
                                        } label: {
                                            PhoneOptionRow(title: label,
                                                           value: control.values.firstIndex(of: current).map { control.labels[$0] } ?? current,
                                                           disclosure: "chevron.down")
                                        }
                                    }
                                }
                            }
                            .disabled(draft.useDefault || loadedKey != reloadKey)
                        }
                    } else { ProgressView("Loading models…") }
                    // A saved choice can disappear entirely. Reset remains available
                    // even when the catalog has no editable rows.
                    if destination.canReset {
                        PhoneSettingsGroup {
                            Toggle("Use default model", isOn: $draft.useDefault)
                                .font(.system(size: 16))
                                .accessibilityIdentifier("modelPicker.useDefault")
                        }
                    }
                    if case .thread = destination {
                        VStack(alignment: .leading, spacing: 8) {
                            PhoneSettingsGroup {
                                Menu {
                                    Button("Steer") { steer = true }
                                    Button("Queue") { steer = false }
                                } label: {
                                    PhoneOptionRow(title: "Follow-up messages", value: steer ? "Steer" : "Queue", disclosure: "chevron.down")
                                }
                            }
                            Text(steer ? "Send follow-ups to the running turn." : "Send follow-ups after the running turn finishes.")
                                .font(.system(size: 13)).foregroundStyle(theme.mutedForeground).padding(.horizontal, 14)
                        }
                    }
                }.padding(.horizontal, 14)
            }
            .buttonStyle(.plain).background(theme.background)
            .navigationDestination(for: Page.self) { page in
                ScrollView {
                    switch page {
                    case .providers:
                        ModelListGroup {
                            ForEach(picker?.sections ?? [], id: \.instanceId) { section in
                                Button { browse(section) } label: {
                                    ModelListRow(driver: section.driver, trailing: "chevron-right", trailingSize: 14) {
                                        Text(section.label).foregroundStyle(theme.foreground)
                                    }
                                }.accessibilityIdentifier("modelPicker.provider." + section.instanceId)
                            }
                        }
                    case .models(let instance, _):
                        modelRows(instance)
                    }
                }
                .padding(.horizontal, 14)
                .buttonStyle(.plain).background(theme.background)
                .navigationBarBackButtonHidden()
                .toolbar {
                    ToolbarItem(placement: .topBarLeading) {
                        SheetGlassButton(glyph: "chevron-left", label: "Back") {
                            draft.query = ""
                            pages.removeLast()
                        }
                    }
                    .sharedBackgroundVisibility(.hidden)
                }
                    .safeAreaInset(edge: .bottom) {
                        if case .models = page {
                            HStack(spacing: 6) {
                                ThreadGlyph(name: "search", size: 16).foregroundStyle(theme.mutedForeground)
                                TextField("Find a model", text: $draft.query)
                                    .textInputAutocapitalization(.never).autocorrectionDisabled()
                                    .accessibilityIdentifier("modelPicker.search")
                            }.padding(.horizontal, 12).frame(height: 44)
                                .glassEffect(.regular, in: .capsule).padding(.horizontal, 14)
                        }
                    }
                    .navigationTitle(pageTitle(page))
                    .navigationBarTitleDisplayMode(.inline)
            }
            .navigationTitle("Thread settings")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .topBarLeading) {
                    SheetGlassButton(glyph: "close", label: "Cancel thread settings") { dismiss() }
                }
                .sharedBackgroundVisibility(.hidden)
                ToolbarItem(placement: .topBarTrailing) {
                    Button(draft.hasChanges(in: picker) || steer != savedSteer ? "Save" : "Done") { commitAndClose() }
                        .fontWeight(.semibold).foregroundStyle(theme.primary)
                        .disabled(saving || (!draft.useDefault && draft.pending != nil && loadedKey != reloadKey))
                        .accessibilityIdentifier("modelPicker.confirm")
                }.sharedBackgroundVisibility(.hidden)
            }
        }
        .tint(theme.foreground)
        .presentationBackground(theme.background)
        .onAppear { steer = savedSteer }
        .interactiveDismissDisabled(saving)
        .disabled(saving)
        .alert("Model unavailable", isPresented: $showingUnavailable) {
            Button("OK", role: .cancel) {}
        } message: {
            Text("Set up this provider on web or desktop, or select another model.")
        }
        // `ProviderWorkspaceSnapshotScan`: models only the project's own config lists.
        // Asked again whenever the provider list changes, so a sheet opened before providers
        // arrived scans once they do; a pending scan asks again when the core says to.
        .task(id: scanKey) {
            while !Task.isCancelled,
                  let delay = await store.scanWorkspaceModels(target: destination.target) {
                try? await Task.sleep(for: .milliseconds(max(delay, 250)))
            }
        }
        .task(id: reloadKey) {
            let key = reloadKey
            let result = await store.modelPicker(
                target: destination.target,
                query: draft.query,
                toggled: toggled,
                pending: draft.pending
            )
            if !Task.isCancelled {
                picker = result
                loadedKey = key
            }
        }
    }

    private var savedSteer: Bool {
        guard case let .thread(id) = destination else { return false }
        return store.followUpSteers(id)
    }

    private func finish() {
        if case let .thread(id) = destination { store.setFollowUpSteers(steer, threadId: id) }
        dismiss()
    }

    private func commitAndClose() {
        guard draft.hasChanges(in: picker) else {
            finish()
            return
        }
        saving = true
        Task {
            let result = await destination.save(draft, in: store)
            saving = false
            switch result {
            case .saved?, .unchanged?:
                finish()
            case .unavailable?: showingUnavailable = true
            // The thread's scope is still loading; the sheet keeps its loading state.
            case .notReady?, nil: break
            }
        }
    }

    private func pageTitle(_ page: Page) -> String {
        switch page {
        case .providers: "Provider"
        case .models(_, let label): label
        }
    }

    @ViewBuilder
    private func modelRows(_ instance: String) -> some View {
        // Never let a tap on stale browse rows send a family while search is in flight.
        if loadedKey != reloadKey {
            ProgressView()
        } else if let section = picker?.sections.first(where: { $0.instanceId == instance }),
                  !section.models.isEmpty {
            ModelListGroup {
                ForEach(section.models, id: \.model) { row in
                    Button {
                        draft.choose(row)
                        pages = []
                    } label: {
                        ModelListRow(driver: section.driver, trailing: row.selected ? "check" : nil, trailingSize: 16) {
                            ModelRowLabel(row: row)
                        }
                    }
                    .accessibilityLabel(row.accessibilityLabel)
                    .accessibilityAddTraits(row.selected ? .isSelected : [])
                    .accessibilityIdentifier("modelPicker.model." + row.model)
                }
            }
        } else {
            Text("No models match your search.").foregroundStyle(theme.mutedForeground).padding(.top, 10)
        }
    }

    private func browse(_ section: FfiModelPickerSection) {
        draft.query = ""
        if section.collapsed {
            if toggled.contains(section.instanceId) { toggled.removeAll { $0 == section.instanceId } }
            else { toggled.append(section.instanceId) }
        }
        pages.append(.models(section.instanceId, section.label))
    }
}

/// Lab `GlassButton`: a 44 pt glass circle with a 22 pt glyph (the sheet's close and back).
struct SheetGlassButton: View {
    let glyph: String
    let label: String
    let action: () -> Void
    @Environment(\.connTheme) private var theme

    var body: some View {
        Button(action: action) {
            ThreadGlyph(name: glyph, size: 22)
                .foregroundStyle(theme.foreground)
                .frame(width: 44, height: 44)
                .glassEffect(.regular.interactive(), in: .circle)
        }
        .accessibilityLabel(label)
    }
}

/// Lab `.ios-model-list .ios-group`: a 16 pt group in the settings fill, rows apart by a 0.5 pt line.
private struct ModelListGroup<Content: View>: View {
    @Environment(\.connTheme) private var theme
    @ViewBuilder let content: Content

    var body: some View {
        VStack(spacing: 0) {
            Group(subviews: content) { rows in
                ForEach(rows.indices, id: \.self) { index in
                    if index > 0 { Rectangle().fill(theme.border).frame(height: 0.5) }
                    rows[index]
                }
            }
        }
        .background(theme.settingsGroup, in: RoundedRectangle(cornerRadius: 16, style: .continuous))
        .clipShape(RoundedRectangle(cornerRadius: 16, style: .continuous))
        .padding(.top, 10)
    }
}

private struct ModelRowLabel: View {
    let row: FfiModelPickerRow
    var alignment: HorizontalAlignment = .leading
    @Environment(\.connTheme) private var theme

    var body: some View {
        VStack(alignment: alignment, spacing: 2) {
            ModelName(title: row.label, version: row.version)
            ForEach(row.details, id: \.self) { detail in
                Text(detail).font(.footnote).foregroundStyle(theme.mutedForeground)
            }
        }.padding(.vertical, 6)
    }
}

/// A provider or model row with an optional trailing glyph.
private struct ModelListRow<Content: View>: View {
    let driver: String?
    let trailing: String?
    let trailingSize: CGFloat
    @ViewBuilder let content: Content
    @Environment(\.connTheme) private var theme

    var body: some View {
        HStack(spacing: 10) {
            ProviderIcon(driver: driver)
            content.font(.system(size: 16, weight: .medium))
                .frame(maxWidth: .infinity, alignment: .leading)
            if let trailing {
                ThreadGlyph(name: trailing, size: trailingSize)
                    .foregroundStyle(trailing == "check" ? theme.foreground : theme.mutedForeground)
            }
        }
        .padding(.horizontal, 14)
        .frame(maxWidth: .infinity, minHeight: 44)
        .contentShape(Rectangle())
    }
}
