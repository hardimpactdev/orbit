//! `orbit-gateway import-project-instructions <url>`: copies each Project's agent instructions
//! from a running Orbit Gateway into the Project of the same slug here.
//!
//! The source keeps them in the reserved `agent/` folder of the Project's Documents:
//! `agent/AGENTS.md` and skills under `agent/.skills/<skill>/`. The `AGENTS.md` text becomes the
//! Project's `instructions`. A Project's instructions are one Markdown text, so skills have no
//! place here: the report names each one it leaves out.
//!
//! The import only reads the source: `GET /api/v1/projects`, `GET .../documents` and
//! `GET .../documents/{entry}/content`. It writes only here, and never over instructions that
//! differ from the source's: such a Project is reported as a conflict and left as it is.
//!
//! The production dotenv import stores the supplied values in the destination Instance's encrypted
//! environment before its first release.

use std::{io::Read, path::Path};

use laravel::http::client;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use zeroize::Zeroizing;

use crate::api::projects::rules;
use crate::db::projects::{self as pdb, ProjectFields};
use crate::db::{self, instances as idb};
use crate::operations::{environment, instances};

/// A retired proof Project excluded from the one-time import.
pub(crate) const SKIPPED_PROJECT: &str = "lane0d-native-proof";

/// Imports a local dotenv file into the existing encrypted environment before the first release.
/// The returned count includes only keys actually changed. The caller supplies the database scope.
pub(crate) async fn production_environment(
    slug: &str,
    instance: &str,
    node: &str,
    path: &Path,
) -> laravel::Result<usize> {
    let values = read_environment(path)?;
    db::transaction(async |_| {
        let project = pdb::get_project(slug)
            .await?
            .ok_or_else(|| laravel::Error::msg("destination Project is missing"))?;
        let target = idb::by_name(project.id, instance)
            .await?
            .filter(|i| i.node == node && i.is_production())
            .ok_or_else(|| laravel::Error::msg("destination production Instance is missing"))?;
        if target.status != idb::status::ACTIVE
            || target.container.is_some()
            || target.release_live.is_some()
            || target.release_old.is_some()
            || target.auto_deploy.enabled
        {
            return Err(laravel::Error::msg(
                "production environment import requires an active clone before its first release with auto-deploy disabled",
            ));
        }
        let key = instances::instance_key(target.id);
        if db::running_operations().await?.iter().any(|op| {
            instances::held_instances(&op.kind, &op.input).contains(&key)
        }) {
            return Err(laravel::Error::msg("destination production Instance is busy"));
        }
        if project.kind == "laravel-app"
            && values.get("APP_KEY").and_then(Value::as_str).is_none_or(str::is_empty)
        {
            return Err(laravel::Error::msg("production dotenv requires the source APP_KEY"));
        }
        let mut merged = target.environment;
        let mut changed = Vec::new();
        for (name, value) in values {
            if merged.get(&name) != Some(&value) {
                changed.push(name.clone());
                merged.insert(name, value);
            }
        }
        environment::validate(&merged).map_err(|error| {
            laravel::Error::msg(format!("production environment violates {}", error.rule))
        })?;
        for name in &changed {
            idb::put_environment(target.id, name, &merged[name]).await?;
        }
        Ok(changed.len())
    }).await
}

fn read_environment(path: &Path) -> laravel::Result<Map<String, Value>> {
    let invalid = || laravel::Error::msg("cannot read production dotenv file");
    if !path.is_file() {
        return Err(invalid());
    }
    let file = std::fs::File::open(path).map_err(|_| invalid())?;
    if !file.metadata().map_err(|_| invalid())?.is_file() {
        return Err(invalid());
    }
    let mut text = Zeroizing::new(String::new());
    file.take(environment::MAX_FILE_BYTES as u64 + 1)
        .read_to_string(&mut text)
        .map_err(|_| invalid())?;
    if text.len() > environment::MAX_FILE_BYTES {
        return Err(laravel::Error::msg("production dotenv file is too large"));
    }
    parse_environment(text.trim_start_matches('\u{feff}'))
}

