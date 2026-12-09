//! A Project's dev deploy steps and teardown steps, each an ordered list. Commands are secrets: they are stored
//! encrypted and never logged.

use laravel::db::Row;
use serde::Serialize;

use super::{Encrypted, Result, encrypt, json, sql};

/// One dev deploy step: it runs in a dev Instance when its default deploys. Its command is a secret.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DevDeployStep {
    pub name: String,
    pub command: String,
    pub timeout_seconds: i64,
    /// A step that is not required may fail; the deploy records its exit code and goes on.
    pub required: bool,
    /// Workspace paths whose Git object IDs decide whether a deploy runs the step again.
    pub inputs: Vec<String>,
}

/// One teardown step: it runs in a dev Instance before the Instance is removed. Its command is a secret.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TeardownStep {
    pub name: String,
    pub command: String,
    pub timeout_seconds: i64,
}

/// One deploy step of a production Instance: it runs in preparation before the switch (`before_activation`), or in
/// the new live after the public check (`after_activation`). Its command is a secret.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DeployStep {
    pub name: String,
    /// `before_activation` or `after_activation`.
    pub phase: String,
    pub command: String,
    pub timeout_seconds: i64,
    /// A step that is not required may fail; the release records its name and goes on.
    pub required: bool,
    /// Workspace paths whose Git object IDs decide whether a `before_activation` step runs again in preparation.
    pub inputs: Vec<String>,
}

pub mod phase {
    pub const BEFORE: &str = "before_activation";
    pub const AFTER: &str = "after_activation";
}

fn command(r: &Row, i: usize) -> Result<String> {
    Ok(r.try_get::<Encrypted<String>>(i)?.into_inner())
}

/// The Project's dev deploy steps in run order.
pub async fn dev_deploy_steps(project_id: i64) -> Result<Vec<DevDeployStep>> {
    sql(
        "SELECT name, command, timeout_seconds, required, inputs FROM project_dev_deploy_steps
         WHERE project_id = ?1 ORDER BY position",
    )?
    .bind(project_id)
    .select()
    .await?
    .iter()
    .map(|r| {
        Ok(DevDeployStep {
            name: r.try_get(0)?,
            command: command(r, 1)?,
            timeout_seconds: r.try_get(2)?,
            required: r.try_get::<i64>(3)? != 0,
            inputs: json(r, 4)?,
        })
    })
    .collect()
}

/// Replaces the Project's dev deploy steps with `steps`, in order.
pub async fn save_dev_deploy_steps(project_id: i64, steps: &[DevDeployStep]) -> Result<()> {
    crate::db::transaction(async |_| {
        sql("DELETE FROM project_dev_deploy_steps WHERE project_id = ?1")?
            .bind(project_id)
            .delete()
            .await?;
        for (position, s) in steps.iter().enumerate() {
            sql("INSERT INTO project_dev_deploy_steps (project_id, position, name, command, timeout_seconds, required, inputs)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)")?
            .bind(project_id)
            .bind(position as i64)
            .bind(&s.name)
            .bind(&encrypt(s.command.clone()).await?)
            .bind(s.timeout_seconds)
            .bind(i64::from(s.required))
            .bind(serde_json::to_string(&s.inputs).expect("list of strings"))
            .insert()
            .await?;
        }
        Ok(())
    })
    .await
}

/// The Instance's deploy steps: `before_activation` first, each phase in run order.
pub async fn deploy_steps(instance_id: i64) -> Result<Vec<DeployStep>> {
    sql(
        "SELECT name, phase, command, timeout_seconds, required, inputs FROM instance_deploy_steps
         WHERE instance_id = ?1 ORDER BY phase = 'after_activation', position",
    )?
    .bind(instance_id)
    .select()
    .await?
    .iter()
    .map(|r| {
        Ok(DeployStep {
            name: r.try_get(0)?,
            phase: r.try_get(1)?,
            command: command(r, 2)?,
            timeout_seconds: r.try_get(3)?,
            required: r.try_get::<i64>(4)? != 0,
            inputs: json(r, 5)?,
        })
    })
    .collect()
}

/// Replaces the Instance's deploy steps with `steps`, in order.
pub async fn save_deploy_steps(instance_id: i64, steps: &[DeployStep]) -> Result<()> {
    crate::db::transaction(async |_| {
        sql("DELETE FROM instance_deploy_steps WHERE instance_id = ?1")?
            .bind(instance_id)
            .delete()
            .await?;
        for (position, s) in steps.iter().enumerate() {
            sql("INSERT INTO instance_deploy_steps (instance_id, position, name, phase, command, timeout_seconds, required, inputs)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)")?
            .bind(instance_id)
            .bind(position as i64)
            .bind(&s.name)
            .bind(&s.phase)
            .bind(&encrypt(s.command.clone()).await?)
            .bind(s.timeout_seconds)
            .bind(i64::from(s.required))
            .bind(serde_json::to_string(&s.inputs).expect("list of strings"))
            .insert()
            .await?;
        }
        Ok(())
    })
    .await
}

