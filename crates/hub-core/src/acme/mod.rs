//! Publicly trusted certificates for names that only the fleet reaches, over ACME with a DNS-01 challenge.
//!
//! The Hub orders each certificate itself and proves the name with a TXT record in the name's public zone, so nothing has to
//! reach the site from outside. The token of the zone, the account with the authority and the keys stay on the Hub, encrypted
//! with `APP_KEY`. The node that answers clients gets the finished certificate and its key in sealed params.

use std::{pin::Pin, sync::LazyLock, time::Duration};

use axum::{
    body::{Body, Bytes},
    http::{Request, Response},
};
use chrono::{DateTime, Utc};
use instant_acme::{
    Account, AccountCredentials, AuthorizationStatus, BodyWrapper, BytesResponse, ChallengeType,
    HttpClient, Identifier, NewAccount, NewOrder, Order, OrderStatus, RetryPolicy,
};
use rcgen::{CertificateParams, DistinguishedName, KeyPair, PKCS_ECDSA_P256_SHA256, PublicKeyData};
use reqwest::Client;
use zeroize::Zeroizing;

use crate::db::{self, certificates::Zone};
use crate::operations::JobError;

pub mod cloudflare;

pub const ZONE_MISSING: &str = "acme.zone_missing";
pub const DNS_FAILED: &str = "acme.dns_failed";
pub const ORDER_FAILED: &str = "acme.order_failed";
pub const CERTIFICATE_INVALID: &str = "acme.certificate_invalid";

/// How long the authority may take for each step of an order.
const PATIENCE: Duration = Duration::from_secs(120);
const RESPONSE_LIMIT: usize = 1024 * 1024;

/// Where the Hub orders certificates and proves names.
#[derive(Debug, Clone)]
pub struct Endpoints {
    /// The authority's ACME directory.
    pub directory: String,
    /// Cloudflare's API.
    pub cloudflare: String,
    /// How long a new record takes to reach every name server of its zone. The authority asks those, and a check that comes too
    /// early counts as a failed one.
    pub propagation: Duration,
    /// The first wait for the authority. Later ones are longer.
    pub poll: Duration,
}

impl Default for Endpoints {
    fn default() -> Self {
        Self {
            directory: instant_acme::LetsEncrypt::Production.url().to_owned(),
            cloudflare: "https://api.cloudflare.com/client/v4".into(),
            propagation: Duration::from_secs(20),
            poll: Duration::from_secs(1),
        }
    }
}

static CLIENT: LazyLock<Result<Client, &'static str>> = LazyLock::new(|| {
    orbit_http::hardened_client(Duration::from_secs(5), Duration::from_secs(15))
        .https_only(!cfg!(any(test, feature = "test-fixtures")))
        .timeout(Duration::from_secs(30))
        .user_agent("orbit-hub")
        .build()
        .map_err(|_| "could not initialize the HTTP client")
});

/// A certificate as the authority issued it, checked against what was asked for.
#[derive(Clone)]
pub struct Issued {
    pub chain: String,
    pub key: Zeroizing<String>,
    /// SHA-256 of the leaf's DER.
    pub leaf_sha256: String,
    pub not_before: DateTime<Utc>,
    pub not_after: DateTime<Utc>,
}

impl std::fmt::Debug for Issued {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Issued")
            .field("leaf_sha256", &self.leaf_sha256)
            .field("not_after", &self.not_after)
            .finish_non_exhaustive()
    }
}

/// The record with which the Hub proves `domain`.
fn challenge_name(domain: &str) -> String {
    format!("_acme-challenge.{domain}")
}

/// Orders a certificate for `domain` alone and proves the name in `zone`. The challenge record goes again, whatever came of it.
///
/// # Errors
///
/// [`DNS_FAILED`], [`ORDER_FAILED`] or [`CERTIFICATE_INVALID`]. None of their texts has a secret.
pub async fn order(endpoints: &Endpoints, zone: &Zone, domain: &str) -> Result<Issued, JobError> {
    let account = account(endpoints).await?;
    let names = [Identifier::Dns(domain.to_owned())];
    let mut order = account
        .new_order(&NewOrder::new(&names))
        .await
        .map_err(refused)?;
    let dns = cloudflare::Zone {
        origin: &endpoints.cloudflare,
        zone_id: &zone.zone_id,
        token: zone.token.as_ref(),
    };
    let mut records = Vec::new();
    let issued = fulfil(endpoints, &dns, domain, &mut order, &mut records).await;
    for record in records {
        if let Err(error) = dns.remove(&record).await {
            tracing::warn!(domain, %error, "an ACME challenge record stays in its zone until the next order");
        }
    }
    issued
}

