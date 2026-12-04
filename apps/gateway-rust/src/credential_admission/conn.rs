//! Conn credential operations on the private key-holding worker.
use laravel::axum::http::StatusCode;
use laravel::crypt::Encrypter;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::activity_http::{Answer, error, gateway_db};

#[derive(Deserialize, Serialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Request {
    ReadHeldSession {
        pairing_id: i64,
        environment_id: i64,
    },
}

pub(super) async fn apply(
    caller: i64,
    replay: Option<super::Replay>,
    input: Request,
) -> laravel::Result<Answer> {
    if replay.is_some() {
        return Ok(super::invalid());
    }
    let encrypter = Encrypter::from_config(&laravel::config::config().app)?;
    match input {
        Request::ReadHeldSession {
            pairing_id,
            environment_id,
        } => {
            if pairing_id < 1 || environment_id < 1 {
                return Ok(super::invalid());
            }
            // Load only Conn's currently usable session for the caller. Never
            // accept arbitrary ciphertext supplied by the listener.
            #[derive(laravel::db::FromRow)]
            struct HeldSession {
                session: String,
                expires_at: String,
            }
            let held = gateway_db()?
                .query("select session, strftime('%Y-%m-%dT%H:%M:%S',session_expires_at)||'+00:00' expires_at
                    from conn_pairings where id = ? and node_id = ?
                    and conn_environment_id = ? and held = 1 and session is not null
                    and withdrawn_at is null and revoked_at is null
                    and session_expires_at > datetime('now')")
                .bind(pairing_id)
                .bind(caller)
                .bind(environment_id)
                .select_one_as::<HeldSession>()
                .await?;
            match held {
                Some(held) => Ok((
                    StatusCode::OK,
                    json!({"session": encrypter.decrypt_string(&held.session)?, "expires_at": held.expires_at}),
                    None,
                )),
                None => Ok(error(
                    StatusCode::NOT_FOUND,
                    "http.404",
                    "Resource not found.",
                    json!({}),
                )),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use laravel::axum::{Json, body::to_bytes};
    use serde_json::Value;
    use std::{
        io::Write,
        process::{Command, Stdio},
    };

    fn php(input: &Value) -> Value {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/conn-credential-parity.php");
        let mut child = Command::new("php")
            .arg(path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("start the PHP parity fixture");
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.to_string().as_bytes())
            .unwrap();
        let reply = child.wait_with_output().unwrap();
        assert!(reply.status.success(), "PHP parity fixture failed");
        serde_json::from_slice(&reply.stdout).expect("fixture returned JSON")
    }

    async fn worker(caller: i64, input: Request) -> (StatusCode, Value) {
        let reply = super::super::admit(Ok(Json(super::super::Request {
            request_id: uuid::Uuid::new_v4().to_string(),
            caller,
            replay: None,
            operation: super::super::Operation::Conn { input },
        })))
        .await;
        assert_eq!(reply.headers()["cache-control"], "no-store");
        let status = reply.status();
        let bytes = to_bytes(reply.into_body(), 64 * 1024).await.unwrap();
        (status, serde_json::from_slice(&bytes).unwrap())
    }

    #[tokio::test]
    async fn held_session_decrypts_with_the_previous_key() {
        use base64::Engine as _;
        let base64 = base64::engine::general_purpose::STANDARD;
        let key = base64.encode([23u8; 32]);
        let old_key = base64.encode([42u8; 32]);
        let database_file = tempfile::NamedTempFile::new().unwrap();
        let database = format!("sqlite://{}", database_file.path().display());
        let fixture = json!({
            "fixture_key": key, "fixture_previous_key": old_key, "caller": 17,
            "session": "disposable held-session fixture"
        });
        let app = laravel::Application::configure()
            .replace_env(laravel::config::Env::default())
            .with_config(move |config, _| {
                config.app.key = Some(format!("base64:{key}"));
                config.app.previous_keys = vec![format!("base64:{old_key}")];
                config.database.add_connection(
                    "gateway",
                    laravel::config::database::ConnectionConfig::new(database),
                );
            })
            .create();
        let php_enabled = std::env::var_os("CONN_PHP_CREDENTIAL_PARITY").is_some();
        let baseline = php_enabled.then(|| php(&fixture));
        app.scope(async || {
            let db = gateway_db().unwrap();
            db.query("create table conn_pairings (id integer primary key, conn_environment_id integer, node_id integer,
                held integer, session text, withdrawn_at text, revoked_at text, session_expires_at text)").statement().await.unwrap();
            let existing = baseline.as_ref().map(|php| php["existing_session"].as_str().unwrap().to_owned())
                .unwrap_or_else(|| Encrypter::new([42u8; 32], laravel::crypt::Cipher::Aes256Cbc)
                    .unwrap().encrypt_string(fixture["session"].as_str().unwrap()).unwrap());
            db.query("insert into conn_pairings values (1, 4, 17, 1, ?, null, null, datetime('now','+1 hour'))")
                .bind(existing).statement().await.unwrap();
            let read = || Request::ReadHeldSession {pairing_id: 1, environment_id: 4};
            let (status, session) = worker(17, read()).await;
            assert_eq!(status, StatusCode::OK);
            assert!(session["session"] == fixture["session"]);
            assert_eq!(worker(18, read()).await.0, StatusCode::NOT_FOUND);
            assert_eq!(worker(17, Request::ReadHeldSession { pairing_id: 1, environment_id: 5 }).await.0, StatusCode::NOT_FOUND);
            db.query("update conn_pairings set revoked_at = datetime('now') where id = 1").statement().await.unwrap();
            assert_eq!(worker(17, read()).await.0, StatusCode::NOT_FOUND);

        }).await;
    }
}
