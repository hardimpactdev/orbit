//! A one-off, read-only preflight of the installed GitHub App against one real source (chart
//! `docs/flows/ci/actions-observe.mmd`, step 1.2b): before the Hub builds its observer on the App's grant, an operator
//! confirms on the Hub host that the App can list recent workflow runs, list the jobs of one attempt and read the detail
//! of one recent webhook delivery of that source.
//!
//! It first checks that it talks to the expected installation and repository and refuses otherwise. It dispatches
//! nothing, stores nothing and changes no App setting. Its report holds only IDs, counts, status names, the numbers of
//! GitHub's rate-limit headers and the installation's permission names; never a token, a signature, a delivery body or a
//! job log. It is run by hand through `orbit-hub actions-preflight`, never in CI or at Hub startup.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use chrono::{SecondsFormat, TimeDelta, Utc};
use laravel::http::client::reqwest::Method;
use serde::Deserialize;
use serde_json::Value;

use super::{ActionsClient, Budget, Run, Source};
use crate::github::webhooks::{self, DeliveryDetail};
use crate::github::{Credentials, installation, ok_json, request, send};

/// How far back the run read looks: the chart's recent-discovery window.
const WINDOW_HOURS: i64 = 24;

/// Pages of App deliveries searched for one of the source's (100 each, newest first).
const DELIVERY_PAGES: usize = 3;

/// How the preflight is called.
pub const USAGE: &str =
    "usage: orbit-hub actions-preflight --installation <id> --repository <id> --name <owner/name>";

/// The source the operator expects the preflight to read: installation and repository by ID, and the repository's
/// name, which GitHub must report for that ID.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Expected {
    pub source: Source,
    pub name: String,
}

impl Expected {
    /// The expected source from `--installation <id> --repository <id> --name <owner/name>`, each exactly once.
    ///
    /// # Errors
    ///
    /// [`USAGE`] for a missing, repeated, unknown or malformed argument.
    pub fn parse(args: &[String]) -> Result<Self, &'static str> {
        let (mut installation, mut repository, mut name) = (None, None, None);
        let mut args = args.iter();
        while let Some(flag) = args.next() {
            let value = args.next().ok_or(USAGE)?;
            let slot = match flag.as_str() {
                "--installation" => &mut installation,
                "--repository" => &mut repository,
                "--name" => &mut name,
                _ => return Err(USAGE),
            };
            if slot.replace(value.as_str()).is_some() {
                return Err(USAGE);
            }
        }
        let id = |value: Option<&str>| {
            value
                .and_then(|v| v.parse::<i64>().ok())
                .filter(|id| *id > 0)
                .ok_or(USAGE)
        };
        let name = name
            .filter(|name| {
                matches!(name.split_once('/'), Some((owner, repo))
                    if !owner.is_empty() && !repo.is_empty() && !repo.contains('/'))
                    && name.len() <= 200
                    && name
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"-_./".contains(&b))
            })
            .ok_or(USAGE)?;
        Ok(Self {
            source: Source {
                installation_id: id(installation)?,
                repository_id: id(repository)?,
            },
            name: name.to_owned(),
        })
    }

    fn owner(&self) -> &str {
        self.name.split_once('/').map_or("", |(owner, _)| owner)
    }
}

/// One read the preflight makes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Check {
    /// The installation and repository are the expected ones and the installation grants Actions.
    Identity,
    /// Recent workflow runs of the repository.
    Runs,
    /// Every job of the newest run's attempt.
    Jobs,
    /// The detail of one recent webhook delivery of the source.
    Delivery,
}

impl Check {
    fn name(self) -> &'static str {
        match self {
            Self::Identity => "identity",
            Self::Runs => "runs",
            Self::Jobs => "jobs",
            Self::Delivery => "delivery",
        }
    }
}

/// How one read ended. Every text is the preflight's own, built from IDs, counts and status names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Pass(String),
    Fail(String),
    /// Not read, because the identity check refused.
    Skipped,
}

/// The verdict of every read, in order, and the rate-limit budget GitHub reported last for the token.
#[derive(Debug, Default)]
pub struct Report {
    pub verdicts: Vec<(Check, Outcome)>,
    pub budget: Option<Budget>,
}

impl Report {
    /// Whether every read passed.
    pub fn passed(&self) -> bool {
        !self.verdicts.is_empty()
            && self
                .verdicts
                .iter()
                .all(|(_, outcome)| matches!(outcome, Outcome::Pass(_)))
    }

