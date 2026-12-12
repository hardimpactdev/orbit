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
