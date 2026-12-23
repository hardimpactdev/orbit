//! The composer's model chip and the model list of Conn mobile's thread settings sheet
//! (`ThreadComposer.tsx` `ComposerModelControl`, `ThreadSettingsSheet.tsx`,
//! `thread-settings-sheet-state.ts`), mapped from conn-state's thread catalog
//! (`ServerConfigState::thread_catalog`) so the SwiftUI views only draw. Which models a thread
//! may pick is conn-state's call; this module only lays them out.

use std::collections::HashMap;

use conn_contract::{ModelSelection, OrchestrationV2AppThread};
use conn_state::ThreadShell;
use conn_state::providers::{
    ModelCatalog, ModelOption, ModelOptionDescriptor, OptionMap, model_options_from_json,
    model_options_to_json,
};
use conn_state::thread_models::ThreadModelScope;

/// A draft has a known scope even when General has no project yet.
#[derive(Clone, Debug, uniffi::Enum)]
pub enum FfiModelPickerTarget {
    Thread {
        thread_id: String,
    },
    Draft {
        project_id: Option<String>,
        selection: Option<FfiDraftModel>,
    },
}

/// The exact choice committed locally by the sheet. No thread exists yet.
#[derive(Clone, PartialEq, Eq, uniffi::Record)]
pub struct FfiDraftModel {
    pub instance_id: String,
    pub model: String,
    pub options: HashMap<String, FfiModelValue>,
}

impl std::fmt::Debug for FfiDraftModel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FfiDraftModel").finish_non_exhaustive()
    }
}

#[derive(Clone, PartialEq, Eq, uniffi::Enum)]
pub enum FfiModelValue {
    Choice { value: String },
    Toggle { value: bool },
}

impl std::fmt::Debug for FfiModelValue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("FfiModelValue(..)")
    }
}

impl FfiDraftModel {
    pub(crate) fn from_decision(decision: SaveDecision) -> Option<Self> {
        let SaveDecision::Send {
            instance_id,
            model,
            options,
        } = decision
        else {
            return None;
        };
        let options = options
            .unwrap_or_default()
            .into_iter()
            .map(|(id, value)| {
                let value = match value {
                    serde_json::Value::String(value) => FfiModelValue::Choice { value },
                    serde_json::Value::Bool(value) => FfiModelValue::Toggle { value },
                    _ => return None,
                };
                Some((id, value))
            })
            .collect::<Option<_>>()?;
        Some(Self {
            instance_id,
            model,
            options,
        })
    }

    fn option_map(&self) -> OptionMap {
        self.options
            .iter()
            .map(|(id, option)| {
                let value = match option {
                    FfiModelValue::Choice { value } => value.clone().into(),
                    FfiModelValue::Toggle { value } => (*value).into(),
                };
                (id.clone(), value)
            })
            .collect()
    }

    /// Check the exact saved action, including a concrete pin, against the final workspace.
    /// A catalog change must never silently drop an option or substitute another release.
    pub(crate) fn validated_selection(&self, catalog: &ModelCatalog) -> Option<ModelSelection> {
        let offered = offered_model(catalog, &self.instance_id, &self.model)?;
        let mut options = self.option_map();
        // UniFFI dictionaries have no iteration order. Retries with the same key
        // must send the same ordered list of options.
        options.sort_keys();
        if draft_options(offered, &options) != options {
            return None;
        }
        Some(ModelSelection {
            provider: None,
            instance_id: Some(Some(self.instance_id.clone().into())),
            model: self.model.clone().into(),
            options: (!options.is_empty()).then(|| Some(model_options_to_json(&options))),
        })
    }
}

/// Drivers whose sections start expanded (`PRIMARY_PROVIDER_DRIVERS`).
const PRIMARY_DRIVERS: [&str; 3] = ["claudeAgent", "codex", "antigravity"];

#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct FfiModelControl {
    pub id: String,
    pub label: String,
    pub values: Vec<String>,
    pub labels: Vec<String>,
    pub current: String,
    pub toggle: bool,
}

/// Keep supported settings inherited from the project, including controls outside
/// the sheet. A select may list prompt-only values that the picker cannot send.
fn draft_options(model: &ModelOption, options: &OptionMap) -> OptionMap {
    let mut supported = model.supported_options(options).unwrap_or_default();
    for descriptor in &model.descriptors {
        let id = descriptor.id();
        if let Some(value) = supported.get(id).and_then(serde_json::Value::as_str)
            && !descriptor
                .selectable_choices()
                .iter()
                .any(|choice| choice.id == value)
        {
            supported.remove(id);
        }
    }
    supported
}

