use std::time::Duration;

use base64::Engine as _;
use orbit_nats::{
    crypto::OrderSigner,
    machine::{OrderPayload, PowerCheck},
    subjects,
};
use serde_json::{Value, json};

use super::incompatible;
use crate::engine::{node_id, now_ms};

pub(super) const RESEND: i64 = 10_000;
const ORDER_LIFETIME: i64 = 8_000;

#[derive(laravel::db::FromRow)]
pub(super) struct Step {
    pub(super) name: String,
    pub(super) node_id: i64,
    pub(super) action: String,
    pub(super) target: String,
    pub(super) status: String,
    pub(super) sends: i64,
    pub(super) first_sent_ms: Option<i64>,
    pub(super) resend_at_ms: Option<i64>,
}

async fn jetstream() -> laravel::Result<&'static async_nats::jetstream::Context> {
    static BUS: tokio::sync::OnceCell<async_nats::jetstream::Context> =
        tokio::sync::OnceCell::const_new();
    BUS.get_or_try_init(|| async {
        let seed_path = std::env::var_os("SPIKE_NATS_SEED_FILE").ok_or_else(incompatible)?;
        let nkey = std::fs::read_to_string(seed_path).map_err(|_| incompatible())?;
        let url = std::env::var("SPIKE_NATS_URL").map_err(|_| incompatible())?;
        let client = async_nats::ConnectOptions::with_nkey(nkey.trim().to_owned())
            .connect(url)
            .await
            .map_err(|_| incompatible())?;
        Ok(async_nats::jetstream::new(client))
    })
    .await
}

pub(super) async fn send(
    id: i64,
    step: &Step,
    input: Value,
    resend_at: i64,
) -> laravel::Result<()> {
    use async_nats::jetstream::consumer;

    let node = node_id(step.node_id)?;
    let js = jetstream().await?;
    let orders = js
        .get_stream(subjects::ORDERS)
        .await
        .map_err(|_| incompatible())?;
    let subject = subjects::node_orders(&node);
    let durable = subjects::node_consumer(&node);
    orders
        .get_or_create_consumer(
            &durable,
            consumer::pull::Config {
                durable_name: Some(durable.clone()),
                filter_subject: subject.clone(),
                ack_policy: consumer::AckPolicy::Explicit,
                ack_wait: Duration::from_secs(5),
                max_deliver: -1,
                deliver_policy: consumer::DeliverPolicy::All,
                ..Default::default()
            },
        )
        .await
        .map_err(|_| incompatible())?;
    let event = id.to_string().parse().map_err(|_| incompatible())?;
    let count = u32::try_from(step.sends + 1).map_err(|_| incompatible())?;
    let schedule = subjects::engine_schedule(&event, &step.name, count);
    let at = laravel::time::Timestamp::from_second((resend_at + 999).div_euclid(1_000))
        .map_err(|_| incompatible())?
        .strftime("%Y-%m-%dT%H:%M:%SZ")
        .to_string();
    let mut headers = async_nats::HeaderMap::new();
    headers.insert("Nats-Schedule", format!("@at {at}"));
    headers.insert("Nats-Schedule-Target", subjects::ENGINE_DEADLINE);
    headers.insert("Nats-Msg-Id", schedule.as_str());
    js.publish_with_headers(
        schedule,
        headers,
        json!({"operation": id, "step": step.name})
            .to_string()
            .into(),
    )
    .await
    .map_err(|_| incompatible())?
    .await
    .map_err(|_| incompatible())?;

    let key = std::env::var("ORBIT_EXECUTOR_SIGNING_KEY").map_err(|_| incompatible())?;
    let key = base64::engine::general_purpose::STANDARD
        .decode(key.trim())
        .map_err(|_| incompatible())?;
    let (seed, public) = key
        .split_at_checked(32)
        .filter(|(_, key)| key.len() == 32)
        .ok_or_else(incompatible)?;
    let seed: &[u8; 32] = seed.try_into().map_err(|_| incompatible())?;
    if ed25519_dalek::SigningKey::from_bytes(seed)
        .verifying_key()
        .as_bytes()
        != public
    {
        return Err(incompatible());
    }
    let mut nonce = [0; 16];
    getrandom::fill(&mut nonce).map_err(|_| incompatible())?;
    let expiry = resend_at - RESEND + ORDER_LIFETIME;
    if now_ms() >= expiry {
        // The deadline will reserve a fresh send. Never publish an order that outlives its reservation.
        return Ok(());
    }
    let order = OrderPayload {
        action: step.action.clone(),
        node,
        target: step.target.parse().map_err(|_| incompatible())?,
        operation: format!("{id}:{}", step.name)
            .parse()
            .map_err(|_| incompatible())?,
        nonce: hex::encode(nonce).parse().map_err(|_| incompatible())?,
        expires_ms: u64::try_from(expiry).map_err(|_| incompatible())?,
        power_check: PowerCheck::Default,
        input,
    };
    let wire = OrderSigner::from_seed(seed)
        .sign(&order)
        .map_err(|_| incompatible())?;
    let mut headers = async_nats::HeaderMap::new();
    headers.insert("Nats-Msg-Id", order.nonce.to_string());
    js.publish_with_headers(subject, headers, wire.0.into())
        .await
        .map_err(|_| incompatible())?
        .await
        .map_err(|_| incompatible())?;
    Ok(())
}
