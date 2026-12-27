//! What was seen of the running app for each delivery of an automated Linux task, and where people see it.
//!
//! The node classifies the complete pinned diff once, beside the delivery check ([`orbit_proto::preview`]). [`record`]
//! keeps one result per task, handoff and commit before the check settles, so the reviewer's prompt, the task receipt
//! and the pull request all read the same row:
//!
//! - `not_applicable`: the known diff touches no web view. Nothing else runs for it.
//! - `verified`: a capture of exactly this commit showed every view, and the Hub holds each screenshot.
//! - `infra_unavailable`: the browser runtime, the app or a service it needs was missing.
//! - `unverified`: anything else, an unknown diff and a missing result included.
//!
//! The result belongs to its commit. A later head starts again, also one that an approval was carried to. It informs and
//! never gates: no admission rule reads it.
//!
//! Screenshots are private. They are rows of the Hub's database and leave it only through the revision page
//! (`task:preview`) and its images (`task:preview:image`), for a caller with Hub access or for the task's own Instance,
//! whose reviewer opens them through Conn Server. They go when the task is archived, is destroyed or ended
//! [`RETENTION`] ago.

use std::fmt::Write as _;

use axum::{
    Extension as RequestExtension, Json,
    extract::Path,
    http::{HeaderMap, HeaderName, header},
    response::{IntoResponse, Response},
};
use chrono::{DateTime, TimeDelta, Utc};
use laravel::container::Inject;
use orbit_extension::{Caller, HUB_ORIGIN, Host, HostResult, PreviewPng, Refusal, VouchedInstance};
use orbit_hub_operations::task::{DeliveryStage, DeliveryStageState as State};
use orbit_proto::{
    instance_check::Commit,
    preview::{Capture, CaptureOutcome, MAX_LABEL, MAX_VIEWS, Preview},
};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};

use crate::{
    database_error as db,
    store::{self, Row, sql, ts},
    tasks,
    workflow::{self, PendingCheck},
};

/// How long after its task ended a screenshot stays.
const RETENTION: TimeDelta = TimeDelta::days(90);

const REMOVED: &str = "The screenshots were removed with the task's temporary evidence.";
const UNRECORDED: &str = "No preview result was recorded for this revision.";
/// Shown wherever proof is missing, to people and to the reviewer.
const INFORMATIONAL: &str = "Missing preview proof is informational. It is no reason to request changes or to hold the merge. A defect someone observes still counts.";

/// One recorded view.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Shown {
    position: i64,
    view: String,
    action: String,
    /// Whether the Hub holds its screenshot.
    held: bool,
    sha256: Option<String>,
    width: Option<i64>,
    height: Option<i64>,
}

/// The result shown for one commit of a task.
#[derive(Debug, Clone)]
pub(crate) struct Evidence {
    task: i64,
    commit: String,
    pub state: State,
    pub detail: String,
    /// `None` when no row was recorded.
    at: Option<String>,
    affected: Option<i64>,
    paths: Vec<String>,
    views: Vec<Shown>,
}

fn state_name(state: State) -> &'static str {
    match state {
        State::Verified => "verified",
        State::InfraUnavailable => "infra_unavailable",
        State::NotApplicable => "not_applicable",
        _ => "unverified",
    }
}

fn state_of(name: &str) -> State {
    match name {
        "verified" => State::Verified,
        "infra_unavailable" => State::InfraUnavailable,
        "not_applicable" => State::NotApplicable,
        _ => State::Unverified,
    }
}

fn title(state: State) -> &'static str {
    match state {
        State::Verified => "Verified",
        State::InfraUnavailable => "Preview unavailable (informational)",
        State::NotApplicable => "Not applicable",
        _ => "Unverified (informational)",
    }
}

/// A capture's own label as shown everywhere: no host, query or fragment, no credential, and only characters that mean
/// nothing to HTML, Markdown or GitHub.
fn label(text: &str) -> String {
    let text = text.split_once("://").map_or(text, |(_, rest)| {
        rest.find('/').map_or("/", |path| &rest[path..])
    });
    let text = text.split(['?', '#']).next().unwrap_or_default();
    let text: String = orbit_redact::redact_credentials(text)
        .chars()
        .take(MAX_LABEL)
        .map(|c| {
            if c.is_alphanumeric() || " -_.:/(),+".contains(c) {
                c
            } else {
                '_'
            }
        })
        .collect();
    let text = text.trim();
    if text.is_empty() {
        "-".into()
    } else {
        text.into()
    }
}

