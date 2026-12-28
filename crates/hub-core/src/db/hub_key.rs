//! The Hub's ed25519 signing key (`hub_signing_key`, one row). Every node pins its public half
//! ([`orbit_proto::bulk::HUB_KEY_VAR`]) and checks with it what the Hub signs without asking the Hub. It is random and
//! part of the Hub's database, so a restored backup keeps the key the nodes trust. Remote Control tokens have another
//! key ([`crate::remote_control`]).

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chrono::Utc;
use ed25519_dalek::SigningKey;
use orbit_proto::bulk::encode_hub_key;
use zeroize::Zeroizing;

use super::{Encrypted, Result, sql, ts};

async fn stored() -> Result<Option<SigningKey>> {
    let Some(row) = sql("SELECT private_key FROM hub_signing_key WHERE id = 1")?
        .select_one()
        .await?
    else {
        return Ok(None);
    };
    let text = Zeroizing::new(row.try_get::<Encrypted<String>>(0)?.into_inner());
    // The error names neither the text nor where it is malformed.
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
///
/// # Errors
/// The database cannot be read or written, or holds a malformed key, which is never replaced: the nodes pinned it.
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
    encode_hub_key(&key.verifying_key().to_bytes())
}

/// The public half as nodes pin it, unpadded base64url.
///
/// # Errors
/// As [`signing_key`].
pub async fn public_key() -> Result<String> {
    signing_key().await.map(|key| public(&key))
}

#[cfg(test)]
mod tests {
    use laravel::crypt::{Cipher, Encrypter};

    use super::*;

    async fn raw(column: &'static str) -> String {
        let query = match column {
            "public_key" => "SELECT public_key FROM hub_signing_key",
            _ => "SELECT private_key FROM hub_signing_key",
        };
        sql(query).unwrap().scalar().await.unwrap().unwrap()
    }

    #[test]
    fn the_hub_keeps_one_encrypted_key_across_restarts() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hub.db");
        let app_key = Encrypter::generate_key(Cipher::Aes256Cbc);
        let mut keys = Vec::new();
        for _ in 0..2 {
            let agent = crate::bus::fake::Agent::new(|_, _| panic!("no order is sent"));
            let app = crate::testing::file_builder(&path, &app_key, agent).create();
            laravel::testing::__run(app.scope(async || {
                laravel::db::migrate().await.unwrap();
                let (first, second) = tokio::join!(signing_key(), signing_key());
                let key = first.unwrap();
                assert_eq!(second.unwrap(), key);
                let public = public_key().await.unwrap();
                assert_eq!(
                    orbit_proto::bulk::parse_hub_key(&public),
                    Some(key.verifying_key().to_bytes())
                );
                assert_eq!(raw("public_key").await, public);
                let stored = raw("private_key").await;
                assert!(!stored.contains(&URL_SAFE_NO_PAD.encode(key.to_bytes())));
                keys.push(key);
            }));
        }
        assert_eq!(keys[0], keys[1]);
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn a_malformed_stored_key_is_refused_unnamed_and_kept(_app: laravel::Application) {
        signing_key().await.unwrap();
        // Synthetic, one byte short.
        let short = URL_SAFE_NO_PAD.encode([7u8; 31]);
        sql("UPDATE hub_signing_key SET private_key = ?1")
            .unwrap()
            .bind(crate::db::encrypt(short.clone()).await.unwrap())
            .statement()
            .await
            .unwrap();
        let stored = raw("private_key").await;
        for _ in 0..2 {
            let error = signing_key().await.unwrap_err();
            let text = format!("{error} {error:?}");
            assert!(
                text.contains("the stored Hub signing key is malformed"),
                "{text}"
            );
            assert!(!text.contains(&short), "{text}");
        }
        assert_eq!(raw("private_key").await, stored);
    }
}