fn model_controls(model: &ModelOption, selected: Option<&OptionMap>) -> Vec<FfiModelControl> {
    let controls = model.column_controls();
    [controls.effort, controls.speed_select, controls.fast_toggle]
        .into_iter()
        .flatten()
        .filter_map(|descriptor| {
            let toggle = matches!(descriptor, ModelOptionDescriptor::Boolean { .. });
            let (values, labels, current) = if toggle {
                (
                    vec!["false".into(), "true".into()],
                    vec!["Off".into(), "On".into()],
                    descriptor.bool_value(selected).to_string(),
                )
            } else {
                let choices = descriptor.selectable_choices();
                if choices.is_empty() {
                    return None;
                }
                (
                    choices.iter().map(|c| c.id.clone()).collect(),
                    choices.iter().map(|c| c.label.clone()).collect(),
                    descriptor.select_value(selected)?.to_owned(),
                )
            };
            Some(FfiModelControl {
                id: descriptor.id().to_owned(),
                label: descriptor.label().to_owned(),
                values,
                labels,
                current,
                toggle,
            })
        })
        .collect()
}

/// One model row (`ModelRowContent`).
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct FfiModelPickerRow {
    pub instance_id: String,
    pub model: String,
    pub label: String,
    pub version: Option<String>,
    pub update_hint: Option<String>,
    /// The concrete id for an explicit family release, otherwise the sub-provider or empty.
    pub subtitle: String,
    pub controls: Vec<FfiModelControl>,
    pub is_default: bool,
    pub is_legacy: bool,
    /// The checkmark: the pending pick, else the thread's model.
    pub selected: bool,
}

/// One provider section: its header and, unless collapsed, its rows.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct FfiModelPickerSection {
    pub instance_id: String,
    pub driver: String,
    pub label: String,
    pub collapsible: bool,
    pub collapsed: bool,
    pub model_count: u32,
    pub models: Vec<FfiModelPickerRow>,
}

/// The chip and the sheet for one thread.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct FfiModelPicker {
    /// False until the server's provider list and the thread's scope (shell row or detail)
    /// arrived; the sheet shows its loading state.
    pub loaded: bool,
    /// The thread's provider driver, for the chip's icon (`ProviderIcon`).
    pub selected_driver: Option<String>,
    /// Applied selection for the chip, independent of any pending edits.
    pub selected_label: Option<String>,
    pub selected_version: Option<String>,
    pub selected_update_hint: Option<String>,
    /// The settings controls retain the exact selection, even for search-only releases.
    pub editing_row: Option<FfiModelPickerRow>,
    pub sections: Vec<FfiModelPickerSection>,
    /// The sheet's confirm button saves (`Save`) rather than closes (`Done`).
    pub has_pending: bool,
}

/// What Save did (`commitPendingModel`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, uniffi::Enum)]
pub enum FfiModelSave {
    /// The thread switched to the picked model.
    Saved,
    /// The pick is the thread's model already; nothing was sent.
    Unchanged,
    /// The thread's catalog no longer offers the pick; nothing was sent and the sheet stays open.
    Unavailable,
    /// The thread's project and provider are not known yet (no shell row, no detail); nothing
    /// was sent.
    NotReady,
}

/// [`model_to_save`]'s answer: the selection to send, or why nothing is sent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum SaveDecision {
    Send {
        instance_id: String,
        model: String,
        options: Option<OptionMap>,
    },
    Unchanged,
    Unavailable,
    NotReady,
}

impl FfiModelPicker {
    /// Nothing to offer yet: the provider list or the thread's scope is still loading.
    pub(crate) fn loading() -> Self {
        Self {
            loaded: false,
            selected_driver: None,
            selected_label: None,
            selected_version: None,
            selected_update_hint: None,
            editing_row: None,
            sections: Vec::new(),
            has_pending: false,
        }
    }
}

/// The applied selection and workspace of a draft or existing thread.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct PickerThread {
    is_draft: bool,
    pub instance_id: Option<String>,
    pub model: Option<String>,
    pub options: OptionMap,
    pub project_id: Option<String>,
    /// The worktree, else the project's root (`useSelectedThreadWorktree`).
    pub cwd: Option<String>,
}

impl PickerThread {
    pub(crate) fn draft(
        project_id: Option<String>,
        selection: Option<&FfiDraftModel>,
        default: Option<&ModelSelection>,
    ) -> Self {
        let mut thread = match (selection, default) {
            (Some(saved), _) => Self {
                instance_id: Some(saved.instance_id.clone()),
                model: Some(saved.model.clone()),
                options: saved.option_map(),
                ..Self::default()
            },
            (None, Some(default)) => Self::from_parts(default, "", "", None),
            (None, None) => Self::default(),
        };
        thread.project_id = project_id;
        thread.is_draft = true;
        thread
    }

