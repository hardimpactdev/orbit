//! Public Gateway release request validation and retained revision selection.

use laravel::axum::http::StatusCode;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::release_layout::{Inventory, RollbackError, is_sha};
use crate::{
    activity_http::{Answer, error},
    public_http::strict_body,
};

#[derive(Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum ReleaseRequest {
    Deploy { commit: String, reconcile: bool },
    Rollback { release: String },
}

impl ReleaseRequest {
    pub(super) fn parse(release: Option<&str>, body: &[u8]) -> Result<Self, Answer> {
        if let Some(release) = release {
            strict_body(body, &[], true)?;
            return Ok(Self::Rollback {
                release: release.into(),
            });
        }

        let fields = strict_body(body, &["commit", "reconcile"], false)?;
        let php_blank = |value: &str| {
            value
                .trim_matches([' ', '\t', '\n', '\r', '\0', '\u{b}'])
                .is_empty()
        };
        let mut errors = serde_json::Map::new();
        if fields
            .get("reconcile")
            .is_some_and(|value| !value.is_boolean() && !value.as_str().is_some_and(php_blank))
        {
            errors.insert(
                "reconcile".into(),
                json!(["The reconcile field must be true or false."]),
            );
        }
        let commit = fields.get("commit").and_then(Value::as_str);
        let messages = match fields.get("commit") {
            None | Some(Value::Null) => json!(["The commit field is required."]),
            Some(Value::String(value)) if php_blank(value) => {
                json!(["The commit field is required."])
            }
            Some(Value::Array(value)) if value.is_empty() => {
                json!(["The commit field is required."])
            }
            Some(Value::Object(value)) if value.is_empty() => {
                json!(["The commit field is required."])
            }
            Some(value) if !value.is_string() => json!([
                "The commit field must be a string.",
                "The commit field format is invalid."
            ]),
            _ if !commit.is_some_and(is_sha) => json!(["The commit field format is invalid."]),
            _ => Value::Null,
        };
        if !messages.is_null() {
            errors.insert("commit".into(), messages);
        }
        if !errors.is_empty() {
            return Err(error(
                StatusCode::UNPROCESSABLE_ENTITY,
                "validation.failed",
                "The request data is invalid.",
                Value::Object(errors),
            ));
        }
        Ok(Self::Deploy {
            commit: commit.unwrap_or_default().into(),
            reconcile: fields.get("reconcile").and_then(Value::as_bool) == Some(true),
        })
    }