    /// The report as lines of `<check> <pass|fail|skip> <facts>`, a rate-limit line and the overall result.
    pub fn render(&self) -> String {
        let mut out = String::new();
        for (check, outcome) in &self.verdicts {
            let (word, detail) = match outcome {
                Outcome::Pass(detail) => ("pass", detail.as_str()),
                Outcome::Fail(reason) => ("fail", reason.as_str()),
                Outcome::Skipped => ("skip", "not read: the identity check refused"),
            };
            let _ = writeln!(out, "{:<10} {word:<4} {detail}", check.name());
        }
        match self.budget {
            Some(b) => {
                let _ = writeln!(
                    out,
                    "{:<10} limit={} remaining={} used={} reset={}",
                    "rate_limit", b.limit, b.remaining, b.used, b.reset
                );
            }
            None => {
                let _ = writeln!(out, "{:<10} not reported", "rate_limit");
            }
        }
        let refused = matches!(
            self.verdicts.first(),
            Some((Check::Identity, Outcome::Fail(_)))
        );
        let result = match (self.passed(), refused) {
            (true, _) => "pass",
            (false, true) => "refused",
            (false, false) => "fail",
        };
        let _ = writeln!(out, "{:<10} {result}", "result");
        out
    }

    fn add(&mut self, check: Check, outcome: Result<String, String>) {
        self.verdicts.push((
            check,
            match outcome {
                Ok(detail) => Outcome::Pass(detail),
                Err(reason) => Outcome::Fail(reason),
            },
        ));
    }
}

/// Runs the preflight against GitHub's API at `api`, with the stored App credentials.
pub async fn run(api: &str, expected: &Expected) -> Report {
    let mut report = Report::default();
    let client = match identify(api, expected).await {
        Ok((client, detail)) => {
            report.add(Check::Identity, Ok(detail));
            client
        }
        Err(reason) => {
            report.add(Check::Identity, Err(reason));
            for check in [Check::Runs, Check::Jobs, Check::Delivery] {
                report.verdicts.push((check, Outcome::Skipped));
            }
            return report;
        }
    };

    let since = Utc::now() - TimeDelta::hours(WINDOW_HOURS);
    let newest = match client.recent_runs(since).await {
        Ok(runs) => {
            report.add(
                Check::Runs,
                Ok(format!("runs={} window_hours={WINDOW_HOURS}", runs.len())),
            );
            Ok(runs.into_iter().next())
        }
        Err(error) => {
            report.add(Check::Runs, Err(error.to_string()));
            Err(())
        }
    };
    let jobs = match newest {
        Ok(Some(run)) => jobs(&client, &run).await,
        Ok(None) => Err(format!(
            "no run in the last {WINDOW_HOURS} hours to read the jobs of"
        )),
        Err(()) => Err("no run to read the jobs of: the run read failed".to_owned()),
    };
    report.add(Check::Jobs, jobs);
    report.budget = client.budget();

    report.add(Check::Delivery, delivery(api, expected.source).await);
    report
}

/// Confirms the installation is this App's, the expected one, not suspended and granting Actions, and that the
/// Actions-read token's repository ID is the expected repository. The client it answers holds that token.
async fn identify(api: &str, expected: &Expected) -> Result<(ActionsClient, String), String> {
    let source = expected.source;
    let credentials = Credentials::stored()
        .await
        .map_err(|error| format!("{error}"))?;
    let jwt = credentials
        .jwt()
        .await
        .map_err(|error| format!("{error}"))?;
    let answer = send(
        request(
            Method::GET,
            api,
            &format!("/app/installations/{}", source.installation_id),
        )
        .token(&jwt),
    )
    .await
    .map_err(|error| format!("installation read: {error}"))?;
    let body = ok_json(&answer).map_err(|error| format!("installation read: {error}"))?;
    let found = installation(&body, credentials.app_id)
        .map_err(|_| "the installation answer is not one of this App's installations".to_owned())?;
    if found.id != source.installation_id {
        return Err("GitHub answered for another installation".to_owned());
    }
    if found.suspended {
        return Err("the installation is suspended".to_owned());
    }
    let permissions = permissions(&body["permissions"]);
    if !matches!(
        permissions.get("actions").map(String::as_str),
        Some("read" | "write")
    ) {
        return Err("the installation does not grant actions".to_owned());
    }

    let client = ActionsClient::connect(api, source)
        .await
        .map_err(|error| format!("token: {error}"))?;
    let repository: RepositoryRow = client
        .get(&format!("/repositories/{}", source.repository_id), &[])
        .await
        .map_err(|error| format!("repository read: {error}"))?;
    if repository.id != source.repository_id
        || !repository.full_name.eq_ignore_ascii_case(&expected.name)
    {
        return Err("the repository ID does not name the expected repository".to_owned());
    }
    if !found.account.eq_ignore_ascii_case(expected.owner()) {
        return Err("the installation's account does not own the repository".to_owned());
    }
    let granted = permissions
        .iter()
        .map(|(name, level)| format!("{name}:{level}"))
        .collect::<Vec<_>>()
        .join(",");
    Ok((
        client,
        format!(
            "installation={} repository={} app={} permissions={granted}",
            source.installation_id, source.repository_id, credentials.app_id
        ),
    ))
}