    /// From the thread's shell row. `cwd` is the worktree; [`Self::or_project_root`] fills it.
    pub(crate) fn from_shell(thread: &ThreadShell) -> Self {
        Self::from_parts(
            &thread.model_selection,
            &thread.provider_instance_id,
            &thread.project_id,
            thread.worktree_path.as_deref(),
        )
    }

    /// From the thread's detail projection, for a thread the shell does not list (opened by link,
    /// or an older settled one): it carries the project and worktree, so the project's provider
    /// switches still apply.
    pub(crate) fn from_projection(thread: &OrchestrationV2AppThread) -> Self {
        Self::from_parts(
            &thread.model_selection,
            &thread.provider_instance_id,
            &thread.project_id,
            thread.worktree_path.as_deref(),
        )
    }

    fn from_parts(
        selection: &ModelSelection,
        provider_instance_id: &str,
        project_id: &str,
        worktree_path: Option<&str>,
    ) -> Self {
        let non_empty = |value: &str| Some(value.to_owned()).filter(|value| !value.is_empty());
        Self {
            is_draft: false,
            instance_id: selection_instance(selection, provider_instance_id),
            model: selection.model.as_str().and_then(non_empty),
            options: selection
                .options
                .as_ref()
                .and_then(Option::as_ref)
                .and_then(model_options_from_json)
                .unwrap_or_default(),
            project_id: non_empty(project_id),
            cwd: worktree_path.and_then(non_empty),
        }
    }

    /// Without a worktree the thread runs in its project's root.
    pub(crate) fn or_project_root(mut self, root: impl FnOnce(&str) -> Option<String>) -> Self {
        if self.cwd.is_none() {
            self.cwd = self
                .project_id
                .as_deref()
                .and_then(root)
                .filter(|root| !root.is_empty());
        }
        self
    }

    /// The scope conn-state narrows the catalog to.
    pub(crate) fn scope(&self) -> ThreadModelScope<'_> {
        ThreadModelScope {
            project_id: self.project_id.as_deref(),
            cwd: self.cwd.as_deref(),
            // The server handles history handoff and rejects switches during an active turn.
            locked_instance_id: None,
        }
    }

    fn selection(&self) -> Option<(&str, &str)> {
        Some((self.instance_id.as_deref()?, self.model.as_deref()?))
    }

    /// Re-selecting the family that already resolves to the server's pin is a
    /// no-op. Option edits on that selection must also keep the concrete id.
    fn effective_model<'a>(
        &'a self,
        catalog: &ModelCatalog,
        instance: &str,
        action: &'a str,
    ) -> &'a str {
        if let Some((id, pin)) = self.selection()
            && id == instance
            && let Some(model) = catalog.selection_model(id, pin)
            && model.slug == pin
            && model.picker_selection("") == action
        {
            return pin;
        }
        action
    }
}

pub(crate) fn selection_instance(selection: &ModelSelection, provider: &str) -> Option<String> {
    selection
        .instance_id
        .as_ref()
        .and_then(Option::as_ref)
        .and_then(|value| value.as_str())
        .filter(|id| !id.is_empty())
        .or_else(|| (!provider.is_empty()).then_some(provider))
        .map(str::to_owned)
}

/// The sheet's view state that lives in Swift.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct PickerInput<'a> {
    pub query: &'a str,
    /// Sections the user toggled away from their default (`providerExpansionOverrides`).
    pub toggled: &'a [String],
    /// The row tapped but not saved yet, as `(instance_id, model)`.
    pub pending: Option<(&'a str, &'a str)>,
}

