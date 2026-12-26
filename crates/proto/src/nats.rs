//! The NATS broker's configuration contract: what the Hub prepares for the node that holds the `nats` role, and the
//! pure renderer that turns it into `nats.conf` text.
//!
//! The Hub alone holds `ORBIT_NATS_SEED` and the Fleet Root CA key. It derives the public authorization keys, signs
//! the WebSocket leaf and sends a [`BrokerConfig`] inside the sealed `role.add` and `node.converge` orders of the
//! `nats` node. A broker host never sees the seed. The only secret the payload carries is the leaf's private key, in a
//! [`Secret`], whose `Debug` never shows it.
//!
//! `orbit-gateway nats-config` renders the same text through [`authorization`] and [`with_websocket`], so the Hub's own
//! broker and a managed one get one configuration.

use std::net::SocketAddr;

use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

/// The account the Gateway and every node user join: the one that holds the streams.
pub const ACCOUNT: &str = "ORBIT";

/// The prefix of the `nats-server` system requests the Gateway may call through its account.
pub const SERVER_REQUEST: &str = "$SYS.REQ.SERVER";

/// The account-scoped `CONNZ` system request the Gateway calls to seed live node connections.
pub const ACCOUNT_CONNZ: &str = "$SYS.REQ.ACCOUNT.ORBIT.CONNZ";

/// The system advisory published whenever a client connects to [`ACCOUNT`].
pub const CONNECT_ADVISORY: &str = "$SYS.ACCOUNT.ORBIT.CONNECT";

/// The system advisory published whenever a client disconnects from [`ACCOUNT`].
pub const DISCONNECT_ADVISORY: &str = "$SYS.ACCOUNT.ORBIT.DISCONNECT";

/// Wildcard matching [`CONNECT_ADVISORY`] and [`DISCONNECT_ADVISORY`] on one ordered subscription.
pub const ACCOUNT_ADVISORY_WILDCARD: &str = "$SYS.ACCOUNT.ORBIT.*";

/// Where the managed broker keeps its JetStream store.
pub const STORE_DIR: &str = "/var/lib/nats";

/// The most the [`ACCOUNT`]'s streams may reserve or store on disk together (4 TB).
///
/// JetStream reserves a stream's `max_bytes` when the stream is made, and refuses a stream whose reservation no longer
/// fits. Every node has two object buckets of 20 GiB, so this is what 92 nodes and the seed archives need, more than a
/// broker's disk: each bucket's own `max_bytes` is what stops a runaway upload.
///
/// It sits on the account, not in the top-level `jetstream` block: the authorization is also included by brokers whose
/// own config names the store, and `nats-server` lets a second top-level block silently replace the first, store
/// directory included. The server reserves too, by default from three quarters of the free disk, so that top-level block
/// sets `max_file_store` to the same value. A running broker takes that one only on a restart, and none starts when it
/// is below the account's.
pub const MAX_FILE: &str = "4T";

/// The most the [`ACCOUNT`]'s memory-backed streams may hold together (512 MB).
pub const MAX_MEM: &str = "512M";

/// The `nats-server` release every Orbit broker runs. `dev/fanout/orbit-runtime-refresh` (the fleet runtime's
/// `bin/nats-server`) and CI's live NATS tests install this same release; a test here keeps them in step.
pub const NATS_SERVER_VERSION: &str = "2.15.2";

/// SHA-256 of the release's `nats-server-v{version}-linux-amd64.tar.gz`, as its `SHA256SUMS` lists it.
pub const NATS_SERVER_LINUX_AMD64_SHA256: &str =
    "67cb8e10bc6f0c4b47f75a728529a20953dbae2a4f9a4a52ae8517d65ae303ff";

/// SHA-256 of the `nats-server` executable inside that archive, which a running broker's process is compared with.
pub const NATS_SERVER_LINUX_AMD64_EXECUTABLE_SHA256: &str =
    "33f3fe3fed80b2b229bd9fe4b735257ad8583cd2349452a0c74f3d768b593e66";

/// Secret text, such as a private key PEM. `Debug` prints `[REDACTED]`, and the memory is cleared on drop. It
/// serializes as the plain string, so it belongs only inside a sealed order.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Secret(Zeroizing<String>);

impl Secret {
    pub fn new(value: impl Into<String>) -> Self {
        Self(Zeroizing::new(value.into()))
    }

    /// The secret text. Never log it.
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl From<Zeroizing<String>> for Secret {
    fn from(value: Zeroizing<String>) -> Self {
        Self(value)
    }
}

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("[REDACTED]")
    }
}

