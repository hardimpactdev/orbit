//! How a node gets its identity on the message bus without a known source address, such as a Mac behind NAT.
//!
//! The Hub makes a token for one node ([`issue`]) and somebody hands it to the machine. The machine makes its own key and
//! gives the token with the public half ([`redeem`]). It gets its certificate and every address of the bus. A token works
//! once and for [`LIFETIME`]; the Hub stores only its digest.

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chrono::{DateTime, TimeDelta, Utc};
use orbit_bus_proto::{Endpoint, Principal};
use orbit_proto::pki::sha256_hex;
use zeroize::Zeroizing;

use crate::{db, pki};

/// How long a token works.
pub const LIFETIME: TimeDelta = TimeDelta::minutes(15);
/// How long a node's bus certificate lasts.
const CERTIFICATE: TimeDelta = TimeDelta::days(90);

/// Why an enrollment did not happen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// No node has the name.
    NodeMissing,
    /// The token is unknown, too old, replaced or used. The answer does not tell which.
    TokenInvalid,
    /// The public key cannot be certified. The token still works.
    KeyInvalid(String),
    /// The Hub could not do its part.
    Failed(String),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NodeMissing => f.write_str("bus_enrollment.node_missing: no such node"),
            Self::TokenInvalid => {
                f.write_str("bus_enrollment.token_invalid: the token does not work, or no longer")
            }
            Self::KeyInvalid(why) => write!(f, "bus_enrollment.key_invalid: {why}"),
            Self::Failed(why) => write!(f, "bus_enrollment.failed: {why}"),
        }
    }
}

impl std::error::Error for Error {}

fn failed(error: impl std::fmt::Display) -> Error {
    Error::Failed(error.to_string())
}

/// A new token.
#[derive(Clone)]
pub struct Issued {
    /// The secret. It is shown once.
    pub token: Zeroizing<String>,
    pub expires_at: DateTime<Utc>,
    /// SHA-256 of the Fleet Root CA certificate's DER. The machine compares it with the root it gets.
    pub root_sha256: String,
}

impl std::fmt::Debug for Issued {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Issued")
            .field("expires_at", &self.expires_at)
            .finish_non_exhaustive()
    }
}

/// A node's identity on the bus. The key never left the node.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Enrolled {
    pub node: String,
    /// The certificate over the node's public key, PEM.
    pub certificate: String,
    /// The Fleet Root CA certificate, PEM.
    pub root: String,
    /// Every address of the bus, for QUIC and for WSS.
    pub endpoints: Vec<Endpoint>,
}

/// Makes a token for `node`. An earlier one stops working.
pub async fn issue(node: &str, now: DateTime<Utc>) -> Result<Issued, Error> {
    if db::get_node(node).await.map_err(failed)?.is_none() {
        return Err(Error::NodeMissing);
    }
    let root = pki::root().await.map_err(failed)?;
    let mut secret = Zeroizing::new([0u8; 32]);
    getrandom::fill(secret.as_mut_slice()).map_err(failed)?;
    let token = Zeroizing::new(URL_SAFE_NO_PAD.encode(secret.as_slice()));
    let expires_at = now + LIFETIME;
    db::bus_enrollments::put(node, &sha256_hex(token.as_bytes()), expires_at)
        .await
        .map_err(failed)?;
    Ok(Issued {
        token,
        expires_at,
        root_sha256: pki::certificate_sha256(&root.certificate).map_err(failed)?,
    })
}