/// `GET /repositories/{id}`, cut down to the facts the identity check compares.
#[derive(Deserialize)]
struct RepositoryRow {
    id: i64,
    full_name: String,
}

/// The installation's permission names and levels. Anything that is not a plain name with a known level is left out.
fn permissions(value: &Value) -> BTreeMap<String, String> {
    value
        .as_object()
        .into_iter()
        .flatten()
        .filter_map(|(name, level)| {
            let level = level.as_str()?;
            let plain = !name.is_empty()
                && name.len() <= 64
                && name.bytes().all(|b| b.is_ascii_lowercase() || b == b'_');
            (plain && matches!(level, "read" | "write" | "admin"))
                .then(|| (name.clone(), level.to_owned()))
        })
        .collect()
}

/// Every job of `run`'s attempt, with their count per status.
async fn jobs(client: &ActionsClient, run: &Run) -> Result<String, String> {
    let jobs = client
        .jobs(run.id, run.attempt)
        .await
        .map_err(|error| error.to_string())?;
    let mut statuses: BTreeMap<&'static str, usize> = BTreeMap::new();
    for job in &jobs {
        *statuses.entry(job.status.as_str()).or_default() += 1;
    }
    let mut detail = format!(
        "run={} attempt={} run_status={} jobs={}",
        run.id,
        run.attempt,
        run.status.as_str(),
        jobs.len()
    );
    for (status, count) in statuses {
        let _ = write!(detail, " {status}={count}");
    }
    Ok(detail)
}

/// Finds the newest delivery the App listing names for `source`, reads its detail with the App JWT and accepts it only
/// when the detail itself names `source`'s installation and repository.
async fn delivery(api: &str, source: Source) -> Result<String, String> {
    let credentials = Credentials::stored()
        .await
        .map_err(|error| error.to_string())?;
    let mut cursor: Option<String> = None;
    let mut chosen = None;
    for _ in 0..DELIVERY_PAGES {
        let page = webhooks::list_hook_deliveries(api, &credentials, cursor.as_deref())
            .await
            .map_err(|error| format!("delivery listing: {error}"))?;
        chosen = page
            .deliveries
            .iter()
            .find(|d| {
                d.installation_id == Some(source.installation_id)
                    && d.repository_id == Some(source.repository_id)
            })
            .map(|d| (d.id, d.guid.clone()));
        match (&chosen, page.next_cursor) {
            (None, Some(next)) => cursor = Some(next),
            _ => break,
        }
    }
    let (id, guid) = chosen.ok_or_else(|| {
        format!(
            "no delivery for the source among the newest {} App deliveries",
            DELIVERY_PAGES * 100
        )
    })?;
    let detail = webhooks::hook_delivery(api, &credentials, id)
        .await
        .map_err(|error| format!("delivery detail: {error}"))?;
    accept_delivery(&detail, source, &guid)
}

/// The delivery's facts, when its detail names `source` and the GUID the listing gave.
fn accept_delivery(detail: &DeliveryDetail, source: Source, guid: &str) -> Result<String, String> {
    if detail.installation_id != Some(source.installation_id)
        || detail.repository_id != Some(source.repository_id)
    {
        return Err("the delivery belongs to another repository or installation".to_owned());
    }
    if detail.guid != guid {
        return Err("the delivery detail names another GUID than the listing".to_owned());
    }
    Ok(format!(
        "delivery={} guid={} event={} status={} delivered_at={}",
        detail.id,
        word(&detail.guid),
        word(&detail.event),
        word(&detail.status),
        detail
            .delivered_at
            .to_rfc3339_opts(SecondsFormat::Secs, true)
    ))
}

/// A short name GitHub gave, printed only when it is plain: letters, digits, spaces and `.:_-`.
fn word(text: &str) -> String {
    let plain = !text.is_empty()
        && text.len() <= 64
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b" .:_-".contains(&b));
    if plain {
        text.replace(' ', "_")
    } else {
        "withheld".to_owned()
    }
}

#[cfg(test)]
#[path = "preflight_tests.rs"]
mod tests;