fn count(n: usize, one: &str) -> String {
    format!("{n} {one}{}", if n == 1 { "" } else { "s" })
}

// ---- record ----

/// Whether previews apply to `task` at all: an automated task on Linux.
async fn applies(task: &Row) -> HostResult<bool> {
    Ok(!task.mode.is_interactive()
        && workflow::store::provisioned_runner(task.id).await?.is_none()
        // The Mac it ran on outlives its Instance.
        && store::start_record(task.id).await?.is_none_or(|start| start.host.is_none()))
}

/// The commit the pull request's diff starts at, when the check of `pending` still has something to find out about its
/// preview. A conflict round pins the target commit it merges, and later rounds of the task contain that commit.
pub(crate) async fn base(task: &Row, pending: &PendingCheck) -> HostResult<Option<Commit>> {
    if !applies(task).await? {
        return Ok(None);
    }
    let settled = sql(
        "SELECT 1 FROM task_previews WHERE task_id = ?1 AND handoff_id = ?2 AND commit_sha = ?3
         AND state IN ('verified', 'not_applicable')",
    )?
    .bind(task.id)
    .bind(pending.handoff_id)
    .bind(pending.commit.as_str())
    .scalar::<i64>()
    .await
    .map_err(db)?;
    if settled.is_some() {
        return Ok(None);
    }
    if let Some(round) = &pending.merge_round {
        return Ok(Some(round.base.clone()));
    }
    let last = sql(
        "SELECT base_sha FROM task_previews WHERE task_id = ?1 AND base_sha IS NOT NULL
         ORDER BY id DESC LIMIT 1",
    )?
    .bind(task.id)
    .scalar::<String>()
    .await
    .map_err(db)?;
    if let Some(base) = last.as_deref().and_then(Commit::parse) {
        return Ok(Some(base));
    }
    workflow::store::starting_commit(task.id).await
}

/// One view of a capture with the screenshot the Hub took, if it could.
struct Taken {
    view: String,
    action: String,
    png: Option<PreviewPng>,
}

/// The result of what the node answered. `taken` holds the capture's views.
fn judge(preview: Option<&Preview>, commit: &Commit, taken: &[Taken]) -> (State, String) {
    let unverified = |detail: String| (State::Unverified, detail);
    let Some(preview) = preview else {
        return unverified(
            "The change could not be compared with its base, so whether it touches the UI is unknown.".into(),
        );
    };
    if preview.affected == 0 {
        return (
            State::NotApplicable,
            "The change touches no web view.".into(),
        );
    }
    let touched = count(
        usize::try_from(preview.affected).unwrap_or(usize::MAX),
        "web file",
    );
    let Some(capture) = &preview.capture else {
        return unverified(format!(
            "No screenshots were taken. The change touches {touched}."
        ));
    };
    if capture.commit != *commit {
        return unverified("The capture showed another commit, so it does not count.".into());
    }
    let held = taken.iter().filter(|view| view.png.is_some()).count();
    match capture.outcome {
        CaptureOutcome::RuntimeMissing => (
            State::InfraUnavailable,
            "The task instance has no browser runtime.".into(),
        ),
        CaptureOutcome::ServiceUnavailable => (
            State::InfraUnavailable,
            "The app or a service it needs did not run.".into(),
        ),
        CaptureOutcome::Captured if held > 0 && held == capture.views.len() => (
            State::Verified,
            format!("{} captured on this commit.", count(held, "view")),
        ),
        CaptureOutcome::Captured if capture.views.is_empty() => {
            unverified("The capture showed no view.".into())
        }
        CaptureOutcome::TimedOut => unverified("The capture timed out.".into()),
        CaptureOutcome::Failed | CaptureOutcome::Other if held == 0 => {
            unverified("The capture failed.".into())
        }
        _ => unverified(format!(
            "The capture is incomplete: {held} of {} arrived.",
            count(capture.views.len(), "screenshot")
        )),
    }
}

/// Takes the capture's screenshots from the node. One that is missing or damaged leaves its view without one.
async fn take(host: &dyn Host, instance: i64, capture: &Capture) -> Vec<Taken> {
    let mut taken = Vec::new();
    for view in capture.views.iter().take(MAX_VIEWS) {
        let png = match &view.image {
            Some(image) => host.take_preview_image(instance, image).await.ok(),
            None => None,
        };
        taken.push(Taken {
            view: label(&view.view),
            action: label(&view.action),
            png,
        });
    }
    taken
}

