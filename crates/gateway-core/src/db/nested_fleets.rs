//! A nested-fleet Project's fleet: one row per Project that has one.

use orbit_proto::nested_fleet::NestedFleet;

use super::{Result, sql};

/// The Project's fleet; `None` for a plain Project.
pub async fn get(project_id: i64) -> Result<Option<NestedFleet>> {
    sql("SELECT fleet FROM project_nested_fleets WHERE project_id = ?1")?
        .bind(project_id)
        .scalar::<String>()
        .await?
        .map(|raw| {
            serde_json::from_str(&raw)
                .map_err(|e| laravel::Error::msg(format!("project {project_id} nested fleet: {e}")))
        })
        .transpose()
}

/// Sets the Project's fleet, or clears it with `None`.
pub async fn set(project_id: i64, fleet: Option<&NestedFleet>) -> Result<()> {
    match fleet {
        Some(fleet) => {
            let raw = serde_json::to_string(fleet)
                .map_err(|e| laravel::Error::msg(format!("serialize nested fleet: {e}")))?;
            sql(
                "INSERT INTO project_nested_fleets (project_id, fleet) VALUES (?1, ?2)
                 ON CONFLICT (project_id) DO UPDATE SET fleet = excluded.fleet",
            )?
            .bind(project_id)
            .bind(raw)
            .statement()
            .await?;
        }
        None => {
            sql("DELETE FROM project_nested_fleets WHERE project_id = ?1")?
                .bind(project_id)
                .statement()
                .await?;
        }
    }
    Ok(())
}

/// Whether Instance `id` is nested, and then whether it is a staged default candidate; `None` for a plain Instance.
pub async fn instance(id: i64) -> Result<Option<bool>> {
    Ok(
        sql("SELECT candidate FROM instance_nested WHERE instance_id = ?1")?
            .bind(id)
            .scalar::<i64>()
            .await?
            .map(|candidate| candidate == 1),
    )
}

/// Records Instance `id` as nested, a staged default candidate when `candidate`.
pub async fn mark(id: i64, candidate: bool) -> Result<()> {
    sql(
        "INSERT INTO instance_nested (instance_id, candidate) VALUES (?1, ?2)
         ON CONFLICT (instance_id) DO UPDATE SET candidate = excluded.candidate",
    )?
    .bind(id)
    .bind(i64::from(candidate))
    .statement()
    .await?;
    Ok(())
}

/// How many of the Project's Instances are nested.
pub async fn nested_count(project_id: i64) -> Result<i64> {
    sql("SELECT COUNT(*) FROM instance_nested n JOIN instances i ON i.id = n.instance_id WHERE i.project_id = ?1")?
        .bind(project_id)
        .scalar()
        .await?
        .ok_or_else(|| laravel::Error::msg("query returned no row"))
}

/// The Project's staged default candidate, if any.
pub async fn candidate(project_id: i64) -> Result<Option<i64>> {
    sql(
        "SELECT n.instance_id FROM instance_nested n JOIN instances i ON i.id = n.instance_id
         WHERE i.project_id = ?1 AND n.candidate = 1",
    )?
    .bind(project_id)
    .scalar()
    .await
}

/// The default the Project's last promotion replaced, kept for a rollback.
pub async fn previous_default(project_id: i64) -> Result<Option<i64>> {
    sql("SELECT instance_id FROM project_previous_defaults WHERE project_id = ?1")?
        .bind(project_id)
        .scalar()
        .await
}

/// Promotes Instance `to` to the Project's default: the current default `from` (if any) is renamed `default-<id>` and
/// kept as the previous default, `to` is named `default` and is no candidate any more. One transaction's statements.
pub async fn promote(
    project_id: i64,
    to: i64,
    from: Option<i64>,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<()> {
    if let Some(from) = from {
        sql("UPDATE instances SET name = ?2, updated_at = ?3 WHERE id = ?1")?
            .bind(from)
            .bind(format!("default-{from}"))
            .bind(super::ts(now))
            .update()
            .await?;
        sql(
            "INSERT INTO project_previous_defaults (project_id, instance_id) VALUES (?1, ?2)
             ON CONFLICT (project_id) DO UPDATE SET instance_id = excluded.instance_id",
        )?
        .bind(project_id)
        .bind(from)
        .statement()
        .await?;
    } else {
        sql("DELETE FROM project_previous_defaults WHERE project_id = ?1")?
            .bind(project_id)
            .statement()
            .await?;
    }
    sql("UPDATE instances SET name = 'default', updated_at = ?2 WHERE id = ?1")?
        .bind(to)
        .bind(super::ts(now))
        .update()
        .await?;
    sql("UPDATE instance_nested SET candidate = 0 WHERE instance_id = ?1")?
        .bind(to)
        .statement()
        .await?;
    for id in from.into_iter().chain([to]) {
        crate::realtime::updated(crate::realtime::Record::Instance(id)).await?;
    }
    Ok(())
}