async fn fulfil(
    endpoints: &Endpoints,
    dns: &cloudflare::Zone<'_>,
    domain: &str,
    order: &mut Order,
    records: &mut Vec<String>,
) -> Result<Issued, JobError> {
    let mut authorizations = order.authorizations();
    while let Some(authorization) = authorizations.next().await {
        let mut authorization = authorization.map_err(refused)?;
        match authorization.status {
            // The authority remembers an earlier proof for a while.
            AuthorizationStatus::Valid => continue,
            AuthorizationStatus::Pending => {}
            status => {
                let why = format!("the authorization of {domain} is {status:?}");
                return Err(JobError::coded(ORDER_FAILED, why));
            }
        }
        let mut challenge = authorization
            .challenge(ChallengeType::Dns01)
            .ok_or_else(|| {
                JobError::coded(ORDER_FAILED, "the authority offers no DNS challenge")
            })?;
        let value = challenge.key_authorization().dns_value();
        let record = dns
            .present(&challenge_name(domain), &value)
            .await
            .map_err(|why| JobError::coded(DNS_FAILED, why))?;
        records.push(record);
        tokio::time::sleep(endpoints.propagation).await;
        challenge.set_ready().await.map_err(refused)?;
    }
    let patience = RetryPolicy::new()
        .initial_delay(endpoints.poll)
        .backoff(1.5)
        .timeout(PATIENCE);
    let status = order.poll_ready(&patience).await.map_err(refused)?;
    if status != OrderStatus::Ready {
        return Err(JobError::coded(ORDER_FAILED, unproved(order, domain).await));
    }
    let key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).map_err(unusable)?;
    let mut request = CertificateParams::new(vec![domain.to_owned()]).map_err(unusable)?;
    request.distinguished_name = DistinguishedName::new();
    let request = request.serialize_request(&key).map_err(unusable)?;
    order.finalize_csr(request.der()).await.map_err(refused)?;
    let chain = order.poll_certificate(&patience).await.map_err(refused)?;
    check(chain, &key, domain, Utc::now())
}

/// Why the authority did not accept the proof of `domain`, in its words.
async fn unproved(order: &mut Order, domain: &str) -> String {
    let mut authorizations = order.authorizations();
    while let Some(Ok(mut authorization)) = authorizations.next().await {
        let Ok(now) = authorization.refresh().await else {
            break;
        };
        if let Some(problem) = now.challenges.iter().find_map(|one| one.error.as_ref()) {
            return brief(&format!("{domain} was not proved: {problem}"));
        }
    }
    format!("{domain} was not proved")
}

/// The Hub's account with the authority, which it makes with its first order.
async fn account(endpoints: &Endpoints) -> Result<Account, JobError> {
    let client = CLIENT
        .as_ref()
        .map_err(|error| JobError::coded(ORDER_FAILED, error))?;
    let builder = Account::builder_with_http(Box::new(Http(client.clone())));
    if let Some(stored) = db::certificates::account(&endpoints.directory)
        .await
        .map_err(db_error)?
    {
        let credentials: AccountCredentials = serde_json::from_str(stored.as_ref())
            .map_err(|_| JobError::coded(ORDER_FAILED, "the stored ACME account is invalid"))?;
        return builder.from_credentials(credentials).await.map_err(refused);
    }
    let new = NewAccount {
        contact: &[],
        terms_of_service_agreed: true,
        only_return_existing: false,
    };
    let (account, credentials) = builder
        .create(&new, endpoints.directory.clone(), None)
        .await
        .map_err(refused)?;
    let credentials = serde_json::to_string(&credentials)
        .map_err(|_| JobError::coded(ORDER_FAILED, "the new ACME account does not encode"))?;
    let credentials = db::encrypt(credentials).await.map_err(db_error)?;
    db::certificates::put_account(&endpoints.directory, &credentials)
        .await
        .map_err(db_error)?;
    Ok(account)
}

