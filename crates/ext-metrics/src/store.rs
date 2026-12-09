use laravel::{crypt::Encrypted, db::Connection, model::FillValue};
use orbit_extension::{HostResult, Refusal, Secret};
use uuid::Uuid;

pub(super) struct Stack {
    pub node: String,
    pub domain: String,
    pub deployment: String,
    pub route_id: Option<i64>,
}

pub(super) struct Credentials {
    pub username: Secret,
    pub password: Secret,
}

pub(super) async fn stack(db: &Connection) -> HostResult<Option<Stack>> {
    db.query("SELECT node, domain, deployment, route_id FROM metrics_stack")
        .select_one()
        .await
        .map_err(storage_error)?
        .map(|row| {
            Ok(Stack {
                node: row.try_get(0).map_err(storage_error)?,
                domain: row.try_get(1).map_err(storage_error)?,
                deployment: row.try_get(2).map_err(storage_error)?,
                route_id: row.try_get(3).map_err(storage_error)?,
            })
        })
        .transpose()
}

pub(super) async fn place(db: &Connection, stack: &Stack) -> HostResult<()> {
    db.query("INSERT INTO metrics_stack (id, node, domain, deployment) VALUES (1, ?1, ?2, ?3)")
        .bind(&stack.node)
        .bind(&stack.domain)
        .bind(&stack.deployment)
        .statement()
        .await
        .map_err(storage_error)?;
    Ok(())
}

pub(super) async fn record_route(db: &Connection, id: i64) -> HostResult<()> {
    db.query("UPDATE metrics_stack SET route_id = ?1 WHERE id = 1")
        .bind(id)
        .statement()
        .await
        .map_err(storage_error)?;
    Ok(())
}

pub(super) async fn remove_stack(db: &Connection) -> HostResult<()> {
    db.query("DELETE FROM metrics_stack WHERE id = 1")
        .statement()
        .await
        .map_err(storage_error)?;
    Ok(())
}

pub(super) async fn credentials(db: &Connection) -> HostResult<Credentials> {
    if let Some(row) = db
        .query("SELECT username, password FROM metrics_credentials")
        .select_one()
        .await
        .map_err(storage_error)?
    {
        let secret = |index| {
            row.try_get::<Encrypted<String>>(index)
                .map(|value| Secret::new(value.into_inner()))
                .map_err(storage_error)
        };
        return Ok(Credentials {
            username: secret(0)?,
            password: secret(1)?,
        });
    }

    let username = "admin".to_owned();
    let password = Uuid::new_v4().simple().to_string();
    let encrypted_username = FillValue::<Encrypted<String>>::fill(username.clone())
        .await
        .map_err(storage_error)?;
    let encrypted_password = FillValue::<Encrypted<String>>::fill(password.clone())
        .await
        .map_err(storage_error)?;
    db.query("INSERT INTO metrics_credentials (id, username, password) VALUES (1, ?1, ?2)")
        .bind(encrypted_username)
        .bind(encrypted_password)
        .statement()
        .await
        .map_err(storage_error)?;
    Ok(Credentials {
        username: Secret::new(username),
        password: Secret::new(password),
    })
}

fn storage_error(_: laravel::Error) -> Refusal {
    Refusal::new(
        500,
        "metrics.storage_failed",
        "The Gateway could not read or write Metrics state.",
    )
}
