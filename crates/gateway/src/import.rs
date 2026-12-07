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

use laravel::http::client;
use serde::{Deserialize, Serialize};

use crate::api::projects::rules;
use crate::db::projects::{self as pdb, ProjectFields};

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
    laravel::db::transaction(async |_| {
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
