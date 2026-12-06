use std::cell::RefCell;
use std::collections::HashMap;
use std::fs;
use std::io::Write as _;
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde_json::json;

use crate::{ensure_csr, Account, System};

/// A scratch root, recorded commands, and the current user standing in for root and `caddy`.
struct Fake {
    root: tempfile::TempDir,
    commands: RefCell<Vec<Vec<String>>>,
    blobs: HashMap<String, Vec<u8>>,
}

impl Fake {
    fn new() -> Self {
        Self { root: tempfile::tempdir().expect("scratch root"), commands: RefCell::default(), blobs: HashMap::new() }
    }

    /// The current user and group: what a file the tests make gets.
    fn me() -> (u32, u32) {
        let own = tempfile::NamedTempFile::new().expect("own file");
        let own = fs::metadata(own.path()).expect("own file metadata");
        (own.uid(), own.gid())
    }

    fn key(&self) -> PathBuf {
        self.path(&format!("{DIRECTORY}/key.pem"))
    }

    fn place(&self, content: &[u8]) -> PathBuf {
        let key = self.key();
        fs::create_dir_all(key.parent().expect("parent")).expect("parents");
        fs::write(&key, content).expect("write");
        key
    }
}

impl System for Fake {
    fn root(&self) -> &Path {
        self.root.path()
    }

    /// The primitive starts no process; any command it runs is recorded and fails.
    fn run(&self, _seconds: u32, argv: &[String]) -> Result<String, String> {
        self.commands.borrow_mut().push(argv.to_vec());
        Err("no process may run".to_owned())
    }

    /// Every account is the current user.
    fn account(&self, _name: &str) -> Result<Account, String> {
        let (uid, gid) = Self::me();
        Ok(Account { uid, gid, home: "/home/orbit".to_owned() })
    }

    fn group(&self, _name: &str) -> Result<u32, String> {
        Ok(Self::me().1)
    }

    fn lchown(&self, _path: &Path, _uid: u32, _gid: Option<u32>) -> Result<(), String> {
        Ok(())
    }

    fn blob(&self, sha256: &str) -> Result<Vec<u8>, String> {
        self.blobs.get(sha256).cloned().ok_or_else(|| "missing".to_owned())
    }
}

const DIRECTORY: &str = "/etc/caddy/orbit-certificates/app-instance-7/versions/0123456789abcdef";

/// Keys the old openssl path made or could have found: `openssl genpkey` (PKCS #8 PEM, what Nodes hold today), the same key
/// as traditional PKCS #1 PEM and as PKCS #8 DER, an EC key, and an encrypted key.
const GENPKEY: &[u8] = include_bytes!("../tests/fixtures/genpkey.pem");
const PKCS1: &[u8] = include_bytes!("../tests/fixtures/pkcs1.pem");
const PKCS8_DER: &[u8] = include_bytes!("../tests/fixtures/pkcs8.der");
const EC: &[u8] = include_bytes!("../tests/fixtures/ec.pem");
const ENCRYPTED: &[u8] = include_bytes!("../tests/fixtures/encrypted.pem");

/// The input the Gateway sends: folder, owner, modes and subject are all its own.
fn csr_input(directory: &str, domain: &str) -> serde_json::Value {
    json!({"directory": directory, "key": format!("{directory}/key.pem"), "user": "root", "group": "caddy", "directory_mode": "0750", "key_mode": "0640", "subject": "/CN=Orbit", "domain": domain})
}