/// Use the same selection and presentation as Desktop. A row's action is fixed at
/// projection time, so clearing a search cannot turn a concrete pick into a family.
pub(crate) fn build_model_picker(
    catalog: &ModelCatalog,
    loaded: bool,
    thread: &PickerThread,
    input: &PickerInput<'_>,
) -> FfiModelPicker {
    let current = thread.selection();
    let editing = input
        .pending
        .map(|(id, action)| (id, thread.effective_model(catalog, id, action)))
        .or(current);
    let query = input.query.trim().to_lowercase();
    let narrowed = !query.is_empty();
    let row = |m: &ModelOption, action: &str| {
        let presentation = m.presentation();
        FfiModelPickerRow {
            instance_id: m.instance_id.clone(),
            model: action.to_owned(),
            label: presentation.label,
            version: presentation.version,
            update_hint: presentation.update_hint,
            subtitle: if m.family.is_some() && action == m.slug {
                m.slug.clone()
            } else {
                m.sub_provider.clone().unwrap_or_default()
            },
            is_default: m.is_default,
            is_legacy: m.is_legacy,
            selected: editing.is_some_and(|(id, selected)| {
                id == m.instance_id && (selected == action || selected == m.slug)
            }),
            controls: model_controls(m, Some(&thread.options)),
        }
    };
    let editing_row = editing.and_then(|(instance, action)| {
        offered_model(catalog, instance, action).map(|m| row(m, action))
    });

    let sections = catalog
        .providers
        .iter()
        .filter(|group| group.offers_models())
        .filter_map(|group| {
            let models: Vec<&ModelOption> = group
                .models
                .iter()
                .filter(|m| !catalog.is_hidden(m))
                .filter(|m| {
                    if narrowed {
                        m.matches_query(&query)
                    } else {
                        !m.is_legacy
                    }
                })
                .collect();
            // Keep a provider with only search results reachable from the provider page.
            if models.is_empty()
                && (narrowed || !group.models.iter().any(|m| !catalog.is_hidden(m)))
            {
                return None;
            }
            let default_expanded = PRIMARY_DRIVERS.contains(&group.driver.as_str())
                || thread.instance_id.as_deref() == Some(group.instance_id.as_str());
            let overridden = input.toggled.contains(&group.instance_id);
            let collapsed = !narrowed && (default_expanded == overridden);
            Some(FfiModelPickerSection {
                instance_id: group.instance_id.clone(),
                driver: group.driver.clone(),
                label: group.display_name.clone(),
                collapsible: !narrowed,
                collapsed,
                model_count: u32::try_from(models.len()).unwrap_or(u32::MAX),
                models: if collapsed {
                    Vec::new()
                } else {
                    models
                        .into_iter()
                        .map(|m| row(m, m.picker_selection(&query)))
                        .collect()
                },
            })
        })
        .collect();

    let selected_driver = thread
        .instance_id
        .as_deref()
        .and_then(|id| catalog.driver_for_instance(id))
        .map(str::to_owned);
    let selected = current
        .and_then(|(instance, model)| catalog.selection_model(instance, model))
        .map(ModelOption::presentation);
    let has_pending = input.pending.is_some() && editing != current;

    FfiModelPicker {
        loaded,
        selected_driver,
        selected_label: selected
            .as_ref()
            .map(|p| p.label.clone())
            .or_else(|| thread.model.clone()),
        selected_version: selected.as_ref().and_then(|p| p.version.clone()),
        selected_update_hint: selected.and_then(|p| p.update_hint),
        editing_row,
        sections,
        has_pending,
    }
}

fn offered_model<'a>(
    catalog: &'a ModelCatalog,
    instance_id: &str,
    model: &str,
) -> Option<&'a ModelOption> {
    if !catalog.offers(instance_id, model) {
        return None;
    }
    catalog.selection_model(instance_id, model)
}

/// `commitPendingModel`: Save sends the pick only while the thread's catalog offers it.
pub(crate) fn model_to_save(
    catalog: &ModelCatalog,
    thread: &PickerThread,
    instance_id: &str,
    model: &str,
    changes: &std::collections::HashMap<String, String>,
) -> SaveDecision {
    let model = thread.effective_model(catalog, instance_id, model);
    let current = thread.selection() == Some((instance_id, model));
    if current && changes.is_empty() {
        return SaveDecision::Unchanged;
    }
    let Some(offered) = offered_model(catalog, instance_id, model) else {
        return SaveDecision::Unavailable;
    };
    // An existing thread keeps its other server settings on an effort edit. A
    // new override inherits only supported options, even on the default model.
    let mut options = if thread.is_draft {
        draft_options(offered, &thread.options)
    } else if current {
        thread.options.clone()
    } else {
        offered
            .supported_options(&thread.options)
            .unwrap_or_default()
    };
    let controls = model_controls(offered, Some(&options));
    for (id, value) in changes {
        let Some(control) = controls
            .iter()
            .find(|control| control.id == *id && control.values.contains(value))
        else {
            return SaveDecision::Unavailable;
        };
        options.insert(
            id.clone(),
            if control.toggle {
                serde_json::Value::Bool(value == "true")
            } else {
                serde_json::Value::String(value.clone())
            },
        );
    }
    SaveDecision::Send {
        instance_id: instance_id.to_owned(),
        model: model.to_owned(),
        options: (!options.is_empty()).then_some(options),
    }
}

#[cfg(test)]
mod tests {
    use conn_contract::ServerProvidersItemItem;
    use serde_json::{Value, json};

