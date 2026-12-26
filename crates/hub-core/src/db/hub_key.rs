//! The Hub's ed25519 signing key (`hub_signing_key`, one row). Every node pins its public half
//! ([`orbit_proto::bulk::HUB_KEY_VAR`]) and checks with it what the Hub signs, such as transfer tickets, without asking
//! the Hub. It is random and part of the Hub's database, so a restored backup keeps the key the nodes trust.

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chrono::Utc;
use ed25519_dalek::SigningKey;
use zeroize::Zeroizing;

use super::{Encrypted, Result, sql, ts};

/// The table's schema, applied by the `hub_signing_key` migration.
pub const CREATE_TABLE: &str = "CREATE TABLE hub_signing_key (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    public_key TEXT NOT NULL,
    private_key TEXT /* Encrypted<String> */ NOT NULL,
    created_at TEXT NOT NULL
)";

async fn stored() -> Result<Option<SigningKey>> {
    let Some(row) = sql("SELECT private_key FROM hub_signing_key WHERE id = 1")?
        .select_one()
        .await?
    else {
        return Ok(None);
    };
    let text = Zeroizing::new(row.try_get::<Encrypted<String>>(0)?.into_inner());
    let bytes = URL_SAFE_NO_PAD
        .decode(text.as_bytes())
        .map(Zeroizing::new)
        .ok()
        .and_then(|bytes| <[u8; 32]>::try_from(bytes.as_slice()).ok())
        .map(Zeroizing::new)
        .ok_or_else(|| laravel::Error::msg("the stored Hub signing key is malformed"))?;
    Ok(Some(SigningKey::from_bytes(&bytes)))
}

/// The signing key, made when the Hub has none yet.
pub async fn signing_key() -> Result<SigningKey> {
    if let Some(key) = stored().await? {
        return Ok(key);
    }
    let mut seed = Zeroizing::new([0u8; 32]);
    getrandom::fill(seed.as_mut_slice()).map_err(|e| laravel::Error::msg(e.to_string()))?;
    let private_key = super::encrypt(URL_SAFE_NO_PAD.encode(seed.as_slice())).await?;
    // Two first calls at once: the first insert wins, and both answer what is stored.
    sql(
        "INSERT INTO hub_signing_key (id, public_key, private_key, created_at) VALUES (1, ?1, ?2, ?3)
         ON CONFLICT (id) DO NOTHING",
    )?
    .bind(public(&SigningKey::from_bytes(&seed)))
    .bind(&private_key)
    .bind(ts(Utc::now()))
    .statement()
    .await?;
    stored()
        .await?
        .ok_or_else(|| laravel::Error::msg("the Hub signing key is gone"))
}

fn public(key: &SigningKey) -> String {
    URL_SAFE_NO_PAD.encode(key.verifying_key().to_bytes())
}

/// The public half as nodes pin it, unpadded base64url.
pub async fn public_key() -> Result<String> {
    signing_key().await.map(|key| public(&key))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[laravel::test(app = crate::testing::testing)]
    async fn the_hub_keeps_one_key_and_stores_it_encrypted(_app: laravel::Application) {
        let key = signing_key().await.unwrap();
        assert_eq!(signing_key().await.unwrap(), key);
        assert_eq!(
            orbit_proto::bulk::parse_hub_key(&public_key().await.unwrap()),
            Some(key.verifying_key().to_bytes())
        );
        let raw: String = sql("SELECT private_key FROM hub_signing_key")
            .unwrap()
            .scalar()
            .await
            .unwrap()
            .unwrap();
        assert!(!raw.contains(&URL_SAFE_NO_PAD.encode(key.to_bytes())));
    }
}
