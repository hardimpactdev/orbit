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
//! The result belongs to its delivery and commit. A commit delivered twice has two, each with its own link, and what is
//! reviewed and published is the delivery whose check passed ([`selected`]). A later check of the same delivery reuses the
//! classification and may only add stronger proof. A later head starts again, also one that an approval was carried to:
//! the pull request's section then follows it ([`refreshed`]). It informs and never gates: no admission rule reads it.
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
    preview::{Capture, CaptureOutcome, MAX_VIEWS, Preview},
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

/// The result of one delivery of a commit, or of a head that a base update made.
#[derive(Debug, Clone)]
pub(crate) struct Evidence {
    task: i64,
    /// Its row, which never changes and names it in every link. `None` when nothing was recorded.
    id: Option<i64>,
    commit: String,
    pub state: State,
    pub detail: String,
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

/// What the check of a delivery still has to find out about its preview.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Plan {
    /// The commit the pull request's diff starts at. `None` once this delivery's diff is known: a repeated check never
    /// reads it again.
    pub base: Option<Commit>,
}

/// The plan for the check of `pending`, or `None` for a task without automated previews. A conflict round pins the target
/// commit it merges, and later rounds of the task contain that commit.
pub(crate) async fn plan(task: &Row, pending: &PendingCheck) -> HostResult<Option<Plan>> {
    if !applies(task).await? {
        return Ok(None);
    }
    let known = sql("SELECT 1 FROM task_previews
         WHERE task_id = ?1 AND handoff_id = ?2 AND commit_sha = ?3 AND base_sha IS NOT NULL")?
    .bind(task.id)
    .bind(pending.handoff_id)
    .bind(pending.commit.as_str())
    .scalar::<i64>()
    .await
    .map_err(db)?;
    if known.is_some() {
        return Ok(Some(Plan { base: None }));
    }
    if let Some(round) = &pending.merge_round {
        return Ok(Some(Plan {
            base: Some(round.base.clone()),
        }));
    }
    let last = sql(
        "SELECT base_sha FROM task_previews WHERE task_id = ?1 AND base_sha IS NOT NULL
         ORDER BY id DESC LIMIT 1",
    )?
    .bind(task.id)
    .scalar::<String>()
    .await
    .map_err(db)?;
    let base = match last.as_deref().and_then(Commit::parse) {
        Some(base) => Some(base),
        None => workflow::store::starting_commit(task.id).await?,
    };
    Ok(Some(Plan { base }))
}

/// One view of a capture with the screenshot the Hub took, if it could.
struct Taken {
    view: String,
    action: &'static str,
    png: Option<PreviewPng>,
}

/// The result of a change that touches `affected` web files, `None` while its diff is unknown, and of what a capture showed.
/// `taken` holds the capture's views.
fn judge(
    affected: Option<u32>,
    capture: Option<&Capture>,
    commit: &Commit,
    taken: &[Taken],
) -> (State, String) {
    let unverified = |detail: String| (State::Unverified, detail);
    let Some(affected) = affected else {
        return unverified(
            "The change could not be compared with its base, so whether it touches the UI is unknown.".into(),
        );
    };
    if affected == 0 {
        return (
            State::NotApplicable,
            "The change touches no web view.".into(),
        );
    }
    let Some(capture) = capture else {
        let touched = count(usize::try_from(affected).unwrap_or(usize::MAX), "web file");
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
            view: view.view.as_str().to_owned(),
            action: view.action.label(),
            png,
        });
    }
    taken
}

/// The delivery a check looked at.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Delivery<'a> {
    pub task: i64,
    pub instance: i64,
    pub handoff: i64,
    pub commit: &'a Commit,
}

/// What is saved about a delivery already.
struct Saved {
    id: i64,
    state: State,
    /// The known classification: its base, how many web files it touches, and the first of them.
    known: Option<(String, u32, Vec<String>)>,
    /// Whether the Hub holds a screenshot of it.
    held: bool,
}