/// Uses `token` up and certifies `public_key`, a PEM `PUBLIC KEY`, for its node. `endpoints` is where the bus is.
pub async fn redeem(
    token: &str,
    public_key: &str,
    endpoints: Vec<Endpoint>,
    now: DateTime<Utc>,
) -> Result<Enrolled, Error> {
    let digest = sha256_hex(token.as_bytes());
    let node = db::bus_enrollments::node(&digest, now)
        .await
        .map_err(failed)?
        .ok_or(Error::TokenInvalid)?;
    let root = pki::root().await.map_err(failed)?;
    let principal = Principal::Node(node.clone());
    let certificate = pki::issue_bus(&root, &principal, &[], public_key, CERTIFICATE, now)
        .map_err(|error| match error {
            pki::Error::Key(why) => Error::KeyInvalid(why),
            other => failed(other),
        })?;
    // Only the call that uses the token up hands its certificate out.
    if !db::bus_enrollments::take(&digest, now)
        .await
        .map_err(failed)?
    {
        return Err(Error::TokenInvalid);
    }
    Ok(Enrolled {
        node,
        certificate,
        root: root.certificate,
        endpoints,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn endpoints() -> Vec<Endpoint> {
        ["quic://203.0.113.7:4470", "wss://bus.example.com:4470"]
            .map(|text| text.parse().unwrap())
            .into()
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn a_token_enrolls_its_node_once(_app: laravel::Application) {
        let now = Utc::now();
        assert_eq!(issue("studio", now).await.unwrap_err(), Error::NodeMissing);
        db::insert_node("studio", "10.0.0.5", &[], now)
            .await
            .unwrap();
        let key = rcgen::KeyPair::generate().unwrap();
        let public = key.public_key_pem();
        let redeem_at = async |token: &str, at| redeem(token, &public, endpoints(), at).await;

        let replaced = issue("studio", now).await.unwrap();
        let issued = issue("studio", now).await.unwrap();
        for (token, at) in [
            (replaced.token.as_str(), now),
            ("other", now),
            (issued.token.as_str(), issued.expires_at),
        ] {
            assert_eq!(redeem_at(token, at).await, Err(Error::TokenInvalid));
        }
        // A machine that sent a bad key tries again with the same token.
        let bad = redeem(&issued.token, "no key", endpoints(), now).await;
        assert!(matches!(bad, Err(Error::KeyInvalid(_))), "{bad:?}");

        let enrolled = redeem_at(&issued.token, now).await.unwrap();
        assert_eq!(enrolled.node, "studio");
        assert_eq!(enrolled.endpoints, endpoints());
        assert_eq!(
            pki::certificate_sha256(&enrolled.root).unwrap(),
            issued.root_sha256
        );
        let name = Principal::Node("studio".into()).certificate_name().unwrap();
        let pem = [enrolled.certificate.as_str(), &key.serialize_pem()].concat();
        // It is as short as the check's renewal margin, so the check is made within its backdated start.
        let early = now - TimeDelta::minutes(30);
        assert!(pki::server_pem_valid(&enrolled.root, &pem, &[&name], early));
        assert_eq!(
            redeem_at(&issued.token, now).await,
            Err(Error::TokenInvalid)
        );
    }

    /// The certificates the Hub issues work at a real bus server: its own with every address, the Hub's, and an enrolled
    /// node's.
    #[laravel::test(app = crate::testing::testing)]
    async fn an_enrolled_node_connects_to_a_bus_the_hub_certified(_app: laravel::Application) {
        use orbit_bus_client::{Client, Config, Credentials, client::Synced, link::Tuning};
        use orbit_bus_proto::directory::{Acl, Directory, Update};
        let now = Utc::now();
        db::insert_node("studio", "10.0.0.5", &[], now)
            .await
            .unwrap();
        let root = pki::root().await.unwrap();
        let certified = |principal: Principal, hosts: &[&str]| {
            let key = rcgen::KeyPair::generate().unwrap();
            let public = key.public_key_pem();
            let certificate =
                pki::issue_bus(&root, &principal, hosts, &public, CERTIFICATE, now).unwrap();
            (certificate, key.serialize_pem())
        };
        let hosts = ["bus.example.com", "10.6.0.1", "127.0.0.1", "localhost"];
        let (certificate, key) = certified(Principal::Bus("one".into()), &hosts);
        let dir = tempfile::tempdir().unwrap();
        let config = orbit_bus::Config {
            certificate,
            key,
            root: root.certificate.clone(),
            quic: "127.0.0.1:0".parse().unwrap(),
            wss: "127.0.0.1:0".parse().unwrap(),
            state_dir: dir.path().to_owned(),
            relay: None,
        };
        let bus = orbit_bus::Bus::start(config, orbit_bus::Limits::default())
            .await
            .unwrap();
        let endpoints = vec![
            format!("quic://127.0.0.1:{}", bus.quic.port())
                .parse()
                .unwrap(),
            format!("wss://localhost:{}", bus.wss.port())
                .parse()
                .unwrap(),
        ];
        let connect = async |certificate, key, root, endpoints| {
            let client = Client::start(Config {
                endpoints,
                root,
                credentials: Credentials::Certificate { certificate, key },
                tuning: Tuning::default(),
            })
            .unwrap();
            let limit = std::time::Duration::from_secs(10);
            let connected = tokio::time::timeout(limit, client.connected()).await;
            (connected.unwrap().principal, client)
        };
        let (certificate, key) = certified(Principal::Hub, &[]);
        let (_, hub) = connect(
            certificate,
            key,
            root.certificate.clone(),
            endpoints.clone(),
        )
        .await;
        let studio = Principal::Node("studio".into());
        let directory = Directory {
            version: 1,
            principals: [(studio.clone(), Acl::default())].into(),
            ..Directory::default()
        };
        let stamp = directory.stamp();
        let synced = hub
            .sync_directory(stamp, &Update::Snapshot(directory))
            .await;
        assert_eq!(synced.unwrap(), Synced::Holds(stamp));

        let token = issue("studio", now).await.unwrap().token;
        let key = rcgen::KeyPair::generate().unwrap();
        let enrolled = redeem(&token, &key.public_key_pem(), endpoints, now)
            .await
            .unwrap();
        // Over each address it was given.
        for endpoint in enrolled.endpoints {
            let (certificate, root) = (enrolled.certificate.clone(), enrolled.root.clone());
            let (principal, _node) =
                connect(certificate, key.serialize_pem(), root, vec![endpoint]).await;
            assert_eq!(principal, studio);
        }
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn of_two_uses_at_once_one_counts(_app: laravel::Application) {
        let now = Utc::now();
        db::insert_node("studio", "10.0.0.5", &[], now)
            .await
            .unwrap();
        let public = rcgen::KeyPair::generate().unwrap().public_key_pem();
        for _ in 0..5 {
            let token = issue("studio", now).await.unwrap().token;
            let uses = futures::future::join_all(
                (0..4).map(|_| redeem(&token, &public, endpoints(), now)),
            )
            .await;
            assert_eq!(uses.iter().filter(|used| used.is_ok()).count(), 1);
        }
    }
}