/// The public nkeys the broker's authorization names. All come from `ORBIT_NATS_SEED` on the Hub.
///
/// The Hub's own users ([`Self::users`]) are the only ones the broker admits directly. It has two during a rotation:
/// both stay allowlisted from before the Hub connects with the new one until it can no longer need the old one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Authorization {
    /// The auth callout's issuer (an account public key, `A…`).
    pub issuer: String,
    /// The Hub's user (a user public key, `U…`): `orbit-nats-user:gateway` before its rotation, and
    /// `orbit-nats-user:hub` from the moment the rotation begins. Every order names it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hub: Option<String>,
    /// The Hub's former user `orbit-nats-user:gateway`, only while a rotation admits it beside [`Self::hub`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gateway: Option<String>,
}

impl Authorization {
    /// The Hub's allowlisted users, the new one first. A usable authorization has at least one.
    #[must_use]
    pub fn users(&self) -> Vec<&str> {
        [&self.hub, &self.gateway]
            .into_iter()
            .flatten()
            .map(String::as_str)
            .collect()
    }
}

/// The broker's WebSocket listener and its Fleet Root CA leaf.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Websocket {
    pub listen: SocketAddr,
    /// The leaf certificate (PEM), issued for the realtime URL's host.
    pub certificate: String,
    /// The leaf's private key (PKCS #8 PEM).
    pub key: Secret,
}

/// The `nats-server` binary the broker host installs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerBinary {
    pub version: String,
    /// The release archive to download.
    pub url: String,
    /// SHA-256 of the archive at `url`; the host refuses any other.
    pub sha256: String,
}

impl ServerBinary {
    /// The pinned release ([`NATS_SERVER_VERSION`]) for Linux x86_64.
    pub fn pinned() -> Self {
        let version = NATS_SERVER_VERSION;
        Self {
            version: version.to_owned(),
            url: format!(
                "https://github.com/nats-io/nats-server/releases/download/v{version}/nats-server-v{version}-linux-amd64.tar.gz"
            ),
            sha256: NATS_SERVER_LINUX_AMD64_SHA256.to_owned(),
        }
    }
}

/// Everything a broker host needs to run the fleet's broker, as the Hub sends it in the `nats` member of a sealed
/// `role.add` or `node.converge` order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrokerConfig {
    /// The client listener, which the Gateway and the agents connect to.
    pub listen: SocketAddr,
    /// The JetStream store directory.
    pub store_dir: String,
    pub authorization: Authorization,
    /// Present when the fleet has a realtime URL (`ORBIT_REALTIME_URL`).
    pub websocket: Option<Websocket>,
    pub server: ServerBinary,
}

impl BrokerConfig {
    /// The whole `nats.conf`. `pem_path` is the one file the host writes the WebSocket leaf's certificate and key to.
    pub fn render(&self, pem_path: &str) -> String {
        let listen = quote(&self.listen.to_string());
        let store_dir = quote(&self.store_dir);
        let head = format!(
            "listen: {listen}\njetstream {{\n  store_dir: {store_dir}\n  max_file_store: {MAX_FILE}\n}}\n"
        );
        let body = match &self.websocket {
            Some(ws) => with_websocket(&self.authorization, &ws.listen.to_string(), pem_path),
            None => authorization(&self.authorization),
        };
        head + &body
    }
}

fn quote(value: &str) -> String {
    serde_json::to_string(value).expect("a string serializes")
}

/// The authorization part of `nats.conf`: public keys only. `nats-server` refuses to reload a config whose
/// `auth_users` changed, so a running broker takes another set of users only on a restart.
pub fn authorization(keys: &Authorization) -> String {
    let issuer = &keys.issuer;
    let auth_users = keys.users().join(", ");
    let users = keys
        .users()
        .iter()
        .map(|user| format!("{{ nkey: {user}, allowed_connection_types: [ STANDARD ] }}"))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "# Orbit NATS authorization, from `orbit-gateway nats-config`. Public keys only; the seed\n\
         # stays in the Gateway's environment (ORBIT_NATS_SEED).\n\
         ping_interval: 20s\n\
         ping_max: 2\n\
         system_account: SYS\n\
         accounts {{\n\
           SYS {{ exports: [\n\
             {{ service: \"{SERVER_REQUEST}.*.CONNZ\", accounts: [{ACCOUNT}] }}\n\
             {{ service: \"{SERVER_REQUEST}.*.KICK\", accounts: [{ACCOUNT}] }}\n\
             {{ service: \"{ACCOUNT_CONNZ}\", accounts: [{ACCOUNT}] }}\n\
             {{ stream: \"{CONNECT_ADVISORY}\", accounts: [{ACCOUNT}] }}\n\
             {{ stream: \"{DISCONNECT_ADVISORY}\", accounts: [{ACCOUNT}] }}\n\
           ] }}\n\
           {ACCOUNT} {{ jetstream: {{ max_file: {MAX_FILE}, max_mem: {MAX_MEM} }}, users: [ {users} ]\n\
             imports: [\n\
               {{ service: {{ account: SYS, subject: \"{SERVER_REQUEST}.*.CONNZ\" }} }}\n\
               {{ service: {{ account: SYS, subject: \"{SERVER_REQUEST}.*.KICK\" }} }}\n\
               {{ service: {{ account: SYS, subject: \"{ACCOUNT_CONNZ}\" }} }}\n\
               {{ stream: {{ account: SYS, subject: \"{CONNECT_ADVISORY}\" }} }}\n\
               {{ stream: {{ account: SYS, subject: \"{DISCONNECT_ADVISORY}\" }} }}\n\
             ]\n\
           }}\n\
         }}\n\
         # The Gateway admits node nkeys and short-lived realtime WebSocket grants.\n\
         authorization {{ auth_callout {{ issuer: {issuer}, account: {ACCOUNT}, auth_users: [ {auth_users} ] }} }}\n"
    )
}