/// Keeps what the check of delivery `handoff` found out about commit `commit`, whose diff was asked from `base`. Runs
/// before the check settles and outside its transaction. It never fails the check: without a row the commit reads as not
/// verified.
pub(crate) async fn record(
    host: &dyn Host,
    task: i64,
    instance: i64,
    (handoff, commit, base): (i64, &Commit, &Commit),
    preview: Option<Preview>,
) {
    // An answer about other commits says nothing about this one.
    let preview = preview.filter(|preview| preview.commit == *commit && preview.base == *base);
    let taken = match preview
        .as_ref()
        .and_then(|p| p.capture.as_ref().filter(|_| p.affected > 0))
    {
        Some(capture) if capture.commit == *commit => take(host, instance, capture).await,
        _ => Vec::new(),
    };
    let (state, detail) = judge(preview.as_ref(), commit, &taken);
    let result = Outcome {
        task,
        handoff: Some(handoff),
        commit,
        preview: preview.as_ref(),
    };
    if let Err(error) = result.keep(state, &detail, &taken).await {
        tracing::warn!(task, code = error.code, "Could not keep the preview result");
        // Screenshots the Hub does not hold prove nothing.
        let detail = "The screenshots could not be stored.";
        if !taken.is_empty()
            && let Err(error) = result.keep(State::Unverified, detail, &[]).await
        {
            tracing::warn!(
                task,
                code = error.code,
                "Could not keep the preview failure"
            );
        }
    }
}

struct Outcome<'a> {
    task: i64,
    handoff: Option<i64>,
    commit: &'a Commit,
    preview: Option<&'a Preview>,
}

impl Outcome<'_> {
    /// Stores the result with its screenshots in one transaction. A repeated check of the same delivery keeps what an
    /// earlier one proved: only a verified result replaces one that has screenshots or knows the diff better.
    async fn keep(&self, state: State, detail: &str, taken: &[Taken]) -> HostResult<()> {
        tasks::transaction(async {
            let earlier = sql(
                "SELECT p.id, p.state IN ('verified', 'not_applicable')
                        OR EXISTS (SELECT 1 FROM task_preview_views v WHERE v.preview_id = p.id AND v.png IS NOT NULL)
                        OR (?4 AND p.base_sha IS NOT NULL)
                 FROM task_previews p WHERE p.task_id = ?1 AND p.handoff_id IS ?2 AND p.commit_sha = ?3",
            )?
            .bind(self.task)
            .bind(self.handoff)
            .bind(self.commit.as_str())
            .bind(self.preview.is_none())
            .select_one()
            .await
            .map_err(db)?;
            if let Some(row) = earlier {
                let (id, stands): (i64, bool) = (row.try_get(0).map_err(db)?, row.try_get(1).map_err(db)?);
                if stands && state != State::Verified {
                    return Ok(());
                }
                sql("DELETE FROM task_previews WHERE id = ?1")?
                    .bind(id)
                    .statement()
                    .await
                    .map_err(db)?;
            }
            let paths: Vec<String> = self
                .preview
                .iter()
                .flat_map(|preview| &preview.paths)
                .map(|path| crate::receipt::clip(&orbit_redact::redact_credentials(path), 256))
                .collect();
            let id = sql(
                "INSERT INTO task_previews
                    (task_id, handoff_id, commit_sha, base_sha, state, detail, affected, paths, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9) RETURNING id",
            )?
            .bind(self.task)
            .bind(self.handoff)
            .bind(self.commit.as_str())
            .bind(self.preview.map(|preview| preview.base.as_str()))
            .bind(state_name(state))
            .bind(detail)
            .bind(self.preview.map(|preview| i64::from(preview.affected)))
            .bind(json!(paths).to_string())
            .bind(ts(Utc::now()))
            .scalar::<i64>()
            .await
            .map_err(db)?
            .ok_or_else(|| workflow::store::invalid_record("missing preview ID"))?;
            for (position, view) in (1_i64..).zip(taken) {
                let png = view.png.as_ref();
                sql(
                    "INSERT INTO task_preview_views (preview_id, position, view, action, sha256, width, height, png)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                )?
                .bind(id)
                .bind(position)
                .bind(view.view.as_str())
                .bind(view.action.as_str())
                .bind(png.map(|png| sha256(&png.bytes)))
                .bind(png.map(|png| i64::from(png.width)))
                .bind(png.map(|png| i64::from(png.height)))
                .bind(png.map(|png| png.bytes.clone()))
                .statement()
                .await
                .map_err(db)?;
            }
            Ok(())
        })
        .await
    }
}