fn parse_environment(text: &str) -> laravel::Result<Map<String, Value>> {
    let mut values = Map::new();
    let mut bytes = 0;
    for (line_no, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let invalid = || {
            laravel::Error::msg(format!(
                "invalid production dotenv assignment at line {}",
                line_no + 1
            ))
        };
        let line = line.strip_prefix("export ").unwrap_or(line);
        let (key, raw) = line.split_once('=').ok_or_else(invalid)?;
        let key = key.trim();
        if !environment::valid_key(key) {
            return Err(invalid());
        }
        let value = dotenv_value(raw.trim_start(), &values).ok_or_else(invalid)?;
        if value == crate::api::projects::processes::REDACTED {
            return Err(invalid());
        }
        if let Some(existing) = values.get(key) {
            if existing != value.as_str() {
                return Err(invalid());
            }
            continue;
        }
        bytes += key.len() + value.len();
        if values.len() == environment::MAX_KEYS || bytes > environment::MAX_FILE_BYTES {
            return Err(laravel::Error::msg(
                "production dotenv exceeds environment limits",
            ));
        }
        values.insert(key.to_owned(), Value::String(value));
    }
    if values.is_empty() {
        return Err(laravel::Error::msg("production dotenv has no assignments"));
    }
    Ok(values)
}

// Resolve Laravel's ${NAME} references against the preceding assignments in this file. The
// Gateway process's environment (including its own APP_KEY) is outside the import.
fn dotenv_value(raw: &str, values: &Map<String, Value>) -> Option<String> {
    let quote = raw.chars().next().filter(|c| matches!(c, '\'' | '"'));
    let mut rest = if quote.is_some() { &raw[1..] } else { raw };
    let mut value = String::new();
    while let Some(c) = rest.chars().next() {
        if value.len() > environment::MAX_VALUE_BYTES {
            return None;
        }
        rest = &rest[c.len_utf8()..];
        if quote == Some(c) {
            let tail = rest.trim_start();
            return (tail.is_empty() || tail.starts_with('#')).then_some(value);
        }
        if quote.is_none() && c == '#' {
            break;
        }
        if c == '\\' && quote == Some('"') {
            let next = rest.chars().next()?;
            if matches!(next, '"' | '$' | '\\') {
                value.push(next);
                rest = &rest[next.len_utf8()..];
                continue;
            }
        }
        if c == '$'
            && quote != Some('\'')
            && let Some(reference) = rest.strip_prefix('{')
        {
            let (key, tail) = reference.split_once('}')?;
            value.push_str(values.get(key)?.as_str()?);
            rest = tail;
            continue;
        }
        value.push(c);
    }
    if quote.is_none() && value.len() <= environment::MAX_VALUE_BYTES {
        value.truncate(value.trim_end().len());
        return Some(value);
    }
    None
}

/// The source's reserved folder and the files in it that this import reads.
const AGENT_FOLDER: &str = "agent";
const AGENTS_MD: &str = "AGENTS.md";
const SKILLS_FOLDER: &str = ".skills";

/// The most entries one documents page asks for (the source's limit).
const PAGE: u32 = 100;

/// What the import did with one source Project.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case", tag = "result", content = "reason")]
pub enum Outcome {
    /// The instructions were written.
    Imported,
    /// The Project already holds the same text.
    Unchanged,
    /// The source Project has no `agent/AGENTS.md`.
    NoInstructions,
    /// No Project here has the slug.
    NotInGateway,
    /// The Project here holds other instructions; they were kept.
    Conflict,
    /// The source text breaks the instructions rules; nothing was written.
    Invalid(String),
}

/// One line of the import's report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Report {
    pub slug: String,
    #[serde(flatten)]
    pub outcome: Outcome,
    /// The skill folders of `agent/.skills` that were not copied.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub skills_left_out: Vec<String>,
}

#[derive(Deserialize)]
struct Data<T> {
    data: T,
}

#[derive(Deserialize)]
struct SourceProject {
    id: i64,
    slug: String,
}

#[derive(Deserialize)]
struct Entry {
    id: i64,
    kind: String,
    name: String,
}

#[derive(Deserialize)]
struct EntryPage {
    data: Vec<Entry>,
    meta: PageMeta,
}

#[derive(Deserialize)]
struct PageMeta {
    next_cursor: Option<String>,
}

#[derive(Deserialize)]
struct Content {
    content_text: String,
}

/// The read-only client of the source Gateway.
struct Source {
    base: String,
}

impl Source {
    async fn get<T: serde::de::DeserializeOwned>(
        &self,
        path: &str,
        query: &[(&str, String)],
    ) -> laravel::Result<T> {
        Ok(client::get(format!("{}{path}", self.base))
            .query(query)
            .accept_json()
            .ensure_successful()
            .await?
            .json()?)
    }

