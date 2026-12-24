import SwiftUI
import UIKit

/// 1:1 port of `NewTaskDraftScreen.tsx` + `DraftThreadHeader.tsx` + `DraftEnvironmentControl.tsx`.
/// Opened directly when tapping "+" in `WorkspacePhoneBar`.
struct NewThreadDraftView: View {
    /// The store that holds the draft: the main one, or a linked machine's for its template.
    @Bindable var store: CoreStore
    /// The main store, which knows the fleet's machines (`store` itself when it is the main one).
    @Bindable var fleet: CoreStore
    /// The new thread's id and the scope of the store that owns it (its machine's).
    let onCreated: (String, String) -> Void

    @Environment(\.connTheme) private var theme
    private let initialProjectId: String?
    private let initialProjectTitle: String
    private let initialPrompt: String
    private var draftKey: ComposerDraftKey { .new(project: initialProjectId, prompt: initialPrompt) }
    var draft: ComposerDraft { store.composerDraft(draftKey, initialText: initialPrompt) }
    @State private var showingModelPicker = false
    @State private var showingMachinePicker = false
    @State private var visible = false
    @State private var showingProjectPicker = false

    init(
        store: CoreStore,
        initialProjectId: String?,
        initialProjectTitle: String,
        initialPrompt: String = "",
        fleet: CoreStore? = nil,
        onCreated: @escaping (String, String) -> Void
    ) {
        self.store = store
        self.fleet = fleet ?? store
        self.onCreated = onCreated
        self.initialProjectId = initialProjectId
        self.initialProjectTitle = initialProjectTitle
        self.initialPrompt = initialPrompt
    }

    var body: some View {
        VStack(spacing: 0) {
            Spacer()
            Text("What should we work on?")
                .font(.system(size: 26, weight: .medium))
                .tracking(-0.65)
                .multilineTextAlignment(.center)
                .offset(y: -52)
            if draft.projectId != nil {
                Button(draft.projectTitle ?? initialProjectTitle) { showingProjectPicker = true }
                    .disabled(draft.locked)
                    .accessibilityIdentifier("newThread.projectPickerButton")
            }
            Spacer()

            if let error = store.lastError, !error.isEmpty {
                KitNotice(error, icon: .warning, tone: .error)
                    .padding(.horizontal, 16)
                    .padding(.bottom, 8)
            }
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        .background(theme.background.ignoresSafeArea())
        .safeAreaInset(edge: .bottom, spacing: 0) {
            VStack(alignment: .leading, spacing: 8) {
                if store.showsOffline { OfflinePill(store: store).frame(maxWidth: .infinity) }
                composer
                    .accessibilityIdentifier("newThread.promptField")
            }
            .padding(.horizontal, ComposerSheet.screenInset)
            .padding(.top, 6)
            .padding(.bottom, ComposerSheet.bottomGutter)
        }
        .onAppear { visible = true }
        .onDisappear { visible = false }
        .navigationTitle("New thread")
        .navigationBarTitleDisplayMode(.inline)
        .task(id: feedSignature(draft.pickerTarget, draft.binding, draft.resolution, fleet.hasFleetAnswer,
                                destination.map { ObjectIdentifier($0) }, fleet.machineNodes,
                                destination?.identityEpoch, destination?.state?.connectionId,
                                destination?.providersRevision, destination?.draftScopeRevision)) {
            fleet.bindDraft(draft, home: store)
            guard let destination, draft.uploads === destination.uploads else { return }
            await draft.refreshModel(in: destination)
        }
        .onChange(of: store.identityEpoch) {
            showingModelPicker = false
            showingMachinePicker = false
        }
        .onChange(of: draft.binding) { showingModelPicker = false }
        .sheet(isPresented: $showingModelPicker) {
            if let modelPickerSheet { modelPickerSheet.presentationDetents([.large]) }
        }
        .sheet(isPresented: $showingMachinePicker) {
            machinePickerSheet.presentationDetents([.medium, .large])
        }
        .sheet(isPresented: $showingProjectPicker) {
            NewTaskProjectPickerView(
                store: store,
                selectedProjectId: draft.projectId,
                onSelect: { id, title in
                    draft.selectProject(id, title: title)
                    showingProjectPicker = false
                }
            )
        }
    }

    /// The store whose server this draft launches on: its machine's, or this one without a
    /// machine choice. `nil` while the chosen machine has no connection here.
    var destination: CoreStore? { fleet.draftOwner(draft, home: store) }

    /// Reads and saves in the machine's own catalog, never another server's.
    var modelPickerSheet: ModelPickerSheet? {
        guard let destination, draft.uploads === destination.uploads else { return nil }
        return ModelPickerSheet(store: destination, destination: .new(draft))
    }

    var machinePickerSheet: MachinePickerSheet {
        MachinePickerSheet(store: fleet, selected: shownMachine) { id in
            fleet.selectMachine(id, for: draft)
            showingMachinePicker = false
        }
    }

    /// The machine the chip names: the draft's, or this store's own for a project nobody moved.
    var shownMachine: String? { fleet.displayedMachine(draft) ?? store.environmentId }

    /// Files are added only once the draft is bound to its machine's uploads, so none goes to a
    /// server the draft will not launch on.
    var canAttach: Bool { draft.uploads != nil && draft.uploads === destination?.uploads }

    var composer: ConnComposerPill<NewThreadChips> {
        let connected = destination?.status == .connected
        return ConnComposerPill(
            placeholder: "Ask anything",
            draft: draft,
            // No limits, so no add button, until the draft is bound; files already added still show.
            limits: canAttach ? destination?.composerLimits ?? .nothing : .nothing,
            // With a machine chip, Send names a machine that is not connected instead of hiding why.
            canSend: draft.hasContent && !draft.locked
                && (fleet.draftMachine(draft) != nil || fleet.resolution(of: draft) == .unresolved || connected),
            onSend: launch,
            trailing: {
                NewThreadChips(
                    machineChip: (fleet.showsMachineChip(draft, home: store) ? shownMachine : nil).map { id in
                        ConnComposerMachineChip(
                            title: fleet.machineName(id, fallback: draft.machine == id ? draft.machineLabel : nil),
                            available: fleet.machineStore(id)?.status == .connected,
                            enabled: !draft.locked
                        ) { showingMachinePicker = true }
                    },
                    modelChip: ConnComposerModelChip(model: draft.model, enabled: !draft.locked && connected
                                                     && modelPickerSheet != nil) {
                        showingModelPicker = true
                    }
                )
            }
        )
    }

    func submit(_ sendingDraft: ComposerDraft) async -> (threadId: String, owner: CoreStore)? {
        await fleet.launchDraft(sendingDraft, for: draftKey, home: store)
    }

    private func launch() {
        let sendingDraft = draft
        Task {
            guard let launched = await submit(sendingDraft) else { return }
            let (threadId, owner) = launched
            if visible { onCreated(threadId, owner.scope) }
            else if owner.openThreadId != threadId { owner.closeThread(threadId) }
        }
    }
}

extension FfiComposerLimits {
    /// Nothing can be attached.
    static let nothing = FfiComposerLimits(images: false, maxFileBytes: nil)
}

/// The new thread's chips: the machine it starts on (with a fleet to choose from) and its model.
struct NewThreadChips: View {
    let machineChip: ConnComposerMachineChip?
    let modelChip: ConnComposerModelChip