    use super::*;

    fn provider(
        id: &str,
        driver: &str,
        name: &str,
        models: Value,
    ) -> Option<ServerProvidersItemItem> {
        let value = json!({
            "instanceId": id,
            "driver": driver,
            "displayName": name,
            "enabled": true,
            "installed": true,
            "status": "ready",
            "auth": { "status": "authenticated" },
            "checkedAt": "2026-11-24T00:00:00Z",
            "models": models,
        });
        Some(serde_json::from_value(value).expect("provider decodes"))
    }

    fn catalog() -> ModelCatalog {
        ModelCatalog::from_providers(&[
            provider(
                "claudeAgent",
                "claudeAgent",
                "Claude",
                json!([
                    { "slug": "sonnet", "name": "Claude Sonnet 4.5", "isCustom": false, "isDefault": true },
                    { "slug": "opus-3", "name": "Claude Opus 3", "isCustom": false, "isLegacy": true },
                ]),
            ),
            provider(
                "grok",
                "grok",
                "Grok",
                json!([{ "slug": "grok-build", "name": "Grok Build", "isCustom": false }]),
            ),
        ])
    }

    fn thread(instance: &str, model: &str) -> PickerThread {
        PickerThread {
            instance_id: Some(instance.to_owned()),
            model: Some(model.to_owned()),
            ..PickerThread::default()
        }
    }

    #[test]
    fn pinned_release_checks_only_its_own_family_row_and_reselecting_keeps_the_pin() {
        let models = json!([
            {"name":"Opus", "slug":"claude-opus-5-6", "isCustom":false, "capabilities":{
                "family":{"key":"opus","label":"Opus","version":"5.6"},
                "optionDescriptors":[{"type":"boolean","id":"fastMode","label":"Fast"}]
            }},
            {"name":"Sonnet", "slug":"claude-sonnet-5-5", "isCustom":false,
             "capabilities":{"family":{"key":"sonnet","label":"Sonnet","version":"5.5"}}},
            {"name":"Opus", "slug":"claude-opus-5-5", "isCustom":false, "isLegacy":true,
             "capabilities":{"family":{"key":"opus","label":"Opus","version":"5.5"}}}
        ]);
        let catalog = ModelCatalog::from_providers(&[
            provider("claude-work", "claudeAgent", "Work", models.clone()),
            provider("claude-home", "claudeAgent", "Home", models),
        ]);
        let pinned = thread("claude-work", "claude-opus-5-6");
        let browse = |thread, pending| {
            build_model_picker(
                &catalog,
                true,
                thread,
                &PickerInput {
                    pending,
                    ..Default::default()
                },
            )
        };
        let picker = browse(&pinned, None);
        let row = &picker.sections[0].models[0];
        assert_eq!(
            row.model, "opus",
            "a fresh choice still sends the family key"
        );
        assert!(
            row.selected,
            "the concrete server pin checks its family row"
        );
        assert!(!picker.sections[0].models[1].selected);
        assert!(!picker.sections[1].models[0].selected);

        let again = browse(&pinned, Some((&row.instance_id, &row.model)));
        assert!(!again.has_pending);
        assert_eq!(again.editing_row, picker.editing_row);
        assert_eq!(
            model_to_save(
                &catalog,
                &pinned,
                &row.instance_id,
                &row.model,
                &Default::default()
            ),
            SaveDecision::Unchanged
        );
        let changes = std::collections::HashMap::from([("fastMode".to_owned(), "true".to_owned())]);
        assert_eq!(
            model_to_save(&catalog, &pinned, &row.instance_id, &row.model, &changes),
            SaveDecision::Send {
                instance_id: "claude-work".into(),
                model: "claude-opus-5-6".into(),
                options: Some(OptionMap::from_iter([("fastMode".into(), json!(true))]))
            }
        );

        let legacy = thread("claude-work", "claude-opus-5-5");
        assert!(!browse(&legacy, None).sections[0].models[0].selected);
        let upgrade = browse(&legacy, Some(("claude-work", "opus")));
        assert!(upgrade.has_pending && upgrade.sections[0].models[0].selected);
        let explicit = browse(&legacy, Some(("claude-work", "claude-opus-5-6")));
        assert!(explicit.has_pending && explicit.sections[0].models[0].selected);
        assert_eq!(
            explicit.editing_row.expect("explicit choice").model,
            "claude-opus-5-6"
        );
    }