fn sha256(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .fold(String::with_capacity(64), |mut hex, byte| {
            let _ = write!(hex, "{byte:02x}");
            hex
        })
}

/// A proven clean update moved the pull request from `previous` to `head`. The task's own diff is the same, so a change
/// without UI still has none. Nobody saw `head` run: no screenshot moves with the approval. In the caller's transaction.
pub(crate) async fn moved(task: i64, previous: &Commit, head: &Commit) -> HostResult<()> {
    sql(
        "INSERT INTO task_previews (task_id, commit_sha, base_sha, state, detail, affected, paths, created_at)
         SELECT task_id, ?3, base_sha,
                CASE state WHEN 'not_applicable' THEN state ELSE 'unverified' END,
                CASE state WHEN 'not_applicable' THEN detail
                     ELSE 'No screenshots were taken after the base branch update. Those of an earlier revision do not count.' END,
                affected, paths, ?4
         FROM task_previews WHERE task_id = ?1 AND commit_sha = ?2
           AND NOT EXISTS (SELECT 1 FROM task_previews WHERE task_id = ?1 AND commit_sha = ?3)
         ORDER BY id DESC LIMIT 1",
    )?
    .bind(task)
    .bind(previous.as_str())
    .bind(head.as_str())
    .bind(ts(Utc::now()))
    .statement()
    .await
    .map_err(db)?;
    Ok(())
}

// ---- clean up ----

/// Removes the screenshots of the tasks that `which` selects. The result stays, and no longer counts as verified.
macro_rules! remove {
    ($which:literal, $bind:expr) => {
        for statement in [
            concat!(
                "UPDATE task_previews SET state = CASE state WHEN 'verified' THEN 'unverified' ELSE state END, detail = ?2
                 WHERE EXISTS (SELECT 1 FROM task_preview_views v WHERE v.preview_id = task_previews.id AND v.png IS NOT NULL)
                   AND task_id IN (", $which, ")"
            ),
            concat!(
                "UPDATE task_preview_views SET png = NULL WHERE png IS NOT NULL AND ?2 <> ''
                   AND preview_id IN (SELECT id FROM task_previews WHERE task_id IN (", $which, "))"
            ),
        ] {
            sql(statement)?.bind($bind).bind(REMOVED).statement().await.map_err(db)?;
        }
    };
}

/// Removes task `task`'s screenshots, in the caller's transaction.
pub(crate) async fn purge(task: i64) -> HostResult<()> {
    remove!("?1", task);
    Ok(())
}

/// Removes the screenshots of every task that ended [`RETENTION`] before `now`.
pub(crate) async fn expire(now: DateTime<Utc>) -> HostResult<()> {
    let before = ts(now - RETENTION);
    tasks::transaction(async {
        remove!("SELECT id FROM tasks WHERE ended_at < ?1", before.as_str());
        Ok(())
    })
    .await
}

// ---- read ----