/// `openssl <args>` with `input` on stdin: the tool the Gateway's signer inspects requests with.
fn openssl(args: &[&str], input: &[u8]) -> String {
    let mut child = Command::new("openssl").args(args).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().expect("openssl runs");
    child.stdin.take().expect("stdin").write_all(input).expect("stdin");
    let output = child.wait_with_output().expect("openssl ends");
    assert!(output.status.success(), "openssl {args:?}: {}", String::from_utf8_lossy(&output.stderr));
    format!("{}{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr))
}

/// The public key's modulus, from a request or a key file.
fn modulus_of_request(request: &str) -> String {
    openssl(&["req", "-noout", "-modulus"], request.as_bytes())
}

fn modulus_of_key(key: &Path) -> String {
    let form = if fs::read(key).expect("key").starts_with(b"-----") { "PEM" } else { "DER" };
    openssl(&["rsa", "-noout", "-modulus", "-inform", form, "-in", key.to_str().expect("utf-8")], b"")
}

/// What `GatewayLeafCertificateSigner::sign` checks: a PEM request that verifies, an RSA 2048 key, CN=Orbit and exactly one
/// subject name, `DNS:<domain>`, signed with SHA-256.
fn assert_signable(request: &str, domain: &str) {
    assert!(request.starts_with("-----BEGIN CERTIFICATE REQUEST-----\n"), "{request}");
    let text = openssl(&["req", "-noout", "-text", "-verify"], request.as_bytes());
    assert!(text.contains("verify OK"), "{text}");
    assert!(text.contains("Subject: CN=Orbit\n") || text.contains("Subject: CN = Orbit\n"), "{text}");
    assert!(text.contains("Public-Key: (2048 bit)") && text.contains("rsaEncryption"), "{text}");
    assert!(text.contains("Signature Algorithm: sha256WithRSAEncryption"), "{text}");
    assert_eq!(text.matches("X509v3 Subject Alternative Name:").count(), 1, "{text}");
    let san = text.split("X509v3 Subject Alternative Name:").nth(1).expect("SAN").lines().map(str::trim).find(|line| !line.is_empty() && !line.starts_with("critical")).expect("SAN line");
    assert_eq!(san, format!("DNS:{domain}"));
}

#[test]
fn a_new_key_and_its_request_pass_the_gateway_signers_checks() {
    let fake = Fake::new();
    let request = ensure_csr(&fake, &csr_input(DIRECTORY, "shop.orbit")).expect("a request");

    assert_signable(&request, "shop.orbit");
    let key = fake.key();
    assert!(fs::read_to_string(&key).expect("key").starts_with("-----BEGIN PRIVATE KEY-----\n"), "PKCS #8 PEM, as genpkey wrote");
    assert_eq!(modulus_of_request(&request), modulus_of_key(&key), "the request is for the key on disk");
    assert_eq!(fs::metadata(&key).expect("key").permissions().mode() & 0o7777, 0o640);
    assert_eq!(fs::metadata(fake.path(DIRECTORY)).expect("folder").permissions().mode() & 0o7777, 0o750);
    assert!(fs::read_dir(fake.path(DIRECTORY)).expect("folder").all(|entry| !entry.expect("entry").file_name().to_string_lossy().contains("partial")));
    assert!(fake.commands.borrow().is_empty(), "no process runs");
}

#[test]
fn a_wildcard_domain_is_the_one_subject_name() {
    let fake = Fake::new();
    let request = ensure_csr(&fake, &csr_input(DIRECTORY, "*.shop.orbit")).expect("a request");
    assert_signable(&request, "*.shop.orbit");
}

#[test]
fn a_csr_takes_its_folder_owner_modes_and_subject_from_the_input() {
    let fake = Fake::new();
    let directory = "/srv/elsewhere/leaf";
    fs::create_dir_all(fake.path(directory)).expect("folder");
    fs::set_permissions(fake.path(directory), fs::Permissions::from_mode(0o755)).expect("mode");
    let mut input = csr_input(directory, "shop.test");
    input["user"] = json!("keeper");
    input["group"] = json!("readers");
    input["directory_mode"] = json!("0700");
    input["key_mode"] = json!("0600");
    input["subject"] = json!("/O=Orbit Fleet/CN=Someone Else");

    let request = ensure_csr(&fake, &input).expect("a request");

    assert_eq!(fs::metadata(fake.path(directory)).expect("folder").permissions().mode() & 0o7777, 0o700, "an existing folder's mode is put right");
    assert_eq!(fs::metadata(fake.path(&format!("{directory}/key.pem"))).expect("key").permissions().mode() & 0o7777, 0o600);
    let text = openssl(&["req", "-noout", "-subject", "-nameopt", "RFC2253"], request.as_bytes());
    assert_eq!(text.trim(), "subject=CN=Someone Else,O=Orbit Fleet");
}

#[test]
fn a_csr_makes_the_key_once_and_reuses_it() {
    let fake = Fake::new();
    let input = csr_input(DIRECTORY, "shop.orbit");

    let first = ensure_csr(&fake, &input).expect("first request");
    let key = fs::read(fake.key()).expect("key");
    let second = ensure_csr(&fake, &input).expect("repeat");

    assert_eq!(fs::read(fake.key()).expect("key"), key, "a repeat keeps the key a signed certificate may already match");
    assert_eq!(modulus_of_request(&first), modulus_of_request(&second));
    assert_signable(&second, "shop.orbit");
}

#[test]
fn a_csr_keeps_every_rsa_key_the_old_path_made_or_read() {
    // genpkey's PKCS #8 PEM (every Node's key today), PKCS #1 PEM, PKCS #8 DER, and a PEM with a certificate before the key.
    let mixed = [b"-----BEGIN CERTIFICATE-----\nTEVBRg==\n-----END CERTIFICATE-----\n".as_slice(), GENPKEY].concat();
    for held in [GENPKEY, PKCS1, PKCS8_DER, mixed.as_slice()] {
        let fake = Fake::new();
        let key = fake.place(held);
        fs::set_permissions(&key, fs::Permissions::from_mode(0o644)).expect("mode");

        let request = ensure_csr(&fake, &csr_input(DIRECTORY, "shop.orbit")).expect("a request for the key in place");

        assert_eq!(fs::read(&key).expect("key"), held, "the bytes stay");
        assert_eq!(fs::metadata(&key).expect("key").permissions().mode() & 0o7777, 0o640, "the mode is put right on the key in place");
        assert_signable(&request, "shop.orbit");
        let fixture = tempfile::NamedTempFile::new().expect("fixture");
        fs::write(fixture.path(), GENPKEY).expect("fixture");
        assert_eq!(modulus_of_request(&request), modulus_of_key(fixture.path()), "the request is for the key in place");
    }
}

#[test]
fn a_file_without_a_usable_rsa_key_fails_and_is_never_replaced() {
    let held: [&[u8]; 6] = [b"", b"BROKEN", ENCRYPTED, EC, b"-----BEGIN CERTIFICATE-----\nT05MWQ==\n-----END CERTIFICATE-----\n", &[0x30, 0x82, 0x04, 0xbd, 0x02, 0x01, 0x00]];
    for held in held {
        let fake = Fake::new();
        let key = fake.place(held);
        let failure = ensure_csr(&fake, &csr_input(DIRECTORY, "shop.orbit")).expect_err("no usable key");
        assert_eq!(failure.code, "app-dev.certificate_request_failed");
        assert_eq!(fs::read(&key).expect("key"), held, "the file stays as it was");
        assert_eq!(fs::read_dir(fake.path(DIRECTORY)).expect("folder").count(), 1, "nothing else is written");
    }
}

#[test]
fn a_csr_never_writes_its_key_through_a_link() {
    let fake = Fake::new();
    fs::create_dir_all(fake.path(DIRECTORY)).expect("folder");
    let elsewhere = fake.path("/victim");
    fs::write(&elsewhere, "VICTIM").expect("victim");
    std::os::unix::fs::symlink(&elsewhere, fake.key()).expect("link");

    assert_eq!(ensure_csr(&fake, &csr_input(DIRECTORY, "shop.orbit")).expect_err("a link").code, "app-dev.certificate_request_failed");
    assert_eq!(fs::read_to_string(&elsewhere).expect("victim"), "VICTIM");
}

#[test]
fn a_csr_never_uses_a_link_as_its_folder() {
    let fake = Fake::new();
    let elsewhere = fake.path("/elsewhere");
    fs::create_dir_all(&elsewhere).expect("elsewhere");
    fs::set_permissions(&elsewhere, fs::Permissions::from_mode(0o755)).expect("mode");
    fs::create_dir_all(fake.path(DIRECTORY).parent().expect("parent")).expect("parent");
    std::os::unix::fs::symlink(&elsewhere, fake.path(DIRECTORY)).expect("link");

    assert_eq!(ensure_csr(&fake, &csr_input(DIRECTORY, "shop.orbit")).expect_err("a link").code, "app-dev.certificate_request_failed");
    assert_eq!(fs::read_dir(&elsewhere).expect("elsewhere").count(), 0, "no key lands behind the link");
    assert_eq!(fs::metadata(&elsewhere).expect("elsewhere").permissions().mode() & 0o7777, 0o755, "its mode stays");
}

#[test]
fn a_csr_refuses_a_folder_domain_or_subject_outside_its_shape() {
    let fake = Fake::new();
    let with = |key: &str, value: serde_json::Value| {
        let mut input = csr_input(DIRECTORY, "shop.orbit");
        input[key] = value;
        input
    };
    for input in [
        csr_input("/etc/../passwd", "shop.orbit"),
        csr_input(DIRECTORY, "shop.orbit -addext x"),
        with("extra", json!(true)),
        with("subject", json!("/CN=Orbit -x\n")),
        with("subject", json!("/emailAddress=x")),
        with("subject", json!("/C=USA")),
        with("key_mode", json!("0640 -R")),
        with("user", json!("root;x")),
    ] {
        assert_eq!(ensure_csr(&fake, &input).expect_err("refused").code, "route.input_invalid", "{input}");
    }
    assert!(!fake.path("/etc").exists(), "nothing is made for a refused input");
}