    #[test]
    fn family_refresh_keeps_the_active_report_and_explicit_search_action() {
        use conn_state::{ThreadState, providers::ServerConfigState};

        let mut state = ServerConfigState::new();
        let mut selected = thread("claude-work", "opus");
        selected.options.insert("fastMode".into(), json!(true));
        let refresh = |state: &mut ServerConfigState, models| {
            let item = provider("claude-work", "claudeAgent", "Claude", models);
            state.apply(
                serde_json::from_value(json!({
                    "version": 1, "type": "providerStatuses", "payload": {"providers": [item]}
                }))
                .expect("provider statuses"),
            );
            state.thread_catalog(&selected.scope())
        };
        let mut old = json!({
            "name":"Native Opus", "slug":"claude-opus-5-5", "isCustom":false,
            "capabilities":{
                "family":{"key":"opus","label":"Opus","version":"5.5","newerVersion":"5.6"},
                "optionDescriptors":[{"type":"boolean","id":"fastMode","label":"Fast"}]
            }
        });
        let before = refresh(&mut state, json!([old]));
        let initial = build_model_picker(&before, true, &selected, &PickerInput::default());
        let row = &initial.sections[0].models[0];
        assert!(row.selected);
        assert_eq!(
            (&*row.model, &*row.label, row.version.as_deref()),
            ("opus", "Opus", Some("5.5"))
        );
        assert_eq!(
            row.update_hint.as_deref(),
            Some("5.6 available — update CLI")
        );
        assert_eq!(initial.selected_update_hint, row.update_hint);
        assert_eq!(initial.selected_version, row.version);
        assert_eq!(row.controls[0].current, "true");
        assert_eq!(
            model_to_save(
                &before,
                &thread("claude-work", "other"),
                &row.instance_id,
                &row.model,
                &Default::default()
            ),
            SaveDecision::Send {
                instance_id: "claude-work".into(),
                model: "opus".into(),
                options: None
            }
        );
        assert_eq!(
            model_to_save(
                &before,
                &selected,
                "other-node",
                "opus",
                &Default::default()
            ),
            SaveDecision::Unavailable
        );

        let mut active = ThreadState::new("thread");
        let event = |sequence: i64, kind: &str, payload: Value| {
            serde_json::from_value(json!({"kind":"event","sequence":sequence,
                "event":{"id":format!("ev-{sequence}"),"threadId":"thread","occurredAt":"2026-12-01T12:00:00Z",
                    "type":kind,"payload":payload}
            })).expect("thread event")
        };
        active.apply(event(1,"run.created",json!({
            "id":"run","threadId":"thread","ordinal":1,"status":"running",
            "providerInstanceId":"claude-work","modelSelection":{"instanceId":"claude-work","model":"opus"},
            "userMessageId":"message","activeAttemptId":"attempt","requestedAt":"2026-12-01T12:00:00Z"
        })));
        assert_eq!(
            crate::types::build_thread_snapshot(&active, None, &before).active_executed_model,
            None
        );
        active.apply(event(
            2,
            "provider-turn.updated",
            json!({
                "id":"turn","ordinal":1,"status":"running","nodeId":"node","providerThreadId":"pt",
                "runAttemptId":"attempt","model":"claude-opus-5-5"
            }),
        ));
        let report = |catalog| {
            crate::types::build_thread_snapshot(&active, None, catalog).active_executed_model
        };
        assert_eq!(report(&before).as_deref(), Some("claude-opus-5-5"));

        old["isLegacy"] = json!(true);
        old["capabilities"]["family"]["newerVersion"] = Value::Null;
        let after = refresh(
            &mut state,
            json!([old,
                {"name":"Independent","slug":"independent","isCustom":false},
                {"name":"Native Opus","slug":"new-release","isCustom":false,
                 "capabilities":{"family":{"key":"opus","label":"Opus","version":"5.6"}}}
            ]),
        );
        let latest = build_model_picker(&after, true, &selected, &PickerInput::default());
        assert_eq!(latest.sections[0].models.len(), 1);
        assert_eq!(latest.selected_version.as_deref(), Some("5.6"));
        assert_eq!(latest.selected_update_hint, None);
        assert_eq!(report(&after).as_deref(), Some("claude-opus-5-5"));
        let search = |query| {
            build_model_picker(
                &after,
                true,
                &selected,
                &PickerInput {
                    query,
                    ..Default::default()
                },
            )
        };
        let results = search(" 5.5 ");
        let legacy = &results.sections[0].models[0];
        assert!(legacy.is_legacy && !legacy.selected);
        assert_eq!(legacy.subtitle, "claude-opus-5-5");
        assert_eq!(search("5.6").sections[0].models[0].model, "new-release");
        assert_eq!(
            search("independent").sections[0].models[0].model,
            "independent"
        );
        let pending = PickerInput {
            pending: Some((&legacy.instance_id, &legacy.model)),
            ..Default::default()
        };
        let settings = build_model_picker(&after, true, &selected, &pending);
        assert!(settings.has_pending);
        assert_eq!(settings.sections[0].models.len(), 1);
        assert!(!settings.sections[0].models[0].selected);
        let editing = settings
            .editing_row
            .expect("search pick remains editable after clearing search");
        assert_eq!(editing.version.as_deref(), Some("5.5"));
        assert_eq!(
            model_to_save(
                &after,
                &selected,
                &editing.instance_id,
                &editing.model,
                &Default::default()
            ),
            SaveDecision::Send {
                instance_id: "claude-work".into(),
                model: "claude-opus-5-5".into(),
                options: Some(selected.options.clone())
            }
        );
        let explicit = PickerThread {
            options: selected.options.clone(),
            ..thread("claude-work", "claude-opus-5-5")
        };
        let pinned = build_model_picker(&after, true, &explicit, &PickerInput::default());
        assert_eq!(pinned.selected_version.as_deref(), Some("5.5"));
        assert_eq!(pinned.editing_row, Some(editing));
    }