    var body: some View {
        HStack(spacing: 0) {
            if let machineChip { machineChip }
            modelChip
        }
    }
}

/// The machine a new thread starts on, drawn like the model chip beside it.
struct ConnComposerMachineChip: View {
    let title: String
    let available: Bool
    var enabled = true
    let action: () -> Void
    @Environment(\.connTheme) private var theme

    var body: some View {
        Button(action: action) {
            HStack(spacing: 3.5) {
                ThreadGlyph(name: "server", size: 14)
                    .foregroundStyle(available ? theme.foreground : theme.mutedForeground)
                Text(title)
                    .font(.system(size: 13, weight: .medium))
                    .foregroundStyle(available ? theme.foreground : theme.mutedForeground)
                    .lineLimit(1).frame(maxWidth: 80)
                ThreadGlyph(name: "chevron-down", size: 10)
                    .foregroundStyle(theme.foreground)
            }
            .padding(.horizontal, 7)
            .frame(minHeight: 44)
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .disabled(!enabled)
        .accessibilityLabel("Machine, " + title + (available ? "" : ", not connected"))
        .accessibilityHint("Chooses the machine this thread starts on")
        .accessibilityIdentifier("composer.machineButton")
    }
}

/// Every fleet Node a new thread can start on, in the thread settings sheet's style.
struct MachinePickerSheet: View {
    @Bindable var store: CoreStore
    let selected: String?
    let onSelect: (String) -> Void

    @Environment(\.dismiss) private var dismiss
    @Environment(\.connTheme) private var theme

