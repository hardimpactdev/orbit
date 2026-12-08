//! The stored `environment_file` of every Process and Project process kept inside its Instance's workspace.
//!
//! systemd reads a unit's `EnvironmentFile=` as root before it drops to `User=`, so a file outside the workspace (the
//! Gateway's or the agent's secrets, another Process's root-only file) would hand its values to the Process. Admission
//! refuses such a file ([`orbit_proto::is_workspace_file`]) and the agent never renders one; this check, run when the
//! Gateway starts, puts right a value stored before that rule. An Instance Process gets its application's `.env` again
//! ([`super::processes::place_in_container`]); a node Process and a Project process lose the file.

use serde_json::Value;

use crate::db::{self, processes as pdb, projects};

/// How many records [`confine_stored`] changed.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Confined {
    pub processes: usize,
    pub project_processes: usize,
}

/// Whether a stored `environment_file` may stay: only an Instance Process's file inside the workspace.
fn allowed(file: &Value, instance: bool) -> bool {
    instance && file.as_str().is_some_and(orbit_proto::is_workspace_file)
}

/// Clears every stored `environment_file` outside the Instance workspace. A Project process becomes an Instance
/// Process, so its file follows the Instance rule.
pub async fn confine_stored() -> db::Result<Confined> {
    let mut confined = Confined::default();
    let now = chrono::Utc::now();
    let mut after = None;
    loop {
        let page = pdb::list_all(None, after, 500).await?;
        let Some(last) = page.last() else { break };
        after = Some(last.id);
        for p in page {
            let Some(file) = p.spec.get("environment_file") else {
                continue;
            };
            if allowed(file, p.instance_id.is_some()) {
                continue;
            }
            let mut spec = p.spec.clone();
            spec.remove("environment_file");
            if let Some(i) = p.instance_id
                && let Some(application) = super::instances::application_of(i).await?
            {
                super::processes::place_in_container(&mut spec, &application);
            }
            pdb::set_spec(p.id, &spec, now).await?;
            tracing::warn!(
                process = p.id,
                "cleared a stored environment file outside the Instance workspace"
            );
            confined.processes += 1;
        }
    }
    for mut d in projects::all_project_processes().await? {
        let Some(file) = d.spec.get("environment_file") else {
            continue;
        };
        if allowed(file, true) {
            continue;
        }
        d.spec.remove("environment_file");
        projects::save_project_process(&d, now).await?;
        tracing::warn!(
            project_process = %d.id,
            "cleared a stored environment file outside the Instance workspace"
        );
        confined.project_processes += 1;
    }
    Ok(confined)
}

#[cfg(test)]
mod tests {
    use chrono::Utc;
    use laravel::Application;
    use serde_json::{Map, json};

    use super::*;

    fn spec(v: Value) -> Map<String, Value> {
        v.as_object().unwrap().clone()
    }

    async fn process(name: &str, instance_id: Option<i64>, file: &str) -> i64 {
        pdb::insert_process(
            &pdb::NewProcess {
                node: "n1".into(),
                instance_id,
                project_process_id: None,
                name: name.into(),
                runtime: "systemd".into(),
                spec: spec(json!({"command": ["/usr/bin/sleep", "infinity"],
                                  "environment_file": file})),
                desired_state: "running".into(),
            },
            Utc::now(),
        )
        .await
        .unwrap()
        .id
    }

    async fn stored(id: i64) -> Option<Value> {
        pdb::get_process(id)
            .await
            .unwrap()
            .unwrap()
            .spec
            .get("environment_file")
            .cloned()
    }

    /// A value stored before admission confined the file: an Instance Process reads its application's `.env` again, a
    /// node Process and a Project process lose the file, and a workspace file stays.
    #[laravel::test(app = crate::app::testing)]
    async fn clears_stored_environment_files_outside_the_workspace(_app: Application) {
        db::insert_node("n1", "h", &[], Utc::now()).await.unwrap();
        db::sql(
            "INSERT INTO projects (id, name, slug, code, type, source_access, root, created_at, updated_at)
             VALUES (1, 'A', 'a', 'AAA', 'laravel-app', 'none', 'public',
                     '2026-12-07T00:00:00Z', '2026-12-07T00:00:00Z');
             INSERT INTO instances (id, project_id, node, name, status, created_at, updated_at)
             VALUES (5, 1, 'n1', 'default', 'active', '2026-12-07T00:00:00Z', '2026-12-07T00:00:00Z');",
        )
        .unwrap()
        .unprepared()
        .await
        .unwrap();
        let kept = process("kept", Some(5), "/srv/workspace/config/worker.env").await;
        let stolen = process("stolen", Some(5), "/etc/orbit/gateway.env").await;
        let node = process("node", None, "/etc/orbit/agent.env").await;
        for (id, name, file) in [
            ("a", "ok", "/srv/workspace/.env"),
            ("b", "bad", "/etc/orbit/processes/7/abc.env"),
        ] {
            projects::save_project_process(
                &projects::ProjectProcess {
                    id: id.into(),
                    project_id: 1,
                    name: name.into(),
                    environments: vec!["development".into()],
                    spec: spec(json!({"runtime": "systemd", "command": ["/x"],
                                      "environment_file": file})),
                },
                Utc::now(),
            )
            .await
            .unwrap();
        }

        let confined = confine_stored().await.unwrap();

        assert_eq!(
            confined,
            Confined {
                processes: 2,
                project_processes: 1
            }
        );
        assert_eq!(
            stored(kept).await,
            Some(json!("/srv/workspace/config/worker.env"))
        );
        assert_eq!(stored(stolen).await, Some(json!("/srv/workspace/.env")));
        assert_eq!(stored(node).await, None);
        let file = |id: &str| {
            let id = id.to_owned();
            async move {
                projects::find_project_process(1, &id)
                    .await
                    .unwrap()
                    .unwrap()
                    .spec
                    .get("environment_file")
                    .cloned()
            }
        };
        assert_eq!(file("a").await, Some(json!("/srv/workspace/.env")));
        assert_eq!(file("b").await, None);
        assert_eq!(confine_stored().await.unwrap(), Confined::default());
    }
}