/// Keeps what the check of `delivery`, planned as `plan`, found out. Runs before the check settles and outside its
/// transaction. It never fails the check: without a row the commit reads as not verified.
///
/// A classification counts once, and what is saved changes only for new evidence: the first known diff, or a capture that
/// is no weaker than the one before.
pub(crate) async fn record(
    host: &dyn Host,
    delivery: Delivery<'_>,
    plan: &Plan,
    preview: Option<Preview>,
    capture: Option<Capture>,
) {
    if let Err(error) = delivery.record(host, plan, preview, capture).await {
        tracing::warn!(
            task = delivery.task,
            code = error.code,
            "Could not keep the preview result"
        );
    }
}

impl Delivery<'_> {
    async fn record(
        &self,
        host: &dyn Host,
        plan: &Plan,
        preview: Option<Preview>,
        capture: Option<Capture>,
    ) -> HostResult<()> {
        let saved = self.saved().await?;
        // An answer about other commits says nothing about this one.
        let answered = preview
            .filter(|p| p.commit == *self.commit && Some(&p.base) == plan.base.as_ref())
            .map(|p| {
                let paths = p
                    .paths
                    .iter()
                    .map(|path| crate::receipt::clip(&orbit_redact::redact_credentials(path), 256));
                (p.base.as_str().to_owned(), p.affected, paths.collect())
            });
        let reused = saved.as_ref().and_then(|saved| saved.known.clone());
        if let Some(saved) = &saved
            && (matches!(saved.state, State::Verified | State::NotApplicable)
                || (capture.is_none() && (reused.is_some() || answered.is_none())))
        {
            return Ok(());
        }
        let known = reused.or(answered);
        let affected = known.as_ref().map(|(_, affected, _)| *affected);
        // A change without UI, or one nobody could read, costs no transfer.
        let capture = capture.filter(|_| affected.is_some_and(|affected| affected > 0));
        let taken = match &capture {
            Some(capture) if capture.commit == *self.commit => {
                take(host, self.instance, capture).await
            }
            _ => Vec::new(),
        };
        let (state, detail) = judge(affected, capture.as_ref(), self.commit, &taken);
        let held = saved.as_ref().is_some_and(|saved| saved.held);
        if held && state != State::Verified {
            return Ok(());
        }
        let row = saved.map(|saved| saved.id);
        let kept = self.keep(row, known.as_ref(), state, &detail, &taken).await;
        if kept.is_err() && !taken.is_empty() && !held {
            // Screenshots the Hub does not hold prove nothing.
            let detail = "The screenshots could not be stored.";
            let unproven = State::Unverified;
            return self.keep(row, known.as_ref(), unproven, detail, &[]).await;
        }
        kept
    }

    async fn saved(&self) -> HostResult<Option<Saved>> {
        sql(
            "SELECT p.id, p.state, p.base_sha, p.affected, p.paths,
                    EXISTS (SELECT 1 FROM task_preview_views v WHERE v.preview_id = p.id AND v.png IS NOT NULL)
             FROM task_previews p WHERE p.task_id = ?1 AND p.handoff_id = ?2 AND p.commit_sha = ?3",
        )?
        .bind(self.task)
        .bind(self.handoff)
        .bind(self.commit.as_str())
        .select_one()
        .await
        .map_err(db)?
        .map(|row| {
            let (state, base): (String, Option<String>) = (row.try_get(1)?, row.try_get(2)?);
            let (affected, paths): (Option<i64>, String) = (row.try_get(3)?, row.try_get(4)?);
            Ok(Saved {
                id: row.try_get(0)?,
                state: state_of(&state),
                known: base.zip(affected).map(|(base, affected)| {
                    (
                        base,
                        u32::try_from(affected).unwrap_or(u32::MAX),
                        serde_json::from_str(&paths).unwrap_or_default(),
                    )
                }),
                held: row.try_get(5)?,
            })
        })
        .transpose()
        .map_err(db)
    }

    /// Stores the result with its screenshots in one transaction, in row `row` when it has one: links keep their row.
    async fn keep(
        &self,
        row: Option<i64>,
        known: Option<&(String, u32, Vec<String>)>,
        state: State,
        detail: &str,
        taken: &[Taken],
    ) -> HostResult<()> {
        tasks::transaction(async {
            let id = sql(
                "INSERT INTO task_previews
                    (id, task_id, handoff_id, commit_sha, base_sha, state, detail, affected, paths, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
                 ON CONFLICT (id) DO UPDATE SET base_sha = excluded.base_sha, state = excluded.state,
                     detail = excluded.detail, affected = excluded.affected, paths = excluded.paths,
                     created_at = excluded.created_at
                 RETURNING id",
            )?
            .bind(row)
            .bind(self.task)
            .bind(self.handoff)
            .bind(self.commit.as_str())
            .bind(known.map(|(base, ..)| base.as_str()))
            .bind(state_name(state))
            .bind(detail)
            .bind(known.map(|(_, affected, _)| i64::from(*affected)))
            .bind(json!(known.map_or(&[][..], |(_, _, paths)| paths)).to_string())
            .bind(ts(Utc::now()))
            .scalar::<i64>()
            .await
            .map_err(db)?
            .ok_or_else(|| workflow::store::invalid_record("missing preview ID"))?;
            sql("DELETE FROM task_preview_views WHERE preview_id = ?1")?
                .bind(id)
                .statement()
                .await
                .map_err(db)?;
            for (position, view) in (1_i64..).zip(taken) {
                let png = view.png.as_ref();
                sql(
                    "INSERT INTO task_preview_views (preview_id, position, view, action, sha256, width, height, png)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                )?
                .bind(id)
                .bind(position)
                .bind(view.view.as_str())
                .bind(view.action)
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
    let Some(id) = selected(task, previous.as_str()).await? else {
        return Ok(());
    };
    sql(
        "INSERT INTO task_previews (task_id, commit_sha, base_sha, state, detail, affected, paths, created_at)
         SELECT task_id, ?2, base_sha,
                CASE state WHEN 'not_applicable' THEN state ELSE 'unverified' END,
                CASE state WHEN 'not_applicable' THEN detail
                     ELSE 'No screenshots were taken after the base branch update. Those of an earlier revision do not count.' END,
                affected, paths, ?3
         FROM task_previews p WHERE p.id = ?1
           AND NOT EXISTS (SELECT 1 FROM task_previews WHERE task_id = p.task_id AND commit_sha = ?2 AND handoff_id IS NULL)",
    )?
    .bind(id)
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

/// The row that stands for commit `commit` wherever only the commit is named: that of the delivery whose check passed last,
/// which is the one that is reviewed and published, or that of a head no delivery made.
async fn selected(task: i64, commit: &str) -> HostResult<Option<i64>> {
    sql("SELECT max(id) FROM task_previews WHERE task_id = ?1 AND commit_sha = lower(?2) AND handoff_id IS (
             SELECT c.handoff_id FROM task_checks c JOIN task_handoffs h ON h.id = c.handoff_id
             WHERE c.task_id = ?1 AND h.kind = 'delivery' AND lower(c.commit_sha) = lower(?2) AND c.status = 'passed'
             ORDER BY c.id DESC LIMIT 1)")?
    .bind(task)
    .bind(commit)
    .scalar::<Option<i64>>()
    .await
    .map_err(db)
    .map(Option::flatten)
}

/// Row `id`, when it is about commit `commit` of task `task`.
async fn load(task: i64, commit: &str, id: i64) -> HostResult<Option<Evidence>> {
    let Some(row) = sql(
        "SELECT commit_sha, state, detail, created_at, affected, paths FROM task_previews
         WHERE id = ?1 AND task_id = ?2 AND commit_sha = lower(?3)",
    )?
    .bind(id)
    .bind(task)
    .bind(commit)
    .select_one()
    .await
    .map_err(db)?
    else {
        return Ok(None);
    };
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
    let state: String = row.try_get(1).map_err(db)?;
    let paths: String = row.try_get(5).map_err(db)?;
    Ok(Some(Evidence {
        task,
        id: Some(id),
        commit: row.try_get(0).map_err(db)?,
        state: state_of(&state),
        detail: row.try_get(2).map_err(db)?,
        at: Some(row.try_get(3).map_err(db)?),
        affected: row.try_get(4).map_err(db)?,
        paths: serde_json::from_str(&paths).unwrap_or_default(),
        views,
    }))
}

/// The result of commit `commit` as it is reviewed and published ([`selected`]), or `None` for a task without automated
/// previews: an interactive one, or one on a macOS runner.
pub(crate) async fn of(task: &Row, commit: &str) -> HostResult<Option<Evidence>> {
    shown(task, commit, selected(task.id, commit).await?).await
}

/// The result of delivery `handoff` of commit `commit`, whatever another delivery of the same commit has.
pub(crate) async fn of_delivery(
    task: &Row,
    handoff: i64,
    commit: &str,
) -> HostResult<Option<Evidence>> {
    let id = sql("SELECT id FROM task_previews WHERE task_id = ?1 AND handoff_id = ?2 AND commit_sha = lower(?3)")?
        .bind(task.id)
        .bind(handoff)
        .bind(commit)
        .scalar::<i64>()
        .await
        .map_err(db)?;
    shown(task, commit, id).await
}

async fn shown(task: &Row, commit: &str, id: Option<i64>) -> HostResult<Option<Evidence>> {
    if let Some(id) = id
        && let Some(evidence) = load(task.id, commit, id).await?
    {
        return Ok(Some(evidence));
    }
    Ok(applies(task).await?.then(|| Evidence {
        task: task.id,
        id: None,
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
        (self.state != State::NotApplicable)
            .then(|| self.path())
            .flatten()
            .map(|path| format!("{HUB_ORIGIN}{path}"))
    }

    fn path(&self) -> Option<String> {
        self.id
            .map(|id| format!("/api/v1/tasks/{}/previews/{}/{id}", self.task, self.commit))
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
            let _ = write!(
                out,
                "  - {}. {} · {}: ",
                view.position, view.view, view.action
            );
            let _ = match self.id.filter(|_| view.held) {
                Some(id) => writeln!(
                    out,
                    "open it with orbit_review_read, view preview, task {}, evidence {id}, image {}",
                    self.task, view.position
                ),
                None => writeln!(out, "no screenshot"),
            };
        }
        if !matches!(self.state, State::Verified | State::NotApplicable) {
            let _ = writeln!(
                out,
                "  - Absent preview proof alone is informational: never a finding, a change request or a reason to withhold approval. Defects you observe in the code or a screenshot remain reviewable."
            );
        }
    }

    /// `body` with this section as its only one.
    fn placed(&self, body: &str) -> String {
        format!("{}\n\n{}", without_section(body), self.section())
    }

    /// The section of the pull request's body.
    fn section(&self) -> String {
        if self.state == State::NotApplicable {
            // About the change, which a base update leaves as it is, so it names no commit it could outlive.
            return format!(
                "{OPEN}\n### UI preview\n\n**{}**. {}\n{CLOSE}",
                title(self.state),
                self.detail
            );
        }
        let mut out = format!(
            "{OPEN}\n### UI preview\n\n**{}** at `{}`. {}\n",
            title(self.state),
            self.commit,
            self.detail
        );
        if !self.views.is_empty() {
            out.push_str("\n| # | View | Action | Screenshot |\n| --- | --- | --- | --- |\n");
            for view in &self.views {
                let held = if view.held { "captured" } else { "missing" };
                let _ = writeln!(
                    out,
                    "| {} | {} | {} | {held} |",
                    view.position, view.view, view.action
                );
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
        let path = self.path().unwrap_or_default();
        json!({
            "id": self.id,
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

    /// `later` is the evidence of the revision that replaced this one.
    fn html(&self, later: Option<&Self>) -> String {
        let path = self.path().unwrap_or_default();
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
        if let Some(later) = later {
            let commit = format!("<code>{}</code>", escape(&later.commit));
            let name = later.path().map_or_else(
                || commit.clone(),
                |path| format!("<a href=\"{}\">{commit}</a>", escape(&path)),
            );
            let _ = write!(
                out,
                "<p class=\"note\">A later revision was published: {name}. This page shows the earlier one only.</p>"
            );
        }
        if !matches!(self.state, State::Verified | State::NotApplicable) {
            let _ = write!(out, "<p class=\"note\">{INFORMATIONAL}</p>");
        }
        for view in &self.views {
            let name = format!(
                "{}. {} · {}",
                view.position,
                escape(&view.view),
                escape(&view.action)
            );
            let _ = write!(out, "<figure><figcaption>{name}</figcaption>");
            let _ = if view.held {
                write!(
                    out,
                    "<img src=\"{}/images/{}\" alt=\"{name}\">",
                    escape(&path),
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
        Some(evidence) => evidence.placed(body),
        None => body.to_owned(),
    })
}

/// `body`, the text of the task's pull request on GitHub, with its preview section brought to published head `head`. `None`
/// when it says so already, or has no section: then nothing in it claims anything about another revision.
pub(crate) async fn refreshed(
    task: &Row,
    head: &Commit,
    current: &str,
) -> HostResult<Option<String>> {
    // GitHub's editor stores its own line ends.
    let current = current.replace("\r\n", "\n");
    if !current.contains(OPEN) {
        return Ok(None);
    }
    let Some(evidence) = of(task, head.as_str()).await? else {
        return Ok(None);
    };
    // A change without UI needs no preview work, and its section says nothing that another head could make wrong.
    if evidence.state == State::NotApplicable {
        return Ok(None);
    }
    let wanted = evidence.placed(&current);
    Ok((wanted.trim() != current.trim()).then_some(wanted))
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

/// `task:preview`: one recorded result of a revision, as a page for a browser and as JSON for anyone else.
pub(crate) async fn page_route(
    RequestExtension(caller): RequestExtension<Caller>,
    vouched: Option<RequestExtension<VouchedInstance>>,
    host: Inject<dyn Host>,
    Path((task, commit, evidence)): Path<(String, String, String)>,
    headers: HeaderMap,
) -> HostResult<Response> {
    let task = tasks::task_id(&json!(task))?;
    authorize(&*host, &caller, vouched.map(|v| v.0), task).await?;
    let (Some(commit), Ok(id)) = (Commit::parse(&commit), evidence.parse::<i64>()) else {
        return Err(not_found());
    };
    let evidence = load(task, commit.as_str(), id)
        .await?
        .ok_or_else(not_found)?;
    let later = match superseded_by(task, commit.as_str()).await? {
        Some(later) => of(&tasks::find(task).await?, &later).await?,
        None => None,
    };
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
            evidence.html(later.as_ref()),
        )
            .into_response()
    } else {
        Json(json!({ "data": evidence.json(later.as_ref().map(|later| later.commit.as_str())) }))
            .into_response()
    };
    Ok((PRIVATE, [(header::VARY, "accept")], answer).into_response())
}

/// `task:preview:image`: one screenshot of a revision.
pub(crate) async fn image_route(
    RequestExtension(caller): RequestExtension<Caller>,
    vouched: Option<RequestExtension<VouchedInstance>>,
    host: Inject<dyn Host>,
    Path((task, commit, evidence, image)): Path<(String, String, String, String)>,
) -> HostResult<Response> {
    let task = tasks::task_id(&json!(task))?;
    authorize(&*host, &caller, vouched.map(|v| v.0), task).await?;
    let (Some(commit), Ok(id), Ok(image)) = (
        Commit::parse(&commit),
        evidence.parse::<i64>(),
        image.parse::<i64>(),
    ) else {
        return Err(not_found());
    };
    let row = sql(
        "SELECT v.png, v.sha256 FROM task_preview_views v JOIN task_previews p ON p.id = v.preview_id
         WHERE p.id = ?1 AND p.task_id = ?2 AND p.commit_sha = ?3 AND v.position = ?4 AND v.png IS NOT NULL",
    )?
    .bind(id)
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
