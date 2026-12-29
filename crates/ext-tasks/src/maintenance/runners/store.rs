use laravel::db::{Connection, Row};
use orbit_extension::{HostResult, Refusal};
use uuid::Uuid;

#[derive(Debug)]
pub(super) struct Place {
    pub node: String,
    pub number: u32,
    pub runner: Option<Runner>,
    pub proof_copy: Option<Uuid>,
    pub retiring: bool,
}

#[derive(Debug)]
pub(super) struct Runner {
    pub project: i64,
    pub repository: String,
    pub name: String,
}

fn row(row: &Row) -> laravel::Result<Place> {
    let runner = match row.try_get::<Option<i64>>(2)? {
        Some(project) => Some(Runner {
            project,
            repository: row.try_get(3)?,
            name: row.try_get(4)?,
        }),
        None => None,
    };
    Ok(Place {
        node: row.try_get(0)?,
        number: row.try_get(1)?,
        runner,
        proof_copy: row.try_get(5)?,
        retiring: row.try_get(6)?,
    })
}

pub(super) async fn list(db: &Connection, node: Option<&str>) -> HostResult<Vec<Place>> {
    db.query(
        "SELECT (SELECT name FROM nodes WHERE id = node), place, project_id, repository, runner, proof_copy, retiring FROM task_ci_places
         WHERE (?1 IS NULL OR node = (SELECT id FROM nodes WHERE name = ?1)) ORDER BY (SELECT name FROM nodes WHERE id = node), place",
    )
    .bind(node)
    .select()
    .await
    .and_then(|rows| rows.iter().map(row).collect())
    .map_err(error)
}

pub(super) async fn insert(db: &Connection, place: &Place) -> HostResult<()> {
    let runner = place.runner.as_ref();
    db.query(
        "INSERT INTO task_ci_places (node, place, project_id, repository, runner)
         VALUES ((SELECT id FROM nodes WHERE name = ?1), ?2, ?3, ?4, ?5)",
    )
    .bind(&place.node)
    .bind(place.number)
    .bind(runner.map(|r| r.project))
    .bind(runner.map(|r| r.repository.as_str()))
    .bind(runner.map(|r| r.name.as_str()))
    .statement()
    .await
    .map_err(error)?;
    Ok(())
}

pub(super) async fn retire(db: &Connection, place: &Place) -> HostResult<()> {
    db.query("UPDATE task_ci_places SET retiring = 1 WHERE node = (SELECT id FROM nodes WHERE name = ?1) AND place = ?2")
        .bind(&place.node)
        .bind(place.number)
        .statement()
        .await
        .map_err(error)?;
    Ok(())
}

pub(super) async fn delete(db: &Connection, place: &Place) -> HostResult<()> {
    db.query("DELETE FROM task_ci_places WHERE node = (SELECT id FROM nodes WHERE name = ?1) AND place = ?2")
        .bind(&place.node)
        .bind(place.number)
        .statement()
        .await
        .map_err(error)?;
    Ok(())
}

pub(super) async fn set_claim(
    db: &Connection,
    place: &Place,
    copy: Option<Uuid>,
) -> HostResult<()> {
    db.query("UPDATE task_ci_places SET proof_copy = ?3 WHERE node = (SELECT id FROM nodes WHERE name = ?1) AND place = ?2")
        .bind(&place.node)
        .bind(place.number)
        .bind(copy)
        .statement()
        .await
        .map_err(error)?;
    Ok(())
}

pub(crate) async fn project_has_runners(db: &Connection, project: i64) -> HostResult<bool> {
    db.query("SELECT EXISTS (SELECT 1 FROM task_ci_places WHERE project_id = ?1)")
        .bind(project)
        .scalar::<bool>()
        .await
        .map_err(error)
        .map(Option::unwrap_or_default)
}

fn error(_: laravel::Error) -> Refusal {
    Refusal::new(500, "internal", "Could not access CI places.")
}
