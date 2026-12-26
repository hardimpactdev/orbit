//! Annotations that another store owns: the Orbit Hub, for the Orbit Project this Conn Server's
//! Instance serves (8D-1a Pt2c-i). [`Annotations`](super::Annotations) asks the
//! [`ManagedAnnotations`] hook first. When it names a [`ManagedScope`], every read and change
//! of that project goes to the hook only. A failed hook call fails the call: nothing falls
//! back to the local SQLite table. Pre-send draft captures (`sourceDraftId` without a thread)
//! stay staged in the local table until their thread launches; then the launch replays each
//! [`StagedAnnotation`] through [`ManagedAnnotations::replay`] and removes the staged row only
//! after the store confirmed it (8D-1a Pt2c-ii).

use std::path::PathBuf;

use conn_contract::{AnnotationCapture, AnnotationRemoveInputScope};
use conn_engine::BoxFuture;
use conn_mcp::{AnnotationViewer, ClaimCheck};
use serde_json::Value;

use super::AnnotationError;

/// A pre-send draft capture staged in the local table: owned by a draft, not yet by a thread.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StagedAnnotation {
    pub annotation_id: String,
    pub comment: String,
    /// The capture's other fields, as stored (`payload_json`).
    pub payload_json: String,
    /// Its screenshot file, when it has one on disk.
    pub screenshot: Option<PathBuf>,
}

impl StagedAnnotation {
    /// The capture as its client sent it, without the screenshot. A stored payload this
    /// version cannot read is refused: the row stays staged.
    pub fn capture(&self) -> Result<AnnotationCapture, AnnotationError> {
        let unreadable = || {
            AnnotationError::invalid(&format!(
                "The staged capture {} cannot be read, so it stays on this server.",
                self.annotation_id
            ))
        };
        let Ok(Value::Object(mut fields)) = serde_json::from_str::<Value>(&self.payload_json)
        else {
            return Err(unreadable());
        };
        fields.remove("screenshot");
        fields.insert("id".into(), Value::String(self.annotation_id.clone()));
        fields.insert("comment".into(), Value::String(self.comment.clone()));
        conn_contract::from_json(Value::Object(fields)).map_err(|_| unreadable())
    }
}

/// A project whose annotations the hook owns.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ManagedScope {
    /// The Conn Server project id (`project:<hash>` or a project row's id).
    pub project_id: String,
    /// The Orbit Project id from `/etc/orbit/instance`.
    pub orbit_project_id: i64,
}

/// The store that owns a managed project's annotations. Each record it answers has the shape
/// of a local one (`id`, `comment`, `projectId`, `number`, `revision`, `status`, ...), with
/// the Conn Server project id as `projectId`.
pub trait ManagedAnnotations: Send + Sync + std::fmt::Debug {
    /// `Some` when this store owns `project_id`'s annotations, `None` when they stay local.
    /// An error fails the call: a project that might be managed is never served locally.
    fn scope(
        &self,
        project_id: String,
    ) -> BoxFuture<'_, Result<Option<ManagedScope>, AnnotationError>>;

    /// The annotations `viewer` sees, by number.
    fn list(
        &self,
        scope: ManagedScope,
        viewer: AnnotationViewer,
    ) -> BoxFuture<'_, Result<Vec<Value>, AnnotationError>>;

    /// A new annotation owned by `thread_id`. A repeated capture answers the stored one.
    fn create(
        &self,
        scope: ManagedScope,
        capture: AnnotationCapture,
        thread_id: String,
    ) -> BoxFuture<'_, Result<Value, AnnotationError>>;

    fn update(
        &self,
        scope: ManagedScope,
        id: String,
        comment: String,
        viewer: AnnotationViewer,
    ) -> BoxFuture<'_, Result<Value, AnnotationError>>;

    fn claim(
        &self,
        scope: ManagedScope,
        id: Option<String>,
        caller: Option<String>,
    ) -> BoxFuture<'_, Result<Option<Value>, AnnotationError>>;

    fn complete(
        &self,
        scope: ManagedScope,
        id: String,
        summary: Option<String>,
        check: ClaimCheck,
        viewer: AnnotationViewer,
    ) -> BoxFuture<'_, Result<Value, AnnotationError>>;

    fn release(
        &self,
        scope: ManagedScope,
        id: String,
        summary: Option<String>,
        question: bool,
        check: ClaimCheck,
        viewer: AnnotationViewer,
    ) -> BoxFuture<'_, Result<Value, AnnotationError>>;

    /// Replays the staged draft capture `staged` for its launched thread `thread_id`: creates
    /// it (a repeat answers the stored one) and, when it has a screenshot, uploads the file's
    /// bytes (the same bytes again replay). Answers the stored record only after both are
    /// confirmed; any failure fails, and the caller keeps the row staged.
    fn replay(
        &self,
        scope: ManagedScope,
        staged: StagedAnnotation,
        thread_id: String,
    ) -> BoxFuture<'_, Result<Value, AnnotationError>>;

    /// Removes `ids`, else every annotation `filter` keeps; answers the removed ids.
    fn remove(
        &self,
        scope: ManagedScope,
        ids: Option<Vec<String>>,
        filter: Option<AnnotationRemoveInputScope>,
    ) -> BoxFuture<'_, Result<Vec<String>, AnnotationError>>;
}

/// The folder a project works in, for deciding whether it is the checkout this Conn Server serves.
pub trait ProjectRoots: Send + Sync + std::fmt::Debug {
    fn root(&self, project_id: String) -> BoxFuture<'_, Result<Option<PathBuf>, String>>;
}