/// The recorded result of commit `commit`: one that proves it, else the latest.
async fn recorded(task: i64, commit: &str) -> HostResult<Option<Evidence>> {
    let Some(row) = sql(
        "SELECT id, commit_sha, state, detail, created_at, affected, paths FROM task_previews
         WHERE task_id = ?1 AND commit_sha = lower(?2) ORDER BY state = 'verified' DESC, id DESC LIMIT 1",
    )?
    .bind(task)
    .bind(commit)
    .select_one()
    .await
    .map_err(db)?
    else {
        return Ok(None);
    };
    let id: i64 = row.try_get(0).map_err(db)?;
    let views = sql("SELECT position, view, action, png IS NOT NULL, sha256, width, height FROM task_preview_views
         WHERE preview_id = ?1 ORDER BY position")?
    .bind(id)
    .select()
    .await
    .map_err(db)?
    .iter()
    .map(|row| {
        Ok(Shown {
            position: row.try_get(0)?,
            view: row.try_get(1)?,
            action: row.try_get(2)?,
            held: row.try_get(3)?,
            sha256: row.try_get(4)?,
            width: row.try_get(5)?,
            height: row.try_get(6)?,
        })
    })
    .collect::<laravel::Result<Vec<_>>>()
    .map_err(db)?;
    let state: String = row.try_get(2).map_err(db)?;
    let paths: String = row.try_get(6).map_err(db)?;
    Ok(Some(Evidence {
        task,
        commit: row.try_get(1).map_err(db)?,
        state: state_of(&state),
        detail: row.try_get(3).map_err(db)?,
        at: Some(row.try_get(4).map_err(db)?),
        affected: row.try_get(5).map_err(db)?,
        paths: serde_json::from_str(&paths).unwrap_or_default(),
        views,
    }))
}

/// The result of commit `commit` of `task`, or `None` for a task without automated previews: an interactive one, or one
/// on a macOS runner.
pub(crate) async fn of(task: &Row, commit: &str) -> HostResult<Option<Evidence>> {
    if let Some(evidence) = recorded(task.id, commit).await? {
        return Ok(Some(evidence));
    }
    Ok(applies(task).await?.then(|| Evidence {
        task: task.id,
        commit: commit.to_ascii_lowercase(),
        state: State::Unverified,
        detail: UNRECORDED.into(),
        at: None,
        affected: None,
        paths: Vec::new(),
        views: Vec::new(),
    }))
}

impl Evidence {
    /// The revision page, once there is a result to show.
    fn url(&self) -> Option<String> {
        (self.at.is_some() && self.state != State::NotApplicable)
            .then(|| format!("{HUB_ORIGIN}{}", self.path()))
    }

    fn path(&self) -> String {
        format!("/api/v1/tasks/{}/previews/{}", self.task, self.commit)
    }

    pub(crate) fn stage(&self) -> DeliveryStage {
        DeliveryStage {
            state: self.state,
            detail: Some(self.detail.clone()),
            url: self.url(),
            at: self.at.as_deref().map(super::delivery::rfc3339),
        }
    }

    /// What the reviewer reads in its prompt.
    pub(crate) fn brief(&self, out: &mut String) {
        let _ = writeln!(
            out,
            "- UI preview of {}: {}. {}",
            self.commit,
            title(self.state),
            self.detail
        );
        for view in &self.views {
            let _ = write!(out, "  - {} · {}: ", view.view, view.action);
            let _ = if view.held {
                writeln!(
                    out,
                    "open it with orbit_review_read, view preview, task {}, image {}",
                    self.task, view.position
                )
            } else {
                writeln!(out, "no screenshot")
            };
        }
        if !matches!(self.state, State::Verified | State::NotApplicable) {
            let _ = writeln!(
                out,
                "  - Absent preview proof alone is informational: never a finding, a change request or a reason to withhold approval. Defects you observe in the code or a screenshot remain reviewable."
            );
        }
    }

    /// The section of the pull request's body.
    fn section(&self) -> String {
        let mut out = format!(
            "{OPEN}\n### UI preview\n\n**{}** at `{}`. {}\n",
            title(self.state),
            self.commit,
            self.detail
        );
        if !self.views.is_empty() {
            out.push_str("\n| View | Action | Screenshot |\n| --- | --- | --- |\n");
            for view in &self.views {
                let held = if view.held { "captured" } else { "missing" };
                let _ = writeln!(out, "| {} | {} | {held} |", view.view, view.action);
            }
        }
        if let Some(url) = self.url() {
            let _ = writeln!(
                out,
                "\n[Open the preview evidence of this revision]({url}) (needs Hub access)"
            );
        }
        if !matches!(self.state, State::Verified | State::NotApplicable) {
            let _ = writeln!(out, "\n{INFORMATIONAL}");
        }
        out.push_str(CLOSE);
        out
    }

    fn json(&self, superseded_by: Option<&str>) -> Value {
        let path = self.path();
        json!({
            "task_id": self.task,
            "commit": self.commit,
            "state": self.state,
            "detail": self.detail,
            "at": self.at.as_deref().map(super::delivery::rfc3339),
            "superseded_by": superseded_by,
            "affected": self.affected,
            "paths": self.paths,
            "views": self.views.iter().map(|view| json!({
                "image": view.position,
                "view": view.view,
                "action": view.action,
                "url": view.held.then(|| format!("{path}/images/{}", view.position)),
                "sha256": view.sha256,
                "width": view.width,
                "height": view.height,
            })).collect::<Vec<_>>(),
        })
    }

    fn html(&self, superseded_by: Option<&str>) -> String {
        let mut out = format!(
            "<!doctype html><html lang=\"en\"><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width\">\
             <title>UI preview of task #{0}</title><style>{STYLE}</style>\
             <h1>UI preview of task #{0}</h1><p>Revision <code>{1}</code></p>\
             <p><strong>{2}</strong></p><p>{3}</p>",
            self.task,
            escape(&self.commit),
            title(self.state),
            escape(&self.detail)
        );
        if let Some(later) = superseded_by {
            let _ = write!(
                out,
                "<p class=\"note\">A later revision was published: <a href=\"{HUB_ORIGIN}/api/v1/tasks/{}/previews/{1}\"><code>{1}</code></a>. This page shows the earlier one only.</p>",
                self.task,
                escape(later)
            );
        }
        if !matches!(self.state, State::Verified | State::NotApplicable) {
            let _ = write!(out, "<p class=\"note\">{INFORMATIONAL}</p>");
        }
        for view in &self.views {
            let name = format!("{} · {}", escape(&view.view), escape(&view.action));
            let _ = write!(out, "<figure><figcaption>{name}</figcaption>");
            let _ = if view.held {
                write!(
                    out,
                    "<img src=\"{}/images/{}\" alt=\"{name}\">",
                    escape(&self.path()),
                    view.position
                )
            } else {
                write!(out, "<p class=\"note\">No screenshot.</p>")
            };
            out.push_str("</figure>");
        }
        if !self.paths.is_empty() {
            out.push_str("<h2>Changed web files</h2><ul>");
            for path in &self.paths {
                let _ = write!(out, "<li><code>{}</code></li>", escape(path));
            }
            out.push_str("</ul>");
        }
        out
    }
}

const STYLE: &str = "body{font:16px/1.5 system-ui;margin:2rem auto;max-width:72rem;padding:0 1rem}\
    img{max-width:100%;border:1px solid #8886}figure{margin:2rem 0}figcaption{font-weight:600;margin-bottom:.5rem}\
    .note{opacity:.75}code{overflow-wrap:anywhere}:root{color-scheme:light dark}";

fn escape(text: &str) -> String {
    text.chars()
        .fold(String::with_capacity(text.len()), |mut out, c| {
            match c {
                '&' => out.push_str("&amp;"),
                '<' => out.push_str("&lt;"),
                '>' => out.push_str("&gt;"),
                '"' => out.push_str("&quot;"),
                '\'' => out.push_str("&#39;"),
                c => out.push(c),
            }
            out
        })
}

// ---- pull request ----

const OPEN: &str = "<!-- orbit:ui-preview -->";
const CLOSE: &str = "<!-- /orbit:ui-preview -->";

/// `body` without any preview section, such as one a reviewer copied from the open pull request.
fn without_section(body: &str) -> String {
    let mut kept = String::with_capacity(body.len());
    let mut rest = body;
    while let Some((before, section)) = rest.split_once(OPEN) {
        kept.push_str(before);
        rest = section.split_once(CLOSE).map_or("", |(_, after)| after);
    }
    kept.push_str(rest);
    kept.replace(CLOSE, "").trim_end().to_owned()
}

/// The pull request body for `commit`: `body` with one section about exactly that revision.
pub(crate) async fn body(task: &Row, commit: &Commit, body: &str) -> HostResult<String> {
    Ok(match of(task, commit.as_str()).await? {
        Some(evidence) => format!("{}\n\n{}", without_section(body), evidence.section()),
        None => body.to_owned(),
    })
}

// ---- HTTP ----

/// The later revision that replaced published commit `commit`, if one did.
async fn superseded_by(task: i64, commit: &str) -> HostResult<Option<String>> {
    sql(
        "SELECT lower(last.commit_sha) FROM task_published_revisions last
         WHERE last.id = (SELECT max(id) FROM task_published_revisions WHERE task_id = ?1)
           AND lower(last.commit_sha) <> ?2
           AND EXISTS (SELECT 1 FROM task_published_revisions WHERE task_id = ?1 AND lower(commit_sha) = ?2)",
    )?
    .bind(task)
    .bind(commit)
    .scalar::<String>()
    .await
    .map_err(db)
}

/// Refuses every caller but one with Hub access and the task's own Instance. An Instance is held to its own task even
/// when its node has Hub access.
async fn authorize(
    host: &dyn Host,
    caller: &Caller,
    vouched: Option<VouchedInstance>,
    task: i64,
) -> HostResult<()> {
    let allowed = match vouched {
        Some(VouchedInstance(instance)) => store::task_instance(task)
            .await?
            .is_some_and(|binding| binding.instance_id == Some(instance)),
        None => host.hub_access(caller).await?,
    };
    if allowed {
        Ok(())
    } else {
        Err(Refusal::new(
            403,
            "node_access.required",
            "A task's preview evidence needs Hub access, or the task's own Instance.",
        ))
    }
}

fn not_found() -> Refusal {
    Refusal::new(404, "not_found", "The task has no such preview evidence.")
}

const PRIVATE: [(HeaderName, &str); 4] = [
    (header::CACHE_CONTROL, "private, no-cache"),
    (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
    (header::REFERRER_POLICY, "no-referrer"),
    (
        HeaderName::from_static("cross-origin-resource-policy"),
        "same-origin",
    ),
];

/// `task:preview`: the evidence of one revision, as a page for a browser and as JSON for anyone else.
pub(crate) async fn page_route(
    RequestExtension(caller): RequestExtension<Caller>,
    vouched: Option<RequestExtension<VouchedInstance>>,
    host: Inject<dyn Host>,
    Path((task, commit)): Path<(String, String)>,
    headers: HeaderMap,
) -> HostResult<Response> {
    let task = tasks::task_id(&json!(task))?;
    authorize(&*host, &caller, vouched.map(|v| v.0), task).await?;
    let commit = Commit::parse(&commit).ok_or_else(not_found)?;
    let evidence = recorded(task, commit.as_str())
        .await?
        .ok_or_else(not_found)?;
    let later = superseded_by(task, commit.as_str()).await?;
    let browser = headers.get_all(header::ACCEPT).iter().any(|accept| {
        accept
            .to_str()
            .is_ok_and(|accept| accept.contains("text/html"))
    });
    let answer = if browser {
        (
            [
                (header::CONTENT_TYPE, "text/html; charset=utf-8"),
                (
                    header::CONTENT_SECURITY_POLICY,
                    "default-src 'none'; img-src 'self'; style-src 'unsafe-inline'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'",
                ),
            ],
            evidence.html(later.as_deref()),
        )
            .into_response()
    } else {
        Json(json!({ "data": evidence.json(later.as_deref()) })).into_response()
    };
    Ok((PRIVATE, [(header::VARY, "accept")], answer).into_response())
}

/// `task:preview:image`: one screenshot of a revision.
pub(crate) async fn image_route(
    RequestExtension(caller): RequestExtension<Caller>,
    vouched: Option<RequestExtension<VouchedInstance>>,
    host: Inject<dyn Host>,
    Path((task, commit, image)): Path<(String, String, String)>,
) -> HostResult<Response> {
    let task = tasks::task_id(&json!(task))?;
    authorize(&*host, &caller, vouched.map(|v| v.0), task).await?;
    let (Some(commit), Ok(image)) = (Commit::parse(&commit), image.parse::<i64>()) else {
        return Err(not_found());
    };
    // The same result the page shows, so a position never names another capture's view.
    let row = sql("SELECT v.png, v.sha256 FROM task_preview_views v
         WHERE v.position = ?3 AND v.png IS NOT NULL AND v.preview_id = (
             SELECT id FROM task_previews WHERE task_id = ?1 AND commit_sha = ?2
             ORDER BY state = 'verified' DESC, id DESC LIMIT 1)")?
    .bind(task)
    .bind(commit.as_str())
    .bind(image)
    .select_one()
    .await
    .map_err(db)?
    .ok_or_else(not_found)?;
    let png: Vec<u8> = row.try_get(0).map_err(db)?;
    let recorded: String = row.try_get(1).map_err(db)?;
    if sha256(&png) != recorded {
        tracing::warn!(task, image, "A preview screenshot is not the one recorded");
        return Err(not_found());
    }
    Ok((
        PRIVATE,
        [
            (header::CONTENT_TYPE, "image/png".to_owned()),
            (header::ETAG, format!("\"{recorded}\"")),
        ],
        png,
    )
        .into_response())
}
