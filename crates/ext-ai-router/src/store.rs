//! The `ai_router_setups` row: what setup recorded, with its secrets encrypted with `APP_KEY`.

use chrono::Utc;
use laravel::crypt::Encrypted;
use laravel::db::{AnyQuery, AnyRow};
use orbit_extension::Secret;

type Result<T> = laravel::Result<T>;

fn sql(sql: &'static str) -> Result<AnyQuery<'static>> {
    Ok(laravel::db::default_connection()?.query(sql))
}

fn now() -> String {
    Utc::now().format("%F %T%.f%:z").to_string()
}

async fn encrypt(plain: &str) -> Result<Encrypted<String>> {
    laravel::model::FillValue::<Encrypted<String>>::fill(plain.to_owned()).await
}

fn secret(r: &AnyRow, i: usize) -> Result<Secret> {
    Ok(Secret::new(r.try_get::<Encrypted<String>>(i)?.into_inner()))
}

/// The stored setup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Row {
    pub node: String,
    pub cache_connection: String,
    pub router_url: String,
    pub management_key: Secret,
    pub client_key: Option<Secret>,
    pub read_token: Secret,
    pub control_token: Secret,
    pub environment_digest: Option<String>,
    pub process_id: Option<i64>,
    pub route_id: Option<i64>,
    pub firewall_node: Option<String>,
    pub firewall_rule_id: Option<i64>,
}

fn row(r: &AnyRow) -> Result<Row> {
    Ok(Row {
        node: r.try_get(0)?,
        cache_connection: r.try_get(1)?,
        router_url: r.try_get(2)?,
        management_key: secret(r, 3)?,
        client_key: r
            .try_get::<Option<Encrypted<String>>>(4)?
            .map(|s| Secret::new(s.into_inner())),
        read_token: secret(r, 5)?,
        control_token: secret(r, 6)?,
        environment_digest: r.try_get(7)?,
        process_id: r.try_get(8)?,
        route_id: r.try_get(9)?,
        firewall_node: r.try_get(10)?,
        firewall_rule_id: r.try_get(11)?,
    })
}

/// The setup, when there is one.
pub(crate) async fn get() -> Result<Option<Row>> {
    sql("SELECT node, cache_connection, router_url, management_key, client_key, read_token, control_token,
            environment_digest, process_id, route_id, firewall_node, firewall_rule_id
         FROM ai_router_setups WHERE id = 1")?
    .select_one()
    .await?
    .as_ref()
    .map(row)
    .transpose()
}

/// Records the setup's input and secrets. A setup again keeps the ids it created; a client key left out keeps the one
/// stored before.
pub(crate) async fn save(r: &Row) -> Result<()> {
    let client_key = match &r.client_key {
        Some(k) => Some(encrypt(k.expose()).await?),
        None => None,
    };
    sql("INSERT INTO ai_router_setups (id, node, cache_connection, router_url, management_key, client_key, read_token,
            control_token, environment_digest, process_id, route_id, firewall_node, firewall_rule_id, created_at, updated_at)
         VALUES (1, ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?13)
         ON CONFLICT (id) DO UPDATE SET node = ?1, cache_connection = ?2, router_url = ?3, management_key = ?4,
            client_key = coalesce(?5, client_key), read_token = ?6, control_token = ?7, environment_digest = ?8,
            process_id = ?9, route_id = ?10, firewall_node = ?11, firewall_rule_id = ?12, updated_at = ?13")?
    .bind(&r.node)
    .bind(&r.cache_connection)
    .bind(&r.router_url)
    .bind(&encrypt(r.management_key.expose()).await?)
    .bind(client_key.as_ref())
    .bind(&encrypt(r.read_token.expose()).await?)
    .bind(&encrypt(r.control_token.expose()).await?)
    .bind(&r.environment_digest)
    .bind(r.process_id)
    .bind(r.route_id)
    .bind(&r.firewall_node)
    .bind(r.firewall_rule_id)
    .bind(now())
    .statement()
    .await?;
    Ok(())
}

/// Ends the setup: the row and its secrets go.
pub(crate) async fn delete() -> Result<()> {
    sql("DELETE FROM ai_router_setups WHERE id = 1")?
        .statement()
        .await?;
    Ok(())
}