    var body: some View {
        NavigationStack {
            ScrollView {
                ModelListGroup {
                    ForEach(store.machineNodes, id: \.node.serverId) { choice in
                        let availability = store.machineAvailability(choice)
                        let isSelected = choice.node.serverId == selected
                        Button { onSelect(choice.node.serverId) } label: {
                            HStack(spacing: 10) {
                                ThreadGlyph(name: "server", size: 16).foregroundStyle(theme.mutedForeground)
                                VStack(alignment: .leading, spacing: 2) {
                                    Text(choice.node.displayTitle)
                                        .font(.system(size: 16, weight: .medium))
                                        .foregroundStyle(availability.selectable ? theme.foreground : theme.mutedForeground)
                                    if let detail = availability.detail {
                                        Text(detail).font(.footnote).foregroundStyle(theme.mutedForeground)
                                    }
                                }
                                .padding(.vertical, 6)
                                .frame(maxWidth: .infinity, alignment: .leading)
                                if isSelected {
                                    ThreadGlyph(name: "check", size: 16).foregroundStyle(theme.foreground)
                                }
                            }
                            .padding(.horizontal, 14)
                            .frame(maxWidth: .infinity, minHeight: 44)
                            .contentShape(Rectangle())
                        }
                        .disabled(!availability.selectable)
                        .accessibilityLabel([choice.node.displayTitle, availability.detail].compactMap { $0 }.joined(separator: ", "))
                        .accessibilityAddTraits(isSelected ? .isSelected : [])
                        .accessibilityIdentifier("machinePicker.node." + choice.node.serverId)
                    }
                }
                .padding(.horizontal, 14)
            }
            .buttonStyle(.plain).background(theme.background)
            .navigationTitle("Machine")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .topBarLeading) {
                    SheetGlassButton(glyph: "close", label: "Close machines") { dismiss() }
                }
                .sharedBackgroundVisibility(.hidden)
            }
        }
        .tint(theme.foreground)
        .presentationBackground(theme.background)
    }
}

/// 1:1 port of `NewTaskRouteScreen.tsx` (`NewTaskProject` picker opened from underlined project in draft).
struct NewTaskProjectPickerView: View {
    @Bindable var store: CoreStore
    let selectedProjectId: String?
    let onSelect: (String?, String) -> Void

    @Environment(\.dismiss) private var dismiss
    @Environment(\.connTheme) private var theme
    @State private var searchText = ""

    private var projects: [FfiProject] {
        let all = (store.shell?.projects ?? []).filter { !isScratchProjectTitle($0.title) }
        let q = searchText.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        guard !q.isEmpty else { return all }
        return all.filter {
            $0.title.lowercased().contains(q) || $0.workspaceRoot.lowercased().contains(q)
        }
    }

    var body: some View {
        NavigationStack {
            List {
                if searchText.isEmpty || "general".contains(searchText.lowercased()) {
                    projectRow(
                        id: nil,
                        title: "General",
                        subtitle: "Start a chat without a project"
                    )
                    .accessibilityIdentifier("newThread.project.general")
                }

                ForEach(projects, id: \.id) { project in
                    projectRow(
                        id: project.id,
                        title: project.title.isEmpty ? project.id : project.title,
                        subtitle: project.workspaceRoot
                    )
                    .accessibilityIdentifier("newThread.project.\(project.id)")
                }
            }
            .listStyle(.plain)
            .scrollContentBackground(.hidden)
            .background(theme.background.ignoresSafeArea())
            .navigationTitle("Choose project")
            .navigationBarTitleDisplayMode(.inline)
            .searchable(text: $searchText, prompt: "Search projects")
            .toolbar {
                ToolbarItem(placement: .topBarLeading) {
                    Button {
                        dismiss()
                    } label: {
                        Image(systemName: "xmark")
                    }
                    .accessibilityLabel("Close")
                }
            }
        }
    }

    private func projectRow(id: String?, title: String, subtitle: String?) -> some View {
        Button {
            onSelect(id, title)
        } label: {
            HStack(spacing: 12) {
                ProjectFaviconView(title: id == nil ? nil : title, size: 28)
                VStack(alignment: .leading, spacing: 2) {
                    Text(title)
                        .font(.system(size: 16, weight: .medium))
                        .foregroundStyle(theme.foreground)
                        .lineLimit(1)
                    if let subtitle, !subtitle.isEmpty {
                        Text(subtitle)
                            .font(.system(size: 12))
                            .foregroundStyle(theme.mutedForeground)
                            .lineLimit(1)
                            .truncationMode(.middle)
                    }
                }
                Spacer()
                if selectedProjectId == id {
                    ConnIcon("checkmark")
                        .font(.system(size: 14, weight: .semibold))
                        .foregroundStyle(theme.primary)
                }
            }
            .padding(.vertical, 6)
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .listRowBackground(theme.background)
    }
}