    #[test]
    fn missing_version_and_older_peers_do_not_borrow_another_instances_metadata() {
        let catalog = ModelCatalog::from_providers(&[
            provider(
                "node-a",
                "codex",
                "A",
                json!([{
                    "name":"GPT 6.3 Astra", "slug":"gpt-6.3-astra", "isCustom":false,
                    "capabilities":{"family":{"key":"astra","label":"Astra"}}
                }]),
            ),
            provider(
                "node-b",
                "codex",
                "B",
                json!([{
                    "name":"Older peer", "slug":"gpt-6.3-astra", "isCustom":false
                }]),
            ),
        ]);
        let picker = |node, model| {
            build_model_picker(
                &catalog,
                true,
                &thread(node, model),
                &PickerInput::default(),
            )
        };
        let current = picker("node-a", "astra");
        assert_eq!(current.selected_label.as_deref(), Some("Astra"));
        assert_eq!(current.selected_version, None);
        assert_eq!(current.sections[0].models[0].version, None);
        let old = picker("node-b", "gpt-6.3-astra");
        assert_eq!(old.selected_label.as_deref(), Some("Older peer"));
        assert_eq!(old.sections[1].models[0].model, "gpt-6.3-astra");
        assert_eq!(old.selected_update_hint, None);
        assert_eq!(
            picker("node-b", "astra").selected_label.as_deref(),
            Some("astra")
        );
    }

    #[test]
    fn primary_sections_open_and_others_fold_until_toggled() {
        let claude = thread("claudeAgent", "sonnet");
        let picker = build_model_picker(&catalog(), true, &claude, &PickerInput::default());
        assert_eq!(
            picker.selected_driver.as_deref(),
            Some("claudeAgent"),
            "chip icon follows the instance"
        );
        assert_eq!(
            picker.selected_label.as_deref(),
            Some("Claude Sonnet 4.5"),
            "chip names the model"
        );
        let first = &picker.sections[0];
        assert!(!first.collapsed, "a primary driver starts expanded");
        assert_eq!(
            first.models.len(),
            1,
            "legacy models stay out of default rows"
        );
        assert!(
            first.models[0].selected && first.models[0].is_default,
            "the applied model is checked"
        );
        let grok = &picker.sections[1];
        assert!(
            grok.collapsed && grok.models.is_empty(),
            "other drivers start folded"
        );
        assert_eq!(
            grok.model_count, 1,
            "a folded section still counts its models"
        );

        let toggled = ["grok".to_owned()];
        let input = PickerInput {
            toggled: &toggled,
            ..PickerInput::default()
        };
        let opened = build_model_picker(&catalog(), true, &claude, &input);
        assert!(
            !opened.sections[1].collapsed,
            "a toggle opens a folded section"
        );
    }

    #[test]
    fn pending_pick_moves_the_check_and_search_opens_everything() {
        let input = PickerInput {
            query: " build ",
            pending: Some(("grok", "grok-build")),
            ..PickerInput::default()
        };
        let picker = build_model_picker(&catalog(), true, &thread("claudeAgent", "sonnet"), &input);
        assert!(
            picker.has_pending,
            "a pick that differs from the thread is pending"
        );
        assert_eq!(
            picker.sections.len(),
            1,
            "search keeps only matching sections"
        );
        let grok = &picker.sections[0];
        assert!(
            !grok.collapsible && !grok.collapsed,
            "a search shows every match"
        );
        assert!(
            grok.models[0].selected,
            "the pending pick carries the check"
        );
    }