/// Checks that `chain` is for `domain` and `key`, and valid at `now`. A node gets nothing that its Caddy would refuse, which would
/// hold up every other site there.
fn check(
    chain: String,
    key: &KeyPair,
    domain: &str,
    now: DateTime<Utc>,
) -> Result<Issued, JobError> {
    let invalid = |why: &str| JobError::coded(CERTIFICATE_INVALID, why);
    let blocks = ::pem::parse_many(&chain).map_err(|_| invalid("the chain is no PEM"))?;
    let leaf = blocks
        .first()
        .filter(|_| blocks.iter().all(|block| block.tag() == "CERTIFICATE"))
        .ok_or_else(|| invalid("the chain is no list of certificates"))?;
    let (_, certificate) = x509_parser::parse_x509_certificate(leaf.contents())
        .map_err(|_| invalid("the certificate does not parse"))?;
    if certificate.tbs_certificate.subject_pki.raw != key.subject_public_key_info() {
        return Err(invalid("the certificate is for another key"));
    }
    let names = certificate.subject_alternative_name().ok().flatten();
    let named = names.is_some_and(|names| {
        names.value.general_names.iter().any(|name| {
            matches!(name, x509_parser::extensions::GeneralName::DNSName(name) if *name == domain)
        })
    });
    if !named {
        return Err(invalid("the certificate is for another name"));
    }
    let date = |at: x509_parser::time::ASN1Time| DateTime::from_timestamp(at.timestamp(), 0);
    let validity = certificate.validity();
    let (Some(not_before), Some(not_after)) = (date(validity.not_before), date(validity.not_after))
    else {
        return Err(invalid("the certificate has no dates"));
    };
    if not_before > now || not_after <= now {
        return Err(invalid("the certificate is not valid now"));
    }
    Ok(Issued {
        leaf_sha256: orbit_proto::pki::sha256_hex(leaf.contents()),
        key: Zeroizing::new(key.serialize_pem()),
        not_before,
        not_after,
        chain,
    })
}

fn refused(error: instant_acme::Error) -> JobError {
    JobError::coded(ORDER_FAILED, brief(&error.to_string()))
}

fn unusable(error: rcgen::Error) -> JobError {
    JobError::coded(ORDER_FAILED, error)
}

fn db_error(error: laravel::Error) -> JobError {
    tracing::error!(%error, "database error in an ACME order");
    JobError::coded(ORDER_FAILED, "database error")
}

/// The authority's text, on one line and not without end.
fn brief(text: &str) -> String {
    let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    line.chars().take(300).collect()
}

/// Orbit's hardened client as the one of the ACME library.
struct Http(Client);

impl HttpClient for Http {
    fn request(
        &self,
        request: Request<BodyWrapper<Bytes>>,
    ) -> Pin<Box<dyn Future<Output = Result<BytesResponse, instant_acme::Error>> + Send>> {
        let client = self.0.clone();
        Box::pin(async move {
            let other =
                |error: Box<dyn std::error::Error + Send + Sync>| instant_acme::Error::Other(error);
            let (parts, body) = request.into_parts();
            let body = axum::body::to_bytes(Body::new(body), RESPONSE_LIMIT)
                .await
                .map_err(|error| other(error.into()))?;
            let answer = client
                .request(parts.method, parts.uri.to_string())
                .headers(parts.headers)
                .body(body)
                .send()
                .await
                .map_err(|error| other(error.into()))?;
            let (status, headers) = (answer.status(), answer.headers().clone());
            let bytes = orbit_http::read_bounded_bytes(answer, RESPONSE_LIMIT)
                .await
                .map_err(|error| other(error.to_string().into()))?;
            let mut response = Response::new(Body::from(bytes));
            *response.status_mut() = status;
            *response.headers_mut() = headers;
            Ok(BytesResponse::from(response))
        })
    }
}

#[cfg(any(test, feature = "test-fixtures"))]
pub mod fake;

#[cfg(test)]
mod tests;