/// The Project's teardown steps in run order.
pub async fn teardown_steps(project_id: i64) -> Result<Vec<TeardownStep>> {
    sql("SELECT name, command, timeout_seconds FROM project_teardown_steps WHERE project_id = ?1 ORDER BY position")?
        .bind(project_id)
        .select()
        .await?
        .iter()
        .map(|r| {
            Ok(TeardownStep {
                name: r.try_get(0)?,
                command: command(r, 1)?,
                timeout_seconds: r.try_get(2)?,
            })
        })
        .collect()
}

/// Replaces the Project's teardown steps with `steps`, in order.
pub async fn save_teardown_steps(project_id: i64, steps: &[TeardownStep]) -> Result<()> {
    crate::db::transaction(async |_| {
        sql("DELETE FROM project_teardown_steps WHERE project_id = ?1")?
            .bind(project_id)
            .delete()
            .await?;
        for (position, s) in steps.iter().enumerate() {
            sql("INSERT INTO project_teardown_steps (project_id, position, name, command, timeout_seconds)
                 VALUES (?1, ?2, ?3, ?4, ?5)")?
            .bind(project_id)
            .bind(position as i64)
            .bind(&s.name)
            .bind(&encrypt(s.command.clone()).await?)
            .bind(s.timeout_seconds)
            .insert()
            .await?;
        }
        Ok(())
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::instances::tests::{instance, project};

    #[laravel::test(app = crate::testing::testing)]
    async fn deploy_steps_list_before_activation_first_and_store_commands_encrypted() {
        let i = instance("shop").await;
        let step = |name: &str, phase: &str, inputs: Vec<String>| DeployStep {
            name: name.into(),
            phase: phase.into(),
            command: format!("php artisan {name} --token=s3cret"),
            timeout_seconds: 60,
            required: true,
            inputs,
        };
        save_deploy_steps(
            i,
            &[
                step("warm", phase::AFTER, Vec::new()),
                step("migrate", phase::BEFORE, vec!["composer.lock".into()]),
            ],
        )
        .await
        .unwrap();
        let loaded = deploy_steps(i).await.unwrap();
        let names: Vec<&str> = loaded.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["migrate", "warm"]);
        assert_eq!(loaded[0].inputs, vec!["composer.lock"]);
        assert!(loaded[1].inputs.is_empty());
        for r in sql("SELECT command FROM instance_deploy_steps")
            .unwrap()
            .select()
            .await
            .unwrap()
        {
            let raw: String = r.try_get(0).unwrap();
            assert!(!raw.contains("s3cret"));
        }
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn steps_keep_their_order_and_store_commands_encrypted() {
        let p = project("shop").await;
        let dev = vec![
            DevDeployStep {
                name: "composer".into(),
                command: "composer install --token=s3cret".into(),
                timeout_seconds: 300,
                required: true,
                inputs: vec!["composer.lock".into()],
            },
            DevDeployStep {
                name: "warm".into(),
                command: "php artisan optimize".into(),
                timeout_seconds: 60,
                required: false,
                inputs: Vec::new(),
            },
        ];
        save_dev_deploy_steps(p, &dev).await.unwrap();
        assert_eq!(dev_deploy_steps(p).await.unwrap(), dev);
        let teardown = vec![TeardownStep {
            name: "drop".into(),
            command: "php artisan db:wipe --password=s3cret".into(),
            timeout_seconds: 30,
        }];
        save_teardown_steps(p, &teardown).await.unwrap();
        assert_eq!(teardown_steps(p).await.unwrap(), teardown);
        for q in [
            "SELECT command FROM project_dev_deploy_steps",
            "SELECT command FROM project_teardown_steps",
        ] {
            for r in sql(q).unwrap().select().await.unwrap() {
                let raw: String = r.try_get(0).unwrap();
                assert!(!raw.contains("s3cret") && !raw.contains("artisan"), "{q}");
            }
        }
        crate::db::projects::delete_project(p).await.unwrap();
        assert!(dev_deploy_steps(p).await.unwrap().is_empty());
        assert!(teardown_steps(p).await.unwrap().is_empty());
    }
}
