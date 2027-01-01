//! The repositories whose Actions jobs the Hub observes, and which of them a caller may read (`ci:jobs`, `insights:ci`).

use std::collections::{BTreeMap, HashSet};

use chrono::{DateTime, Utc};
use orbit_hub_core::{
    access::{Caller, Scope, admit},
    db::{self, access as grants, actions as adb, scaleset as sdb, scaleset_macos as mdb},
};
use orbit_proto::scaleset::{APPROVED_REPOSITORY, APPROVED_REPOSITORY_ID};
use serde::Serialize;

use crate::{AppState, github::Repository};

/// The observed repositories that one caller reaches, by repository ID.
#[derive(Debug, Clone)]
pub struct Reached {
    /// Whether the caller has Hub access, and so reaches every one.
    pub fleet: bool,
    pub repositories: Vec<Observed>,
}

impl Reached {
    pub fn ids(&self) -> Vec<i64> {
        let sources = self.repositories.iter().map(|one| &one.source);
        sources.map(|source| source.repository_id).collect()
    }

    pub fn name(&self, repository_id: i64) -> Option<&str> {
        self.repositories
            .iter()
            .find(|one| one.source.repository_id == repository_id)?
            .name
            .as_deref()
    }

    pub fn views(&self) -> Vec<RepositoryView<'_>> {
        self.repositories.iter().map(Observed::view).collect()
    }
}

#[derive(Debug, Clone)]
pub struct Observed {
    /// `owner/name`, when the Hub knows it.
    pub name: Option<String>,
    pub source: adb::Source,
}

/// How well the Hub can read a repository. It says when GitHub last answered, so nobody takes a refusal for "no jobs".
#[derive(Debug, Serialize)]
pub struct RepositoryView<'a> {
    repository_id: i64,
    repository: Option<&'a str>,
    state: &'static str,
    observed_at: Option<DateTime<Utc>>,
    refusal_code: Option<&'a str>,
    retry_at: Option<DateTime<Utc>>,
}

impl Observed {
    fn view(&self) -> RepositoryView<'_> {
        let source = &self.source;
        // That GitHub answered for one run or head since does not say what else happened: the refusal stands until all is read.
        let code = source.last_refusal_code.as_deref();
        let code = code.filter(|_| source.last_refused_at.is_some());
        let state = match (source.state, code) {
            (adb::SourceState::Current, Some(code)) if code.ends_with("rate_limited") => {
                adb::SourceState::RateLimited
            }
            (adb::SourceState::Current, Some(_)) => adb::SourceState::Unknown,
            (state, _) => state,
        };
        RepositoryView {
            repository_id: source.repository_id,
            repository: self.name.as_deref(),
            state: state.as_str(),
            observed_at: source.last_reconciled_at,
            refusal_code: code,
            retry_at: source.retry_after,
        }
    }
}

/// What `caller` reaches: every observed repository with Hub access, and otherwise those of the Projects it reaches. A
/// repository whose name the Hub does not know belongs to no Project it could show.
pub async fn reached(state: &AppState, caller: &Caller) -> db::Result<Reached> {
    let fleet = admit(state, caller, &Scope::Hub).await?.is_ok();
    let mut names = known_names().await?;
    let mut repositories: Vec<Observed> = adb::sources()
        .await?
        .into_iter()
        .map(|source| Observed {
            name: names.remove(&source.repository_id),
            source,
        })
        .collect();
    if !fleet {
        let projects = grants::reach(caller.node_id, false).await?.projects;
        let projects = db::projects::get_projects_by_id(&projects).await?;
        let own: HashSet<String> = projects
            .into_iter()
            .filter_map(|project| project.repository_identity)
            .filter_map(|identity| Some(identity.strip_prefix("github.com/")?.to_ascii_lowercase()))
            .collect();
        repositories.retain(|one| {
            let name = one.name.as_deref().map(str::to_ascii_lowercase);
            name.is_some_and(|name| own.contains(&name))
        });
    }
    Ok(Reached {
        fleet,
        repositories,
    })
}

async fn known_names() -> db::Result<BTreeMap<i64, String>> {
    let proofs = sdb::list_uncleaned().await?;
    let sets = mdb::list_uncleaned_sets().await?;
    let assignments = mdb::list_uncleaned_assignments().await?;
    let proofs = proofs
        .iter()
        .map(|one| (one.repository_id, &*one.repository));
    let sets = sets.iter().map(|one| (one.repository_id, &*one.repository));
    let assignments = assignments
        .iter()
        .map(|one| (one.repository_id, &*one.repository));
    Ok(repository_names(proofs.chain(sets).chain(assignments)))
}

/// The `owner/name` of each repository ID the Hub knows: the approved Orbit repository, then each Scale Set
/// record's repository. A name that is not a plain `owner/name` is left out.
pub(super) fn repository_names<'a>(
    recorded: impl IntoIterator<Item = (i64, &'a str)>,
) -> BTreeMap<i64, String> {
    let mut names = BTreeMap::from([(APPROVED_REPOSITORY_ID, APPROVED_REPOSITORY.to_owned())]);
    for (id, repository) in recorded {
        if id > 0 && !repository.starts_with("github.com/") && Repository::parse(repository).is_ok()
        {
            names.entry(id).or_insert_with(|| repository.to_owned());
        }
    }
    names
}
