import SwiftUI

/// Edits or clears a Hub Project's shared icon (`ProjectIconEditorModel`). The preview draws the
/// draft through the same shared face rules and `ProjectFaviconView` every list uses. Nothing is
/// shown elsewhere until the Hub takes the write and the store reads it back.
struct ProjectIconEditorSheet: View {
    @Bindable var store: CoreStore
    let target: ProjectIconTarget
    @State private var model: ProjectIconEditorModel
    @Environment(\.dismiss) private var dismiss
    @Environment(\.connTheme) private var theme

    init(store: CoreStore, target: ProjectIconTarget) {
        self.store = store
        self.target = target
        _model = State(initialValue: ProjectIconEditorModel(target, writer: store))
    }

    private var session: ProjectIconEditSession { model.session }

    /// The draft when it is valid, else the Hub's icon.
    private var previewIcon: ProjectIconChoice? {
        if case let .success(choice) = model.draft.choice { return choice }
        return session.current
    }

    var body: some View {
        NavigationStack {
            Form {
                preview
                status
                Section {
                    Picker("Kind", selection: $model.draft.kind) {
                        ForEach(ProjectIconKind.allCases, id: \.self) { kind in
                            Text(kind.title).tag(kind)
                        }
                    }
                    .pickerStyle(.segmented)
                    .accessibilityIdentifier("projectIcon.kind")
                    fields
                    if let problem = model.draft.problem {
                        Text(problem.message)
                            .font(.footnote)
                            .foregroundStyle(theme.mutedForeground)
                    }
                }
                .disabled(!session.canWrite)
                if model.draft.kind != .emoji {
                    Section("Color") { tones }
                        .disabled(!session.canWrite)
                }
                Section {
                    Button(role: .destructive) {
                        Task { await model.clear() }
                    } label: {
                        Label("Use Default Icon", systemImage: "arrow.uturn.backward")
                    }
                    .disabled(!session.canClear)
                    .accessibilityIdentifier("projectIcon.clear")
                } footer: {
                    Text("The default is the shared letters of the Project's name, on every device.")
                }
            }
            .navigationTitle("Project Icon")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button("Cancel") {
                        model.cancel()
                        dismiss()
                    }
                    .accessibilityIdentifier("projectIcon.cancel")
                }
                ToolbarItem(placement: .confirmationAction) {
                    if session.phase == .saving {
                        ProgressView()
                    } else {
                        Button(session.phase == .conflict ? "Save Again" : "Save") {
                            Task { await model.save() }
                        }
                        .disabled(!session.canSave)
                        .accessibilityIdentifier("projectIcon.save")
                    }
                }
            }
        }
        .interactiveDismissDisabled(session.phase == .saving)
        .onChange(of: session.phase) { _, phase in
            if phase == .saved || phase == .closed { dismiss() }
        }
        .onChange(of: store.projectIconScope) { _, _ in model.scopeChanged() }
        .onDisappear { model.cancel() }
    }

    private var preview: some View {
        Section {
            HStack(spacing: 16) {
                ProjectFaviconView(identity: target.identity(previewIcon), size: 48)
                VStack(alignment: .leading, spacing: 2) {
                    Text(ProjectIconStyle.label(target.name, target.slug) ?? target.slug)
                        .font(.headline)
                        .foregroundStyle(theme.foreground)
                    Text("Shown in Orbit and Conn for everyone in this Project.")
                        .font(.footnote)
                        .foregroundStyle(theme.mutedForeground)
                }
            }
            .padding(.vertical, 4)
            .accessibilityElement(children: .combine)
            .accessibilityIdentifier("projectIcon.preview")
        }
    }

    @ViewBuilder private var status: some View {
        switch session.phase {
        case .conflict:
            Section {
                Label("This icon was changed in Orbit while you edited it. Nothing was saved.",
                      systemImage: "exclamationmark.triangle")
                HStack(spacing: 10) {
                    Text("Now in Orbit")
                        .foregroundStyle(theme.mutedForeground)
                    Spacer()
                    ProjectFaviconView(identity: target.identity(session.current), size: 24)
                }
                Text("Review your changes and save again to replace it.")
                    .font(.footnote)
                    .foregroundStyle(theme.mutedForeground)
            }
            .accessibilityIdentifier("projectIcon.conflict")
        case let .failed(message):
            Section {
                Label(message, systemImage: "exclamationmark.circle")
                    .foregroundStyle(.red)
            }
            .accessibilityIdentifier("projectIcon.failed")
        default:
            EmptyView()
        }
    }

    @ViewBuilder private var fields: some View {
        switch model.draft.kind {
        case .lucide:
            LazyVGrid(columns: Array(repeating: GridItem(.flexible(), spacing: 8), count: 5), spacing: 8) {
                ForEach(model.draft.lucideChoices, id: \.self) { name in
                    let selected = model.draft.lucideName == name
                    Button {
                        model.draft.lucideName = name
                    } label: {
                        ProjectFaviconView(
                            identity: ProjectIdentity(label: name, icon: .symbol(ProjectIconStyle.symbol(lucide: name), model.draft.tone)),
                            size: 24)
                            .frame(maxWidth: .infinity, minHeight: 44)
                            .background(
                                RoundedRectangle(cornerRadius: 10, style: .continuous)
                                    .fill(selected ? theme.accent : Color.clear))
                    }
                    .buttonStyle(.plain)
                    .accessibilityLabel(name)
                    .accessibilityAddTraits(selected ? .isSelected : [])
                }
            }
            .padding(.vertical, 4)
        case .emoji:
            TextField("Emoji", text: $model.draft.emoji)
                .accessibilityIdentifier("projectIcon.emoji")
        case .monogram:
            TextField("One or two characters", text: $model.draft.monogramText)
                .textInputAutocapitalization(.characters)
                .autocorrectionDisabled()
                .accessibilityIdentifier("projectIcon.monogram")
        }
    }

    private var tones: some View {
        LazyVGrid(columns: Array(repeating: GridItem(.flexible(), spacing: 8), count: 6), spacing: 10) {
            ForEach(ProjectIconTone.allCases, id: \.self) { tone in
                let selected = model.draft.tone == tone
                Button {
                    model.draft.tone = tone
                } label: {
                    Circle()
                        .fill(tone.color(dark: theme.tokens.appearance != .light))
                        .frame(width: 28, height: 28)
                        .overlay(Circle().strokeBorder(theme.foreground, lineWidth: selected ? 2 : 0).padding(-4))
                        .frame(maxWidth: .infinity, minHeight: 36)
                }
                .buttonStyle(.plain)
                .accessibilityLabel(String(describing: tone))
                .accessibilityAddTraits(selected ? .isSelected : [])
            }
        }
        .padding(.vertical, 4)
    }
}

/// A Hub Project icon edit opened from a row: which store writes it, and for which Project.
struct ProjectIconEditRequest: Identifiable {
    let store: CoreStore
    let target: ProjectIconTarget
    var id: String { store.scope + "\u{0}" + target.slug }
}
