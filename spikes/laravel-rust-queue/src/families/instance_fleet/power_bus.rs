use base64::{Engine as _, engine::general_purpose::STANDARD};
use orbit_nats::{
    crypto::OrderSigner,
    ids::Nonce,
    machine::{OrderPayload, PowerCheck},
    subjects,
};
use serde_json::{Value, json};
use tokio::sync::OnceCell;

use crate::engine;

pub(super) const EXPIRES_AFTER_MS: u64 = 8_000;
static BUS: OnceCell<async_nats::jetstream::Context> = OnceCell::const_new();

fn error(error: impl std::fmt::Display) -> laravel::Error {
    laravel::abort_with(503, error.to_string())
}

async fn bus() -> laravel::Result<&'static async_nats::jetstream::Context> {
    BUS.get_or_try_init(|| async {
        let url = std::env::var("SPIKE_NATS_URL").map_err(error)?;
        let options = if let Some(path) = std::env::var_os("SPIKE_NATS_SEED_FILE") {
            let seed = std::fs::read_to_string(path).map_err(error)?;
            async_nats::ConnectOptions::with_nkey(seed.trim().to_owned())
        } else {
            async_nats::ConnectOptions::new()
        };
        let client = options.connect(url).await.map_err(error)?;
        Ok(async_nats::jetstream::new(client))
    })
    .await
}

pub(super) fn sign_order(
    action: &str,
    node: i64,
    target: &str,
    operation: &str,
    power_check: PowerCheck,
    input: Value,
) -> laravel::Result<(String, Nonce, u64)> {
    let encoded = std::env::var("ORBIT_EXECUTOR_SIGNING_KEY")
        .map_err(|_| error("executor.signing_key_missing"))?;
    let decoded = STANDARD
        .decode(encoded.trim())
        .map_err(|_| error("executor.signing_key_invalid"))?;
    let (seed, public) = decoded
        .split_at_checked(32)
        .ok_or_else(|| error("executor.signing_key_invalid"))?;
    let seed: &[u8; 32] = seed.try_into().map_err(error)?;
    if ed25519_dalek::SigningKey::from_bytes(seed)
        .verifying_key()
        .as_bytes()
        != public
    {
        return Err(error("executor.signing_key_invalid"));
    }

    let mut random = [0_u8; 16];
    getrandom::fill(&mut random).map_err(error)?;
    let expires_ms = u64::try_from(engine::now_ms()).map_err(error)? + EXPIRES_AFTER_MS;
    let payload = OrderPayload {
        action: action.to_owned(),
        node: engine::node_id(node)?,
        target: target.parse().map_err(error)?,
        operation: operation.parse().map_err(error)?,
        nonce: hex::encode(random).parse().map_err(error)?,
        expires_ms,
        power_check,
        input,
    };
    let wire = OrderSigner::from_seed(seed)
        .sign(&payload)
        .map_err(error)?
        .0;
    Ok((wire, payload.nonce, expires_ms))
}

pub(super) async fn publish_order(node: i64, nonce: &Nonce, wire: String) -> laravel::Result<()> {
    engine::publish_raw(
        subjects::node_orders(&engine::node_id(node)?),
        nonce.to_string(),
        wire.into_bytes(),
    )
    .await
}

pub(super) async fn schedule_deadline(
    id: i64,
    step: &str,
    first_sent: i64,
    due: i64,
) -> laravel::Result<()> {
    let mut headers = async_nats::HeaderMap::new();
    let at = laravel::time::Timestamp::from_second((due + 999).div_euclid(1000)).map_err(error)?;
    headers.insert(
        "Nats-Schedule",
        format!("@at {}", at.strftime("%Y-%m-%dT%H:%M:%SZ")).as_str(),
    );
    headers.insert("Nats-Schedule-Target", subjects::ENGINE_DEADLINE);
    let generation = u32::try_from(due.saturating_sub(first_sent)).map_err(error)?;
    publish(
        subjects::engine_schedule(&id.to_string().parse().map_err(error)?, step, generation),
        headers,
        json!({"operation": id, "step": step}).to_string(),
    )
    .await
}

async fn publish(
    subject: String,
    headers: async_nats::HeaderMap,
    payload: String,
) -> laravel::Result<()> {
    bus()
        .await?
        .publish_with_headers(subject, headers, payload.into())
        .await
        .map_err(error)?
        .await
        .map_err(error)?;
    Ok(())
}
