//! The DNS records of a zone at Cloudflare. The token stays on the Hub and in the `Authorization` header: no error, log line or
//! record has it, nor anything that Cloudflare says in a body.

use reqwest::{Method, StatusCode};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

/// Marks the records that the Hub made, so it never deletes another one.
const COMMENT: &str = "Orbit ACME challenge";
const RESPONSE_LIMIT: usize = 1024 * 1024;

/// One zone through its token.
pub struct Zone<'a> {
    pub origin: &'a str,
    pub zone_id: &'a str,
    pub token: &'a str,
}

/// Why a token is not taken.
#[derive(Debug, PartialEq, Eq)]
pub enum Refused {
    /// It reaches another zone, or not the one it is for.
    Scope,
    /// Cloudflare refused it or did not answer.
    Provider(String),
}

#[derive(Deserialize)]
struct Answer<T> {
    result: T,
}

#[derive(Deserialize)]
struct Named {
    id: String,
    name: String,
    #[serde(default)]
    comment: Option<String>,
}

/// The ID of `zone`, when it is the only zone that `token` reaches.
///
/// # Errors
///
/// [`Refused`].
pub async fn only_zone(origin: &str, token: &str, zone: &str) -> Result<String, Refused> {
    let url = format!("{origin}/zones?per_page=5");
    let zones: Vec<Named> = call(Method::GET, &url, token, None)
        .await
        .map_err(Refused::Provider)?;
    match <[Named; 1]>::try_from(zones) {
        Ok([only]) if only.name == zone && is_id(&only.id) => Ok(only.id),
        _ => Err(Refused::Scope),
    }
}

impl Zone<'_> {
    /// Makes the TXT record `name` with `value` the only one of the Hub at that name, and answers its ID. An order that was
    /// interrupted can have left one.
    ///
    /// # Errors
    ///
    /// When Cloudflare does not do it.
    pub async fn present(&self, name: &str, value: &str) -> Result<String, String> {
        let found = self.records(&format!("?type=TXT&name={name}&per_page=100"));
        let found: Vec<Named> = call(Method::GET, &found, self.token, None).await?;
        for left in found {
            if left.name == name && left.comment.as_deref() == Some(COMMENT) {
                self.remove(&left.id).await?;
            }
        }
        let record = json!({
            "type": "TXT", "name": name, "content": format!("\"{value}\""), "ttl": 60, "comment": COMMENT,
        });
        let made: Named = call(Method::POST, &self.records(""), self.token, Some(record)).await?;
        Ok(made.id)
    }

    /// Deletes the record `id`.
    ///
    /// # Errors
    ///
    /// When Cloudflare does not do it.
    pub async fn remove(&self, id: &str) -> Result<(), String> {
        if !is_id(id) {
            return Err("Cloudflare answered with an invalid record".into());
        }
        let url = self.records(&format!("/{id}"));
        call::<Value>(Method::DELETE, &url, self.token, None)
            .await
            .map(drop)
    }

    fn records(&self, rest: &str) -> String {
        format!("{}/zones/{}/dns_records{rest}", self.origin, self.zone_id)
    }
}

/// An ID goes into a path.
fn is_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 64 && id.bytes().all(|b| b.is_ascii_alphanumeric())
}

async fn call<T: DeserializeOwned>(
    method: Method,
    url: &str,
    token: &str,
    body: Option<Value>,
) -> Result<T, String> {
    let client = super::CLIENT
        .as_ref()
        .map_err(|error| (*error).to_owned())?;
    let mut request = client.request(method, url).bearer_auth(token);
    if let Some(body) = body {
        request = request.json(&body);
    }
    let response = request.send().await.map_err(|error| {
        if error.is_timeout() {
            "the request to Cloudflare timed out"
        } else {
            "the request to Cloudflare failed"
        }
    })?;
    let status = response.status();
    if status != StatusCode::OK {
        return Err(format!("Cloudflare answered HTTP {}", status.as_u16()));
    }
    let answer: Answer<T> = orbit_http::read_bounded_json(response, RESPONSE_LIMIT)
        .await
        .map_err(|_| "Cloudflare sent an invalid answer")?;
    Ok(answer.result)
}
