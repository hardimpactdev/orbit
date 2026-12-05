use laravel::db::AnyTransaction;
use orbit_executor_core::seal;
use orbit_nats::machine::OrderPayload;
use serde_json::{Value, json};

/// The public half of a Node's executor database recipient key, which the Node's converge made there and the Gateway recorded on the
/// Node (docs/reference/executor.md#the-database-recipient-key).
const RECIPIENT: &str = "select executor_database_recipient from nodes where id=?";

fn usable(key: Option<String>) -> Option<String> {
    key.filter(|key| seal::contributory(key))
}

/// The Node's recorded recipient key, or none when no converge has reported one: its database orders cannot be sealed.
pub(in crate::families) async fn recipient(node: i64) -> laravel::Result<Option<String>> {
    Ok(usable(
        crate::activity_http::gateway_db()?
            .query(RECIPIENT)
            .bind(node)
            .scalar::<Option<String>>()
            .await?
            .flatten(),
    ))
}

/// [`recipient`], read in an admission's transaction.
pub(in crate::families) async fn recipient_in(
    tx: &mut AnyTransaction<'_>,
    node: i64,
) -> laravel::Result<Option<String>> {
    Ok(usable(
        tx.query(RECIPIENT)
            .bind(node)
            .scalar::<Option<String>>()
            .await?
            .flatten(),
    ))
}

pub(in crate::families) struct Credential {
    recipient: String,
    password: String,
    owner_password: Option<String>,
}

fn unavailable() -> laravel::Error {
    laravel::abort_with(503, "database.credential_unavailable")
}

pub(in crate::families) async fn admin(node: i64, intent: &Value) -> laravel::Result<Credential> {
    let recipient = intent["recipient"]
        .as_str()
        .filter(|key| seal::contributory(key))
        .ok_or_else(unavailable)?;
    let server = intent["server_id"].as_i64().ok_or_else(unavailable)?;
    let process = intent["process_id"].as_i64().ok_or_else(unavailable)?;
    let encrypted = crate::activity_http::gateway_db()?.query(
        "select root_password from database_servers where id=? and node_id=? and process_id=? and driver='pgsql'"
    ).bind(server).bind(node).bind(process).scalar::<String>().await?.ok_or_else(unavailable)?;
    let password = laravel::crypt::decrypt_string(&encrypted).map_err(|_| unavailable())?;
    if password.is_empty() || password.len() > 1024 || password.contains('\0') {
        return Err(unavailable());
    }
    Ok(Credential {
        recipient: recipient.to_owned(),
        password,
        owner_password: None,
    })
}

pub(super) async fn load(node: i64, intent: &Value) -> laravel::Result<Credential> {
    let mut credential = admin(node, intent).await?;
    let encrypted = crate::activity_http::gateway_db()?.query(
        "select password from database_connections where id=? and database_server_id=? and database=? and username=?"
    ).bind(intent["connection_id"].as_i64().ok_or_else(unavailable)?)
        .bind(intent["server_id"].as_i64().ok_or_else(unavailable)?)
        .bind(intent["database"].as_str().ok_or_else(unavailable)?)
        .bind(intent["owner"].as_str().ok_or_else(unavailable)?)
        .scalar::<String>().await?.ok_or_else(unavailable)?;
    let password = laravel::crypt::decrypt_string(&encrypted).map_err(|_| unavailable())?;
    if password.is_empty() || password.len() > 1024 || password.contains('\0') {
        return Err(unavailable());
    }
    credential.owner_password = Some(password);
    Ok(credential)
}

impl Credential {
    pub(in crate::families) fn seal(self, order: &mut OrderPayload) -> laravel::Result<()> {
        let binding = json!({
            "action": order.action,
            "operation": order.operation.as_str(),
            "node": order.node.as_str(),
            "nonce": order.nonce.to_string(),
            "input": order.input,
        });
        let mut secret = json!({"password": self.password});
        if let Some(owner_password) = self.owner_password {
            secret["owner_password"] = json!(owner_password);
        }
        let plaintext = serde_json::to_vec(&json!({"binding": binding, "secret": secret}))
            .map_err(|_| unavailable())?;
        order.input["sealed"] =
            json!(seal::seal(&self.recipient, &plaintext).map_err(|_| unavailable())?);
        Ok(())
    }
}