    #[test]
    fn save_sends_only_a_model_the_catalog_still_offers() {
        let claude = thread("claudeAgent", "sonnet");
        let mut with_speed = catalog();
        with_speed.providers[0].models[0]
            .descriptors
            .push(ModelOptionDescriptor::Boolean {
                id: "fastMode".into(),
                label: "Fast mode".into(),
                current_value: Some(false),
            });
        let changes = std::collections::HashMap::from([("fastMode".to_owned(), "true".to_owned())]);
        assert_eq!(
            model_to_save(&with_speed, &claude, "claudeAgent", "sonnet", &changes),
            SaveDecision::Send {
                instance_id: "claudeAgent".into(),
                model: "sonnet".into(),
                options: Some(OptionMap::from_iter([("fastMode".into(), json!(true))]))
            }
        );
        assert_eq!(
            model_to_save(&with_speed, &claude, "grok", "grok-build", &changes),
            SaveDecision::Unavailable
        );
        assert_eq!(
            model_to_save(
                &catalog(),
                &claude,
                "grok",
                "grok-build",
                &Default::default()
            ),
            SaveDecision::Send {
                instance_id: "grok".to_owned(),
                model: "grok-build".to_owned(),
                options: None
            },
            "an offered pick is sent"
        );
        assert_eq!(
            model_to_save(
                &catalog(),
                &claude,
                "claudeAgent",
                "sonnet",
                &Default::default()
            ),
            SaveDecision::Unchanged,
            "the thread's own model sends nothing"
        );
        // The pick was offered when tapped, then the provider dropped it before Save.
        let after = ModelCatalog::from_providers(&[
            provider(
                "claudeAgent",
                "claudeAgent",
                "Claude",
                json!([{ "slug": "sonnet", "name": "Claude Sonnet 4.5", "isCustom": false }]),
            ),
            provider("grok", "grok", "Grok", json!([])),
        ]);
        assert_eq!(
            model_to_save(&after, &claude, "grok", "grok-build", &Default::default()),
            SaveDecision::Unavailable,
            "a model removed between select and Save is not sent"
        );
    }

    #[test]
    fn picker_lists_ready_instances_before_the_first_run_and_after_a_completed_turn() {
        let instance = |id, driver, slug| {
            provider(
                id,
                driver,
                id,
                json!([{ "slug": slug, "name": slug, "isCustom": false }]),
            )
            .expect("provider")
        };
        let mut disabled = instance("codex-off", "codex", "gpt");
        disabled.enabled = false;
        let mut config = conn_state::providers::ServerConfigState::new();
        config.apply(
            serde_json::from_value(json!({
                "version": 1, "type": "providerStatuses", "payload": { "providers": [
                    instance("claude-work", "claudeAgent", "sonnet"),
                    instance("codex-work", "codex", "gpt"),
                    instance("ag-work", "antigravity", "gemini"),
                    disabled
                ]}
            }))
            .expect("provider statuses"),
        );

        let updates: Value = serde_json::from_str(include_str!(
            "../../conn-state/tests/fixtures/shell_thread_updates.json"
        ))
        .expect("shell updates");
        let mut new = updates[0]["thread"].clone();
        new["providerInstanceId"] = json!("ag-work");
        new["modelSelection"] = json!({"instanceId":"ag-work", "model":"gemini"});
        new["projectId"] = json!("p");
        new["worktreePath"] = json!("/w");
        let mut completed = new.clone();
        let now = "2026-11-24T00:00:00Z";
        completed["status"] = json!("completed");
        completed["latestRunId"] = json!("run-ag");
        completed["latestRunCompletedAt"] = json!(now);
        completed["latestUserMessageAt"] = json!(now);
        completed["latestVisibleMessage"] = json!({
            "id": "reply", "role": "assistant", "text": "Done", "updatedAt": now
        });
        completed["itemCount"] = json!(2);
        completed["visibleItemCount"] = json!(2);

        for shell in [new, completed] {
            let shell: ThreadShell = serde_json::from_value(shell).expect("shell thread");
            let thread = PickerThread::from_shell(&shell);
            let scope = thread.scope();
            assert_eq!((scope.project_id, scope.cwd), (Some("p"), Some("/w")));
            let catalog = config.thread_catalog(&scope);
            let picker = build_model_picker(&catalog, true, &thread, &PickerInput::default());
            let ids: Vec<_> = picker
                .sections
                .iter()
                .map(|section| section.instance_id.as_str())
                .collect();
            assert_eq!(
                ids,
                ["claude-work", "codex-work", "ag-work"],
                "status {:?}",
                shell.status
            );
        }
    }
}
