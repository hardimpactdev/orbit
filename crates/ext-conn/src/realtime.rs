//! `realtime:auth` (`POST /api/v1/realtime/auth`): a NATS credential for one client of one profile.
//!
//! The Gateway makes the client's two pull consumers on the events stream, or keeps them while they live: `fleet`
//! on the record events and `profile` on its profile's own events. The client connects to `url` (the Gateway's TLS
//! WebSocket listener, under the Orbit root CA) with `token` as its NATS token and `inbox_prefix` as its inbox
//! prefix, and may then pull from, read and acknowledge on those two consumers. It may read nothing else.
//!
//! The credential ends at `expires_at`; NATS then drops the connection. The client asks again with the same `client`
//! and, in `after`, the last stream sequence it read on each consumer. A consumer that still lives keeps its place;
//! one that is gone is made again to start right after `after`. The stream keeps an hour of events.
//!
//! Ported from Orbit's `RealtimeAuthController.php` and `ConnRealtimeController.php` (the Conn profile key) and the
//! Gateway-opened consumers of Orbit's ADR 0275, on NATS instead of Reverb.

use laravel::container::Inject;
use laravel::http::{IntoResponse, Json, Response, StatusCode};
use laravel::routing::Router;
use orbit_extension::live::{Connection, Grant, LiveGrants, Resume};
use orbit_proto::live::{Part, is_client_name};
use orbit_proto::stream;
use serde_json::{Value, json};

/// Registers `realtime:auth`.
pub fn routes(route: &mut Router) {
    route.post("/realtime/auth", auth);
}

fn refuse(status: StatusCode, code: &str, message: &str) -> Response {
    (
        status,
        Json(json!({"error": {"code": code, "message": message}})),
    )
        .into_response()
}

/// What a request asks for.
#[derive(Debug, PartialEq, Eq)]
struct Ask {
    profile: i64,
    client: String,
    resume: Resume,
}

/// The request's profile, client name and resume sequences, or the refusal.
fn read(body: &Value) -> Result<Ask, Response> {
    let invalid = |message| {
        refuse(
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation_failed",
            message,
        )
    };
    let profile = body["profile"]
        .as_i64()
        .filter(|p| *p > 0)
        .ok_or_else(|| invalid("profile must be a positive profile id"))?;
    let client = match &body["client"] {
        Value::Null => uuid::Uuid::new_v4().simple().to_string(),
        Value::String(c) if is_client_name(c) => c.clone(),
        _ => {
            return Err(invalid(
                "client must be 1 to 32 lowercase letters and digits",
            ));
        }
    };
    let after = |part: &str| match &body["after"][part] {
        Value::Null => Ok(None),
        v => v
            .as_u64()
            .map(Some)
            .ok_or_else(|| invalid("after.fleet and after.profile must be stream sequences")),
    };
    if !(body["after"].is_null() || body["after"].is_object()) {
        return Err(invalid("after must be an object"));
    }
    Ok(Ask {
        profile,
        client,
        resume: Resume {
            fleet: after("fleet")?,
            profile: after("profile")?,
        },
    })
}

/// The answer for a granted credential.
fn answer(connection: &Connection, grant: &Grant, profile: i64, client: &str) -> Value {
    let consumer = |part: Part| {
        json!({
            "name": stream::client_consumer(profile, client, part),
            "filter": part.filter(&connection.prefix, profile),
        })
    };
    let expires_at = chrono::DateTime::from_timestamp(grant.expires_at, 0)
        .map(|t| t.to_rfc3339_opts(chrono::SecondsFormat::Secs, true));
    json!({"data": {
        "url": connection.url,
        "token": grant.token,
        "expires_at": expires_at,
        "profile": profile,
        "client": client,
        "inbox_prefix": format!("_INBOX.p{profile}-{client}"),
        "stream": connection.stream,
        "consumers": {"fleet": consumer(Part::Fleet), "profile": consumer(Part::Profile)},
    }})
}

async fn auth(grants: Inject<dyn LiveGrants>, Json(body): Json<Value>) -> Response {
    let ask = match read(&body) {
        Ok(ask) => ask,
        Err(refused) => return refused,
    };
    match grants.grant(ask.profile, &ask.client, ask.resume).await {
        Ok(grant) => Json(answer(
            &grants.connection(),
            &grant,
            ask.profile,
            &ask.client,
        ))
        .into_response(),
        Err(err) => {
            tracing::warn!(%err, "realtime:auth");
            refuse(
                StatusCode::SERVICE_UNAVAILABLE,
                "realtime.unavailable",
                "the Gateway's NATS or its events stream is not available",
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_answer_names_the_profile_consumers_and_inbox() {
        let connection = Connection {
            url: Some("wss://10.0.0.1:4223".into()),
            prefix: "omega".into(),
            stream: "OMEGA_EVENTS".into(),
        };
        let grant = Grant {
            token: "live1.7.abc.60.mac".into(),
            expires_at: 60,
        };
        assert_eq!(
            answer(&connection, &grant, 7, "abc"),
            json!({"data": {
                "url": "wss://10.0.0.1:4223",
                "token": "live1.7.abc.60.mac",
                "expires_at": "1970-01-01T00:01:00Z",
                "profile": 7,
                "client": "abc",
                "inbox_prefix": "_INBOX.p7-abc",
                "stream": "OMEGA_EVENTS",
                "consumers": {
                    "fleet": {"name": "p7-abc-fleet", "filter": "omega.events.>"},
                    "profile": {"name": "p7-abc-profile", "filter": "omega.profiles.7.>"},
                },
            }})
        );
    }

    #[test]
    fn a_bad_request_is_refused() {
        for body in [
            json!({}),
            json!({"profile": 0}),
            json!({"profile": "7"}),
            json!({"profile": 7, "client": "A.b"}),
            json!({"profile": 7, "client": ">"}),
            json!({"profile": 7, "after": 3}),
            json!({"profile": 7, "after": {"fleet": -1}}),
        ] {
            assert_eq!(
                read(&body).unwrap_err().status(),
                StatusCode::UNPROCESSABLE_ENTITY,
                "{body}"
            );
        }
    }

    #[test]
    fn a_request_names_its_client_and_resume_or_gets_a_fresh_name() {
        let ask = read(&json!({"profile": 7})).unwrap();
        assert_eq!((ask.profile, ask.resume), (7, Resume::default()));
        assert!(is_client_name(&ask.client), "{}", ask.client);
        let ask = read(&json!({"profile": 7, "client": "abc", "after": {"fleet": 12}})).unwrap();
        assert_eq!(ask.client, "abc");
        assert_eq!(
            ask.resume,
            Resume {
                fleet: Some(12),
                profile: None
            }
        );
    }
}