    async fn projects(&self) -> laravel::Result<Vec<SourceProject>> {
        Ok(self.get::<Data<_>>("/api/v1/projects", &[]).await?.data)
    }

    /// The active entries of a folder (`None` for the root), every page.
    async fn entries(&self, project: i64, parent: Option<i64>) -> laravel::Result<Vec<Entry>> {
        let path = format!("/api/v1/projects/{project}/documents");
        let mut entries = Vec::new();
        let mut cursor = None;
        loop {
            let mut query = vec![("limit", PAGE.to_string())];
            if let Some(parent) = parent {
                query.push(("parent_id", parent.to_string()));
            }
            if let Some(cursor) = cursor.take() {
                query.push(("cursor", cursor));
            }
            let page: EntryPage = self.get(&path, &query).await?;
            entries.extend(page.data);
            match page.meta.next_cursor {
                Some(next) => cursor = Some(next),
                None => return Ok(entries),
            }
        }
    }

    async fn text(&self, project: i64, entry: i64) -> laravel::Result<String> {
        let path = format!("/api/v1/projects/{project}/documents/{entry}/content");
        Ok(self
            .get::<Data<Content>>(&path, &[])
            .await?
            .data
            .content_text)
    }

    /// The Project's `agent/AGENTS.md` text, and the names of its skill folders.
    async fn agent_folder(&self, project: i64) -> laravel::Result<(Option<String>, Vec<String>)> {
        let Some(folder) = find(self.entries(project, None).await?, AGENT_FOLDER, "folder") else {
            return Ok((None, Vec::new()));
        };
        let entries = self.entries(project, Some(folder)).await?;
        let agents_md = entries
            .iter()
            .find(|e| e.name == AGENTS_MD && e.kind == "file")
            .map(|e| e.id);
        let skills = match entries
            .iter()
            .find(|e| e.name == SKILLS_FOLDER && e.kind == "folder")
        {
            Some(skills) => {
                let mut names: Vec<_> = self
                    .entries(project, Some(skills.id))
                    .await?
                    .into_iter()
                    .filter(|e| e.kind == "folder")
                    .map(|e| e.name)
                    .collect();
                names.sort();
                names
            }
            None => Vec::new(),
        };
        let text = match agents_md {
            Some(entry) => Some(self.text(project, entry).await?),
            None => None,
        };
        Ok((text, skills))
    }
}

fn find(entries: Vec<Entry>, name: &str, kind: &str) -> Option<i64> {
    entries
        .into_iter()
        .find(|e| e.name == name && e.kind == kind)
        .map(|e| e.id)
}

/// Copies the instructions of every source Project whose slug a Project here has, and reports
/// each source Project in the source's order. `base` is the source Gateway's URL, such as
/// `https://gateway.orbit`.
pub async fn project_instructions(base: &str) -> laravel::Result<Vec<Report>> {
    let source = Source {
        base: base.trim_end_matches('/').to_owned(),
    };
    let mut reports = Vec::new();
    for project in source.projects().await? {
        let report = |outcome, skills_left_out| Report {
            slug: project.slug.clone(),
            outcome,
            skills_left_out,
        };
        if pdb::get_project(&project.slug).await?.is_none() {
            reports.push(report(Outcome::NotInGateway, Vec::new()));
            continue;
        }
        let (text, skills) = source.agent_folder(project.id).await?;
        let outcome = match text {
            None => Outcome::NoInstructions,
            Some(text) => match rules::instructions_problem(&text) {
                Some(problem) => Outcome::Invalid(problem),
                None => write(&project.slug, text).await?,
            },
        };
        reports.push(report(outcome, skills));
    }
    Ok(reports)
}

/// Writes the text unless the Project holds other instructions, in one transaction.
async fn write(slug: &str, text: String) -> laravel::Result<Outcome> {
    crate::db::transaction(async |_| {
        let Some(p) = pdb::get_project(slug).await? else {
            return Ok(Outcome::NotInGateway);
        };
        match p.instructions.as_deref() {
            Some(held) if held == text => return Ok(Outcome::Unchanged),
            Some(_) => return Ok(Outcome::Conflict),
            None => {}
        }
        let mut f = ProjectFields::from(&p);
        f.instructions = Some(text.clone());
        pdb::update_project(p.id, &f, chrono::Utc::now()).await?;
        Ok(Outcome::Imported)
    })
    .await
}

#[cfg(test)]
mod tests;
