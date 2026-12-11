//! A JSON body that holds a secret (a password, a key, a token, an environment value). A body that does not parse is
//! refused with the API's `422 validation.failed` without quoting any of its values: serde's messages for a wrong type
//! or value (`invalid type: string "hunter2", expected ...`) quote the input, and both the HTTP answer and an MCP tool
//! result would carry it back.

use axum::{
    body::Bytes,
    extract::{FromRequest, Request},
    http::header,
};
use serde::de::DeserializeOwned;
use serde_json::error::Category;

use super::{ApiError, ApiResult};

/// Extracts `T` from a JSON body without echoing what the body held when it does not parse. A missing `Content-Type`
/// is accepted; one that is not JSON (a form, plain text) is refused.
#[derive(Debug, Clone, Copy, Default)]
pub struct SecretJson<T>(pub T);

impl<T, S> FromRequest<S> for SecretJson<T>
where
    T: DeserializeOwned,
    S: Send + Sync,
{
    type Rejection = ApiError;

    async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
        if !json_content_type(&req) {
            return Err(ApiError::validation(
                "body",
                "Expected request with `Content-Type: application/json`",
            ));
        }
        let bytes = Bytes::from_request(req, state)
            .await
            .map_err(|_| ApiError::validation("body", "the body could not be read"))?;
        secret_json(&bytes).map(SecretJson)
    }
}

/// Parses a secret-bearing JSON body; the refusal names where the body went wrong, never what it held.
pub fn secret_json<T: DeserializeOwned>(bytes: &[u8]) -> ApiResult<T> {
    serde_json::from_slice(bytes).map_err(|e| ApiError::validation("body", refusal(&e)))
}

/// What a client may learn from a parse error. Syntax and end-of-input messages hold only the position; a data error
/// keeps only a missing field's name, which comes from the schema.
fn refusal(e: &serde_json::Error) -> String {
    let (line, column) = (e.line(), e.column());
    match e.classify() {
        Category::Syntax | Category::Eof | Category::Io => {
            format!("the body is not valid JSON (line {line} column {column})")
        }
        Category::Data => match missing_field(e) {
            Some(field) => format!("missing field `{field}`"),
            None => format!(
                "the body has an unknown field or a field of the wrong type or value (line {line} column {column})"
            ),
        },
    }
}

/// The field of serde's `missing field `name`` message, when it is that message and the name is a plain identifier.
fn missing_field(e: &serde_json::Error) -> Option<String> {
    let text = e.to_string();
    let rest = text.strip_prefix("missing field `")?;
    let field = &rest[..rest.find('`')?];
    (!field.is_empty()
        && field
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_'))
    .then(|| field.to_owned())
}

fn json_content_type(req: &Request) -> bool {
    let Some(value) = req.headers().get(header::CONTENT_TYPE) else {
        return true;
    };
    let Ok(value) = value.to_str() else {
        return false;
    };
    let essence = value.split(';').next().unwrap_or("").trim();
    let Some((kind, subtype)) = essence.split_once('/') else {
        return false;
    };
    kind.eq_ignore_ascii_case("application")
        && (subtype.eq_ignore_ascii_case("json")
            || subtype.len() > 5 && subtype[subtype.len() - 5..].eq_ignore_ascii_case("+json"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::StatusCode;
    use serde::Deserialize;

    const SENTINEL: &str = "sentinel-hunter2-9f3c";

    #[derive(Debug, Deserialize)]
    #[serde(deny_unknown_fields)]
    #[allow(dead_code)]
    struct Body {
        username: String,
        password: String,
        port: Option<u16>,
    }

    async fn extract(content_type: Option<&str>, body: String) -> Result<Body, ApiError> {
        let mut req = Request::builder().method("POST").uri("/");
        if let Some(content_type) = content_type {
            req = req.header(header::CONTENT_TYPE, content_type);
        }
        let req = req.body(axum::body::Body::from(body)).unwrap();
        SecretJson::<Body>::from_request(req, &())
            .await
            .map(|SecretJson(b)| b)
    }

    fn assert_sanitized(err: &ApiError) {
        assert_eq!(err.status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(err.code, "validation.failed");
        let text = serde_json::to_string(&(&err.message, &err.details)).unwrap();
        assert!(
            !text.contains(SENTINEL),
            "the refusal echoed the secret: {text}"
        );
        assert!(
            !text.contains("hunter2"),
            "the refusal echoed part of the secret: {text}"
        );
    }

    #[tokio::test]
    async fn refusals_never_echo_a_secret() {
        let bodies = [
            // Wrong types: serde quotes the value.
            format!(r#"{{"username":"u","password":{{"x":"{SENTINEL}"}}}}"#),
            format!(r#"{{"username":"u","password":"p","port":"{SENTINEL}"}}"#),
            format!(r#"{{"username":["{SENTINEL}"],"password":"p"}}"#),
            format!(r#"["{SENTINEL}"]"#),
            format!(r#""{SENTINEL}""#),
            // Out of range: serde quotes the number.
            r#"{"username":"u","password":"p","port":99999999}"#.to_owned(),
            // An unknown field named with the secret.
            format!(r#"{{"username":"u","password":"p","{SENTINEL}":1}}"#),
            // Malformed JSON around the secret.
            format!(r#"{{"username":"u","password":"{SENTINEL}""#),
            format!(r#"{{"username":"u","password":{SENTINEL}}}"#),
            format!(r#"{{"username":"u","password":"{SENTINEL}",}}"#),
        ];
        for body in bodies {
            let err = extract(Some("application/json"), body.clone())
                .await
                .unwrap_err();
            assert_sanitized(&err);
            let err = extract(None, body).await.unwrap_err();
            assert_sanitized(&err);
        }
    }

    #[tokio::test]
    async fn a_missing_field_is_named() {
        let err = extract(
            Some("application/json"),
            format!(r#"{{"password":"{SENTINEL}"}}"#),
        )
        .await
        .unwrap_err();
        assert_sanitized(&err);
        assert_eq!(err.details.unwrap()["body"][0], "missing field `username`");
    }

    #[tokio::test]
    async fn a_valid_body_parses_with_or_without_a_json_content_type() {
        let body = format!(r#"{{"username":"u","password":"{SENTINEL}"}}"#);
        for content_type in [
            None,
            Some("application/json"),
            Some("application/json; charset=utf-8"),
            Some("application/merge-patch+json"),
        ] {
            let parsed = extract(content_type, body.clone()).await.unwrap();
            assert_eq!(parsed.password, SENTINEL);
        }
    }

    #[tokio::test]
    async fn a_non_json_content_type_is_refused() {
        let body = format!(r#"{{"username":"u","password":"{SENTINEL}"}}"#);
        for content_type in [
            "text/plain",
            "application/x-www-form-urlencoded",
            "application/jsonx",
        ] {
            let err = extract(Some(content_type), body.clone()).await.unwrap_err();
            assert_sanitized(&err);
        }
    }
}
