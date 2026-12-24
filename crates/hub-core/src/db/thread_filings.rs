//! General-thread filings (`project_thread_filings`): the Project a Conn thread is filed under, keyed by its Conn
//! environment and thread id together. A filing is an organizational label only: it never touches a Project, its
//! Instances, a thread's working directory or history, a grant or a held session.

use chrono::{DateTime, Utc};
use laravel::db::Row;
use serde::Serialize;

use super::{Result, sql, time, ts};

/// The Project a filing names, read live from `projects` so a rename shows its current slug.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FiledProject {
    pub id: i64,
    pub slug: String,
}

/// One thread's filing in one Conn environment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Filing {
    pub environment_id: String,
    pub thread_id: String,
    pub project: FiledProject,
    pub updated_at: DateTime<Utc>,
}

fn filing(r: &Row) -> Result<Filing> {
    Ok(Filing {
        environment_id: r.try_get(0)?,
        thread_id: r.try_get(1)?,
        project: FiledProject {
            id: r.try_get(2)?,
            slug: r.try_get(3)?,
        },
        updated_at: time(r, 4)?,
    })
}

/// Every filing in `environment_id`, ordered by thread id.
pub async fn list(environment_id: &str) -> Result<Vec<Filing>> {
    sql(
        "SELECT f.environment_id, f.thread_id, p.id, p.slug, f.updated_at
         FROM project_thread_filings f JOIN projects p ON p.id = f.project_id
         WHERE f.environment_id = ?1 ORDER BY f.thread_id",
    )?
    .bind(environment_id)
    .select()
    .await?
    .iter()
    .map(filing)
    .collect()
}

/// The filing of `thread_id` in `environment_id`, if any.
pub async fn get(environment_id: &str, thread_id: &str) -> Result<Option<Filing>> {
    sql(
        "SELECT f.environment_id, f.thread_id, p.id, p.slug, f.updated_at
         FROM project_thread_filings f JOIN projects p ON p.id = f.project_id
         WHERE f.environment_id = ?1 AND f.thread_id = ?2",
    )?
    .bind(environment_id)
    .bind(thread_id)
    .select_one()
    .await?
    .as_ref()
    .map(filing)
    .transpose()
}

/// Files `thread_id` in `environment_id` under `project_id`, moving it when it is filed elsewhere, and answers the
/// filing with the Project's current slug.
pub async fn put(
    environment_id: &str,
    thread_id: &str,
    project_id: i64,
    now: DateTime<Utc>,
) -> Result<Filing> {
    sql(
        "INSERT INTO project_thread_filings (environment_id, thread_id, project_id, updated_at)
         VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT (environment_id, thread_id)
         DO UPDATE SET project_id = excluded.project_id, updated_at = excluded.updated_at",
    )?
    .bind(environment_id)
    .bind(thread_id)
    .bind(project_id)
    .bind(ts(now))
    .statement()
    .await?;
    get(environment_id, thread_id)
        .await?
        .ok_or_else(|| laravel::Error::msg("upserted project_thread_filings row missing"))
}

/// Unfiles `thread_id` in `environment_id`. Answers whether a filing was there.
pub async fn delete(environment_id: &str, thread_id: &str) -> Result<bool> {
    let deleted =
        sql("DELETE FROM project_thread_filings WHERE environment_id = ?1 AND thread_id = ?2")?
            .bind(environment_id)
            .bind(thread_id)
            .delete()
            .await?;
    Ok(deleted > 0)
}

/// Drops every filing in `environment_id`, as unregistering its Conn Server does.
pub async fn delete_environment(environment_id: &str) -> Result<u64> {
    sql("DELETE FROM project_thread_filings WHERE environment_id = ?1")?
        .bind(environment_id)
        .delete()
        .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::projects::{ProjectFields, delete_project, insert_project, update_project};

    fn fields(slug: &str, code: &str) -> ProjectFields {
        ProjectFields {
            name: slug.into(),
            slug: slug.into(),
            code: code.into(),
            kind: "generic".into(),
            repository_url: None,
            repository_identity: None,
            source_access: "github_app".into(),
            default_branch: None,
            root: None,
            node: None,
            instructions: None,
            mail: orbit_proto::DevelopmentMail::default(),
            php_version: None,
            bun_version: None,
        }
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn thread_filings_follow_renames_and_cascade_with_their_project() {
        let a = insert_project(&fields("a", "AAA"), Utc::now())
            .await
            .unwrap();
        let b = insert_project(&fields("b", "BBB"), Utc::now())
            .await
            .unwrap();
        put("env-1", "t1", a.id, Utc::now()).await.unwrap();
        // The same thread id in another environment is another filing.
        put("env-2", "t1", b.id, Utc::now()).await.unwrap();
        assert_eq!(get("env-1", "t1").await.unwrap().unwrap().project.slug, "a");
        assert_eq!(get("env-2", "t1").await.unwrap().unwrap().project.slug, "b");

        let moved = put("env-1", "t1", b.id, Utc::now()).await.unwrap();
        assert_eq!(
            moved.project,
            FiledProject {
                id: b.id,
                slug: "b".into()
            }
        );
        assert_eq!(list("env-1").await.unwrap().len(), 1);

        update_project(b.id, &fields("b-renamed", "BBB"), Utc::now())
            .await
            .unwrap();
        assert_eq!(
            get("env-1", "t1").await.unwrap().unwrap().project.slug,
            "b-renamed"
        );

        delete_project(b.id).await.unwrap();
        assert!(list("env-1").await.unwrap().is_empty());
        assert!(list("env-2").await.unwrap().is_empty());
        assert!(!delete("env-1", "t1").await.unwrap());
    }
}