    pub(crate) fn command(&self) -> &'static str {
        match self {
            Self::Deploy { .. } => "gateway:release:deploy",
            Self::Rollback { .. } => "gateway:release:rollback",
        }
    }

    pub(crate) fn valid(&self) -> bool {
        match self {
            Self::Deploy { commit, .. } => is_sha(commit),
            Self::Rollback { release } => super::release_layout::is_id(release),
        }
    }

    pub(super) fn revision<'b>(&'b self, inventory: &'b Inventory) -> Result<&'b str, Answer> {
        let release = match self {
            Self::Deploy { commit, .. } => return Ok(commit),
            Self::Rollback { release } => release,
        };
        inventory.rollback_commit(release).map_err(|failure| {
            let (code, message) = match failure {
                RollbackError::InvalidId => (
                    "gateway.release_id_invalid",
                    "A release id is the first 12 hex digits of its commit.".into(),
                ),
                RollbackError::AlreadyCurrent => (
                    "gateway.release_already_current",
                    format!("Release [{release}] is already current."),
                ),
                RollbackError::NotPrepared => (
                    "gateway.release_not_prepared",
                    if inventory.containers {
                        format!(
                            "Release [{release}] is not the stopped old release of this Gateway."
                        )
                    } else {
                        format!("Release [{release}] is not a retained release.")
                    },
                ),
            };
            error(StatusCode::UNPROCESSABLE_ENTITY, code, &message, json!({}))
        })
    }
    /// Select the serving release before fetching any external artifacts.
    pub(super) fn previous<'b>(
        &self,
        inventory: &'b Inventory,
        commit: &str,
    ) -> Result<&'b str, Answer> {
        let rollback = matches!(self, Self::Rollback { .. });
        let reconcile = matches!(
            self,
            Self::Deploy {
                reconcile: true,
                ..
            }
        );
        let candidate = commit.get(..12).unwrap_or_default();
        let same_revision = inventory.current.as_deref() == Some(candidate);
        let retained = inventory.commits.values().any(|sha| sha == commit);
        let conflict = |code, message| error(StatusCode::CONFLICT, code, message, json!({}));

        if inventory.containers && rollback && (same_revision || !retained) {
            return Err(error(
                StatusCode::UNPROCESSABLE_ENTITY,
                "gateway.release_not_prepared",
                "Only the stopped old release of this Gateway can be restored.",
                json!({}),
            ));
        }
        if inventory.containers && !rollback && !reconcile && retained && !same_revision {
            return Err(conflict(
                "gateway.release_downgrade",
                "The containerized Gateway deploys newer commits only. Roll back to the stopped old release, deploy a corrective commit, or reconcile the serving revision.",
            ));
        }
        let previous = inventory.current.as_deref().ok_or_else(|| {
            conflict(
                "gateway.release_not_adopted",
                "The Gateway is not running from a release. Run gateway:release:adopt first.",
            )
        })?;
        if reconcile
            && (!inventory.containers
                || inventory.commits.get(previous).map(String::as_str) != Some(commit))
        {
            return Err(conflict(
                "gateway.release_reconcile_not_live",
                "Reconciliation requires the full commit of the serving Gateway container.",
            ));
        }
        if inventory.containers && !reconcile && same_revision {
            return Err(conflict(
                "gateway.release_already_current",
                "This release already serves traffic.",
            ));
        }
        Ok(previous)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deploy_validates_commit_and_strict_reconcile() {
        let invalid = ReleaseRequest::parse(None, br#"{"commit":"abcd","reconcile":1}"#)
            .unwrap_err()
            .1;
        assert_eq!(
            invalid["error"]["details"]["commit"][0],
            "The commit field format is invalid."
        );
        assert_eq!(
            invalid["error"]["details"]["reconcile"][0],
            "The reconcile field must be true or false."
        );
        let commit = "a".repeat(40);
        let body = format!(r#"{{"reconcile":true,"commit":"{commit}"}}"#);
        assert_eq!(
            ReleaseRequest::parse(None, body.as_bytes()),
            Ok(ReleaseRequest::Deploy {
                commit,
                reconcile: true
            })
        );
    }

    #[test]
    fn rollback_accepts_empty_list_and_names_layout_specific_refusal() {
        let request = ReleaseRequest::parse(Some("aaaaaaaaaaaa"), b" [] ").unwrap();
        let inventory = Inventory {
            containers: true,
            current: None,
            commits: Default::default(),
        };
        let refusal = request.revision(&inventory).unwrap_err().1;
        assert_eq!(
            refusal["error"]["message"],
            "Release [aaaaaaaaaaaa] is not the stopped old release of this Gateway."
        );
        assert!(ReleaseRequest::parse(Some("aaaaaaaaaaaa"), br#"{"force":true}"#).is_err());
    }
    #[test]
    fn retained_container_revision_requires_rollback() {
        let live = "a".repeat(40);
        let old = "b".repeat(40);
        let inventory = Inventory {
            containers: true,
            current: Some(live[..12].into()),
            commits: [
                (live[..12].into(), live.clone()),
                (old[..12].into(), old.clone()),
            ]
            .into(),
        };
        let request = ReleaseRequest::Deploy {
            commit: old.clone(),
            reconcile: false,
        };
        let refusal = request.previous(&inventory, &old).unwrap_err().1;
        assert_eq!(refusal["error"]["code"], "gateway.release_downgrade");
        let request = ReleaseRequest::Rollback {
            release: old[..12].into(),
        };
        let commit = request.revision(&inventory).unwrap();
        assert_eq!(request.previous(&inventory, commit).unwrap(), &live[..12]);
    }
}