/// [`authorization`] followed by the WebSocket listener on `listen`. Both TLS paths name the one PEM at `pem_path`,
/// so the certificate and key are replaced together.
pub fn with_websocket(keys: &Authorization, listen: &str, pem_path: &str) -> String {
    let (pem, listen) = (quote(pem_path), quote(listen));
    format!(
        "{}\n# NATS WebSockets under the Orbit Fleet Root CA.\n\
         websocket {{\n  listen: {listen}\n  tls {{ cert_file: {pem}, key_file: {pem} }}\n}}\n",
        authorization(keys),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &str = "-----BEGIN PRIVATE KEY-----\nMC4CAQAwBQYDK2VwBCIEIJ+secretbytes\n-----END PRIVATE KEY-----\n";
    const SEED: &str = "SUAMLK2ZNL35WSMW37E7UD4VZ7ELPKW7DHC3BWBSD2GCZ7IUQQXZIORRBU";

    fn keys() -> Authorization {
        Authorization {
            issuer: "AISSUER".into(),
            hub: Some("UGATEWAY".into()),
            gateway: None,
        }
    }

    fn config(websocket: bool) -> BrokerConfig {
        BrokerConfig {
            listen: "10.44.0.9:4222".parse().unwrap(),
            store_dir: STORE_DIR.into(),
            authorization: keys(),
            websocket: websocket.then(|| Websocket {
                listen: "10.44.0.9:4223".parse().unwrap(),
                certificate: "-----BEGIN CERTIFICATE-----\nPUBLIC\n-----END CERTIFICATE-----\n"
                    .into(),
                key: Secret::new(KEY),
            }),
            server: ServerBinary::pinned(),
        }
    }

    #[test]
    fn secret_debug_never_shows_key_or_seed_text() {
        for secret in [Secret::new(KEY), Secret::new(SEED)] {
            assert_eq!(format!("{secret:?}"), "[REDACTED]");
            assert_eq!(format!("{secret:#?}"), "[REDACTED]");
        }
        let config = config(true);
        for debug in [format!("{config:?}"), format!("{config:#?}")] {
            assert!(debug.contains("[REDACTED]"), "{debug}");
            assert!(!debug.contains("PRIVATE KEY"), "{debug}");
            assert!(!debug.contains("secretbytes"), "{debug}");
        }
        let debug = format!("{:?}", Secret::new(SEED));
        assert!(!debug.contains(SEED) && !debug.contains("SUA"), "{debug}");
    }

    #[test]
    fn secret_serializes_for_the_sealed_order_and_round_trips() {
        let config = config(true);
        let json = serde_json::to_value(&config).unwrap();
        assert_eq!(json["websocket"]["key"], KEY);
        assert_eq!(
            serde_json::from_value::<BrokerConfig>(json).unwrap(),
            config
        );
    }

    #[test]
    fn renders_authorization_with_public_keys_only() {
        let text = authorization(&keys());
        assert!(text.contains("ping_interval: 20s\nping_max: 2\n"));
        assert!(text.contains(
            "authorization { auth_callout { issuer: AISSUER, account: ORBIT, auth_users: [ UGATEWAY ] } }\n"
        ));
        assert!(text.contains("{ nkey: UGATEWAY, allowed_connection_types: [ STANDARD ] }"));
        assert!(text.contains("{ service: \"$SYS.REQ.SERVER.*.KICK\", accounts: [ORBIT] }"));
        assert!(text.contains("{ service: \"$SYS.REQ.ACCOUNT.ORBIT.CONNZ\", accounts: [ORBIT] }"));
        assert!(text.contains("{ stream: \"$SYS.ACCOUNT.ORBIT.CONNECT\", accounts: [ORBIT] }"));
        assert!(text.contains("{ stream: \"$SYS.ACCOUNT.ORBIT.DISCONNECT\", accounts: [ORBIT] }"));
    }

    #[test]
    fn a_rotation_allowlists_both_hub_users_and_then_only_the_new_one() {
        let mut keys = keys();
        assert_eq!(
            serde_json::to_value(&keys).unwrap(),
            serde_json::json!({"issuer": "AISSUER", "hub": "UGATEWAY"}),
            "before a rotation the Hub's one user is `hub`"
        );
        keys.gateway = keys.hub.replace("UHUB".into());
        let both = authorization(&keys);
        assert!(both.contains("auth_users: [ UHUB, UGATEWAY ] }"), "{both}");
        for user in ["UHUB", "UGATEWAY"] {
            let user = format!("{{ nkey: {user}, allowed_connection_types: [ STANDARD ] }}");
            assert!(both.contains(&user), "{both}");
        }
        keys.gateway = None;
        let hub = authorization(&keys);
        assert!(hub.contains("auth_users: [ UHUB ] }"), "{hub}");
        assert!(!hub.contains("UGATEWAY"), "{hub}");
    }

    #[test]
    fn renders_a_whole_broker_config_without_key_material() {
        let plain = config(false).render("/etc/nats/ws.pem");
        assert!(plain.starts_with(
            "listen: \"10.44.0.9:4222\"\njetstream {\n  store_dir: \"/var/lib/nats\"\n  max_file_store: 4T\n}\n# Orbit NATS"
        ));
        assert!(!plain.contains("websocket"));
        let wss = config(true).render("/etc/nats/ws.pem");
        assert!(wss.ends_with(
            "websocket {\n  listen: \"10.44.0.9:4223\"\n  tls { cert_file: \"/etc/nats/ws.pem\", key_file: \"/etc/nats/ws.pem\" }\n}\n"
        ));
        assert!(!wss.contains("BEGIN"));
    }

    #[test]
    fn caps_the_account_and_never_adds_a_second_top_level_jetstream_block() {
        let top_level = |text: &str| {
            text.lines()
                .filter(|line| line.starts_with("jetstream"))
                .count()
        };
        let cap = "ORBIT { jetstream: { max_file: 4T, max_mem: 512M }, users: [";
        // What a broker includes beside its own `jetstream { store_dir }`.
        for included in [
            authorization(&keys()),
            with_websocket(&keys(), "10.44.0.9:4223", "/etc/nats/ws.pem"),
        ] {
            assert_eq!(included.matches(cap).count(), 1, "{included}");
            assert!(included.contains("ping_interval: 20s\nping_max: 2\n"));
            assert_eq!(top_level(&included), 0, "{included}");
        }
        for websocket in [false, true] {
            let whole = config(websocket).render("/etc/nats/ws.pem");
            assert_eq!(whole.matches(cap).count(), 1, "{whole}");
            assert_eq!(top_level(&whole), 1, "{whole}");
        }
    }

    /// The inner fleets' brokers run on a config their scripts write, beside the authorization the Hub renders.
    #[test]
    fn inner_fleet_brokers_set_the_same_store_limit() {
        let limit = format!("max_file_store: {MAX_FILE}");
        for script in [
            include_str!("../../../dev/fanout/inner-setup.sh"),
            include_str!("../../../dev/fanout/fanout-common.sh"),
            include_str!("../../../dev/fanout/orbit-runtime-refresh"),
        ] {
            assert!(script.contains(&limit));
        }
    }

    #[test]
    fn nats_server_pin_matches_the_fleet_runtime_and_ci() {
        let pinned = ServerBinary::pinned();
        assert!(
            pinned
                .url
                .ends_with("/v2.15.2/nats-server-v2.15.2-linux-amd64.tar.gz")
        );
        let refresh = include_str!("../../../dev/fanout/orbit-runtime-refresh");
        assert!(
            refresh
                .lines()
                .any(|line| line == format!("NATS_VERSION={NATS_SERVER_VERSION}")),
            "orbit-runtime-refresh pins another nats-server"
        );
        let ci = include_str!("../../../.github/workflows/ci.yml");
        let archive = format!("nats-server-v{NATS_SERVER_VERSION}-linux-amd64");
        assert!(
            ci.contains(&format!("archive={archive}")),
            "CI installs another nats-server"
        );
        assert!(
            ci.contains(&format!(
                "{NATS_SERVER_LINUX_AMD64_SHA256}  $archive.tar.gz"
            )),
            "CI verifies another nats-server SHA-256"
        );
    }
}
