//! Tests for `node.setup`, ported from `apps/agent/src/commands/node_bootstrap/tests.rs`
//! (`feat/gateway-rust-migration`) plus Omega's prefix, `StrictModes`, and parameter validation.

use std::{
    cell::RefCell,
    fs,
    os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt, symlink},
    path::{Path, PathBuf},
    rc::Rc,
    time::Duration,
};

use serde_json::json;

use super::{
    BASE_PACKAGES, CommandOutput, DEFAULT_RELEASES, DnsPolicy, Files, Host, Input, Invocation,
    SetupConfig, SetupError, account, fleet_root_ca, packages, run_setup, sshd,
};

const FLEET_ROOT: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../gateway-core/src/pki_fixtures/throwaway-root.crt"
));
const REFRESH_TRUST: &str = "/usr/sbin/update-ca-certificates";

#[derive(Default)]
struct State {
    events: Vec<Vec<String>>,
    home: PathBuf,
    uid: u32,
    gid: u32,
    shell: String,
    exists: bool,
    sudo: bool,
    healthy: bool,
    dns: String,
    domain: String,
    uris: String,
    fail: String,
    interface: String,
    certificate: PathBuf,
    bundle: PathBuf,
}

#[derive(Clone)]
struct FakeHost(Rc<RefCell<State>>);

impl Host for FakeHost {
    fn execute(&mut self, call: &Invocation) -> Result<CommandOutput, String> {
        let mut s = self.0.borrow_mut();
        s.events.push(call.argv.clone());
        let a: Vec<&str> = call.argv.iter().map(String::as_str).collect();
        let mut code = 0;
        let mut stdout = String::new();
        match a[0] {
            "/usr/bin/getent" if a[1] == "passwd" => {
                if s.exists {
                    stdout = format!(
                        "{}:x:{}:{}::{}:{}\n",
                        a[2],
                        s.uid,
                        s.gid,
                        s.home.display(),
                        s.shell
                    );
                } else {
                    code = 2;
                }
            }
            "/usr/bin/getent" => {
                code = i32::from((!s.healthy && !s.dns.is_empty()) || s.fail == "underlay");
            }
            "/usr/bin/apt-get" if a[1] == "--print-uris" => {
                stdout = s.uris.clone();
                if s.fail == "sources" {
                    code = 1;
                }
            }
            "/usr/bin/apt-get" if a.last() == Some(&"update") => {
                code = i32::from((!s.healthy && !s.dns.is_empty()) || s.fail == "update");
            }
            "/usr/bin/apt-get" => {
                if s.fail == "install" {
                    code = 1;
                }
                if s.fail == "timeout" {
                    code = 124;
                }
            }
            "/usr/bin/resolvectl" => {
                let property = a[1];
                assert_eq!(a[2], s.interface);
                if a.len() == 3 {
                    stdout = format!(
                        "Link 5 ({}): {}\n",
                        s.interface,
                        if property == "dns" { &s.dns } else { &s.domain }
                    );
                } else {
                    let action = if a[3].is_empty() { "clear" } else { "restore" };
                    if s.fail == format!("{action}-{property}") {
                        code = 1;
                    } else if property == "dns" {
                        s.dns = a[3].into();
                    } else {
                        s.domain = a[3].into();
                    }
                }
            }
            REFRESH_TRUST => {
                if s.fail == "trust" {
                    code = 1;
                } else {
                    fs::create_dir_all(s.bundle.parent().unwrap()).unwrap();
                    fs::copy(&s.certificate, &s.bundle).unwrap();
                }
            }
            "/usr/sbin/useradd" => {
                if s.fail == "useradd" {
                    code = 1;
                } else {
                    s.exists = true;
                    fs::create_dir_all(&s.home).unwrap();
                    fs::set_permissions(&s.home, fs::Permissions::from_mode(0o755)).unwrap();
                }
            }
            "/usr/bin/sudo" => {
                code = i32::from(!s.sudo);
            }
            "/usr/sbin/visudo" => {
                assert!(
                    fs::read_to_string(a[2])
                        .unwrap()
                        .ends_with(" ALL=(ALL) NOPASSWD: ALL\n")
                );
                if s.fail == "visudo" {
                    code = 1;
                }
            }
            _ => panic!("unexpected command {a:?}"),
        }
        Ok(CommandOutput {
            code,
            stdout,
            stderr: String::new(),
        })
    }
}

struct NoopSshd;

impl sshd::Sshd for NoopSshd {
    fn test(&self) -> Result<(), String> {
        Ok(())
    }

    fn effective(&self, user: &str) -> Result<String, String> {
        Ok(format!(
            "user {user}\npermitrootlogin no\npubkeyauthentication yes\nauthenticationmethods any\n"
        ))
    }

    fn reload(&self) -> Result<(), String> {
        Ok(())
    }
}

fn fixture(prefix: &str) -> (tempfile::TempDir, Files, FakeHost, SetupConfig, Input) {
    let dir = tempfile::tempdir().unwrap();
    let uid = unsafe { libc::geteuid() };
    let gid = unsafe { libc::getegid() };
    let files = Files {
        root: dir.path().to_path_buf(),
        uid,
        gid,
    };
    for path in ["/etc/wireguard", "/etc/sudoers.d", "/run/lock", "/var/lib"] {
        fs::create_dir_all(files.path(path)).unwrap();
    }
    fs::write(
        files.path("/etc/os-release"),
        "ID=ubuntu\nVERSION_CODENAME=resolute\n",
    )
    .unwrap();
    let marker = files.path(&format!("/etc/wireguard/{prefix}.dns-link"));
    files
        .publish(
            &marker,
            format!("{prefix}\n10.44.0.1\n.\n").as_bytes(),
            0o600,
            uid,
            gid,
        )
        .unwrap();
    let host = FakeHost(Rc::new(RefCell::new(State {
        home: files.path("/home/orbit"),
        uid,
        gid,
        shell: "/bin/bash".into(),
        dns: "10.44.0.1".into(),
        domain: "~.".into(),
        uris: "'https://archive.example.test/path' metadata 0\n".into(),
        interface: prefix.into(),
        certificate: files.path(&format!(
            "/usr/local/share/ca-certificates/{prefix}-fleet-root.crt"
        )),
        bundle: files.path("/etc/ssl/certs/ca-certificates.crt"),
        ..Default::default()
    })));
    let cfg = SetupConfig {
        prefix: prefix.into(),
        wireguard_interface: prefix.into(),
        state_dir: files.path("/var/lib/agent"),
        roles_lock: None,
        sshd_owner: sshd::Owner {
            uid,
            gid,
            mode: 0o644,
        },
        peer_lock_wait: Duration::from_millis(50),
    };
    let input = Input::from_params(&json!({
        "login_user": "orbit",
        "public_key": "ssh-ed25519 GATEWAY",
        "harden_ssh": false,
    }))
    .unwrap();
    (dir, files, host, cfg, input)
}

fn apply(
    files: &Files,
    host: &mut FakeHost,
    cfg: &SetupConfig,
    input: &Input,
) -> Result<serde_json::Value, SetupError> {
    let mut recovery = host.clone();
    run_setup(files, host, &mut recovery, &NoopSshd, cfg, input)
}

fn mutations(s: &State) -> Vec<&Vec<String>> {
    s.events
        .iter()
        .filter(|a| a[0] != "/usr/bin/getent" && !(a[0] == "/usr/bin/resolvectl" && a.len() == 3))
        .collect()
}

#[test]
fn setup_installs_the_fleet_root_after_packages_and_refreshes_only_when_needed() {
    let (_dir, files, mut host, cfg, _) = fixture("orbit-test");
    let input = |pem| {
        Input::from_params(&json!({
            "login_user": "orbit",
            "public_key": "ssh-ed25519 GATEWAY",
            "harden_ssh": false,
            "fleet_root_ca": pem,
        }))
        .unwrap()
    };
    let (path, bundle) = {
        let state = host.0.borrow();
        (state.certificate.clone(), state.bundle.clone())
    };
    let refreshes = |host: &FakeHost| {
        host.0
            .borrow()
            .events
            .iter()
            .filter(|args| args[0] == REFRESH_TRUST)
            .cloned()
            .collect::<Vec<_>>()
    };

    assert_eq!(
        fleet_root_ca::observed_sha256(&files, &cfg.prefix),
        "missing"
    );
    assert!(apply(&files, &mut host, &cfg, &input(FLEET_ROOT)).is_ok());
    let metadata = fs::symlink_metadata(&path).unwrap();
    assert_eq!(metadata.mode() & 0o7777, 0o644);
    assert_eq!((metadata.uid(), metadata.gid()), (files.uid, files.gid));
    assert_eq!(fs::read_to_string(&path).unwrap(), FLEET_ROOT);
    assert_eq!(
        fleet_root_ca::observed_sha256(&files, &cfg.prefix),
        orbit_proto::pki::sha256_hex(FLEET_ROOT.as_bytes())
    );
    let events = host.0.borrow().events.clone();
    let installed = events
        .iter()
        .position(|a| a[0] == "/usr/bin/apt-get" && a.iter().any(|arg| arg == "install"))
        .unwrap();
    let refreshed = events.iter().position(|a| a[0] == REFRESH_TRUST).unwrap();
    assert!(installed < refreshed, "{events:?}");

    apply(&files, &mut host, &cfg, &input(FLEET_ROOT)).unwrap();
    assert_eq!(refreshes(&host), [[REFRESH_TRUST]]);
    assert_eq!(fs::metadata(&path).unwrap().ino(), metadata.ino());

    fs::remove_file(&bundle).unwrap();
    apply(&files, &mut host, &cfg, &input(FLEET_ROOT)).unwrap();
    assert_eq!(refreshes(&host), [[REFRESH_TRUST], [REFRESH_TRUST]]);
    assert_eq!(fs::metadata(&path).unwrap().ino(), metadata.ino());

    let changed = format!("{FLEET_ROOT}\n");
    host.0.borrow_mut().fail = "trust".into();
    assert!(apply(&files, &mut host, &cfg, &input(&changed)).is_err());
    assert_eq!(fs::read_to_string(&path).unwrap(), FLEET_ROOT);
    host.0.borrow_mut().fail.clear();
    apply(&files, &mut host, &cfg, &input(&changed)).unwrap();
    assert_eq!(fs::read_to_string(&path).unwrap(), changed);
    assert_eq!(
        refreshes(&host).last().unwrap(),
        &[REFRESH_TRUST, "--fresh"]
    );
}

#[test]
fn setup_refuses_invalid_fleet_roots_and_symlinks_before_package_changes() {
    let (dir, files, mut host, cfg, _) = fixture("orbit");
    let params = |pem| {
        json!({
            "login_user": "orbit",
            "public_key": "ssh-ed25519 GATEWAY",
            "harden_ssh": false,
            "fleet_root_ca": pem,
        })
    };
    let too_large = format!("{}{}", FLEET_ROOT, " ".repeat(16384));
    let nul = format!("{FLEET_ROOT}\0");
    for invalid in [
        "",
        "-----BEGIN CERTIFICATE-----\nYWJj\n-----END CERTIFICATE-----",
        &nul,
        &too_large,
    ] {
        assert!(
            Input::from_params(&params(invalid))
                .unwrap_err()
                .contains("fleet_root_ca")
        );
    }
    let mut omitted = params(FLEET_ROOT);
    omitted["fleet_root_ca"] = serde_json::Value::Null;
    assert!(
        Input::from_params(&omitted)
            .unwrap()
            .fleet_root_ca
            .is_none()
    );
    let input = Input::from_params(&params(FLEET_ROOT)).unwrap();
    let path = host.0.borrow().certificate.clone();
    let trust_dir = path.parent().unwrap();
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o755)
        .create(trust_dir.parent().unwrap())
        .unwrap();

    let other_dir = dir.path().join("elsewhere");
    fs::create_dir(&other_dir).unwrap();
    symlink(&other_dir, trust_dir).unwrap();
    assert!(matches!(
        apply(&files, &mut host, &cfg, &input),
        Err(SetupError::Unsafe { path }) if path == trust_dir.to_string_lossy()
    ));
    assert_eq!(fs::read_dir(&other_dir).unwrap().count(), 0);

    fs::remove_file(trust_dir).unwrap();
    fs::DirBuilder::new().mode(0o755).create(trust_dir).unwrap();
    let other_file = other_dir.join("some.crt");
    fs::write(&other_file, b"keep").unwrap();
    symlink(&other_file, &path).unwrap();
    assert!(matches!(
        apply(&files, &mut host, &cfg, &input),
        Err(SetupError::Unsafe { path: rejected }) if rejected == path.to_string_lossy()
    ));
    assert_eq!(fs::read(other_file).unwrap(), b"keep");
    assert_eq!(
        fleet_root_ca::observed_sha256(&files, &cfg.prefix),
        "missing"
    );
    assert!(mutations(&host.0.borrow()).is_empty());
}

#[test]
fn converge_installs_the_fleet_root_on_a_node_with_no_roles() {
    let (_dir, files, mut host, cfg, _) = fixture("orbit-ci");
    let mut ctx = crate::executor::tests::ctx();
    ctx.roles.state = cfg.state_dir.to_str().unwrap().into();
    ctx.roles.prefix = cfg.prefix;
    let out = crate::executor::converge::converge_with(
        &ctx,
        &json!({"roles": [], "fleet_root_ca": FLEET_ROOT}),
        || Ok(()),
        |ca, prefix| ca.install(&files, &mut host, prefix),
        |_, _| Ok(()),
    )
    .unwrap();
    assert_eq!(out["roles"], json!({}));
    assert_eq!(
        fleet_root_ca::observed_sha256(&files, &ctx.roles.prefix),
        orbit_proto::pki::sha256_hex(FLEET_ROOT.as_bytes())
    );
    let events = &host.0.borrow().events;
    assert_eq!(events.as_slice(), [[REFRESH_TRUST]]);
}

#[test]
fn defaults_include_all_orbit_base_packages_and_resolute_release() {
    let input = Input::from_params(&json!({
        "login_user": "orbit",
        "public_key": "ssh-ed25519 GATEWAY",
        "harden_ssh": true,
    }))
    .unwrap();
    assert_eq!(input.releases, DEFAULT_RELEASES);
    assert_eq!(input.packages, BASE_PACKAGES);
    assert_eq!(input.dns_policy, DnsPolicy::Managed);
    for pkg in [
        "ca-certificates",
        "curl",
        "gnupg",
        "libnss-resolve",
        "openssh-client",
        "sudo",
    ] {
        assert!(input.packages.iter().any(|p| p == pkg), "missing {pkg}");
    }
    assert!(
        !input.packages.iter().any(|p| p.starts_with("wireguard")),
        "the agent drives the kernel's WireGuard itself"
    );
    assert!(
        !input.packages.iter().any(|p| p == "ufw"),
        "pure Orbit nodes must not install ufw"
    );
}

#[test]
fn restores_owned_dns_before_account_creation_and_repeats_without_duplicate_keys() {
    let (_d, files, mut host, cfg, input) = fixture("orbit-omega");
    let out = apply(&files, &mut host, &cfg, &input).unwrap();
    assert_eq!(out["os"], json!({"id": "ubuntu", "codename": "resolute"}));
    assert_eq!(out["dns_suspended"], true);
    assert_eq!(out["packages"], json!(BASE_PACKAGES));

    let home = host.0.borrow().home.clone();
    for dir in [".ssh", ".orbit"] {
        assert_eq!(fs::metadata(home.join(dir)).unwrap().mode() & 0o777, 0o700);
    }
    let keys = home.join(".ssh/authorized_keys");
    assert_eq!(fs::read_to_string(&keys).unwrap(), "ssh-ed25519 GATEWAY\n");
    assert_eq!(fs::metadata(&keys).unwrap().mode() & 0o777, 0o600);
    let sudoers = files.path("/etc/sudoers.d/orbit-omega-orbit");
    assert_eq!(
        fs::read_to_string(&sudoers).unwrap(),
        "orbit ALL=(ALL) NOPASSWD: ALL\n"
    );
    assert_eq!(fs::metadata(&sudoers).unwrap().mode() & 0o777, 0o440);
    {
        let s = host.0.borrow();
        let install = s
            .events
            .iter()
            .find(|a| a[0] == "/usr/bin/apt-get" && a.iter().any(|x| x == "install"))
            .unwrap();
        assert!(
            install.iter().any(|x| x == "--no-upgrade"),
            "apt-get install must pass --no-upgrade so held packages stay untouched: {install:?}"
        );
        for pkg in BASE_PACKAGES {
            assert!(
                install.iter().any(|x| x == pkg),
                "apt-get install missed {pkg}"
            );
        }
        let create = s
            .events
            .iter()
            .position(|a| a[0] == "/usr/sbin/useradd")
            .unwrap();
        assert_eq!(
            s.events[create - 1],
            ["/usr/bin/resolvectl", "domain", "orbit-omega", "~."]
        );
        assert_eq!((&*s.dns, &*s.domain), ("10.44.0.1", "~."));
    }

    // Repeat: no duplicate key, no useradd, no visudo.
    host.0.borrow_mut().sudo = true;
    host.0.borrow_mut().events.clear();
    apply(&files, &mut host, &cfg, &input).unwrap();
    assert_eq!(fs::read_to_string(keys).unwrap(), "ssh-ed25519 GATEWAY\n");
    assert!(
        !host
            .0
            .borrow()
            .events
            .iter()
            .any(|a| ["/usr/sbin/useradd", "/usr/sbin/visudo"].contains(&a[0].as_str()))
    );
}

#[test]
fn healthy_apt_bypasses_local_dns_and_source_transport_diagnosis() {
    let (_d, files, mut host, cfg, mut input) = fixture("orbit");
    host.0.borrow_mut().healthy = true;
    host.0.borrow_mut().uris = "'mirror+https://example/path' 0".into();
    input.dns_policy = DnsPolicy::Preserve;
    fs::remove_file(files.path("/etc/wireguard/orbit.dns-link")).unwrap();
    let out = apply(&files, &mut host, &cfg, &input).unwrap();
    assert_eq!(out["dns_suspended"], false);
    assert!(
        !host
            .0
            .borrow()
            .events
            .iter()
            .any(|a| a[0] == "/usr/bin/resolvectl" || a[1] == "ahosts" || a[1] == "--print-uris")
    );
}

#[test]
fn validates_request_and_os_without_remote_effects_or_executing_release_content() {
    for release in [
        "ID=debian\nVERSION_CODENAME=resolute",
        "ID=ubuntu\nVERSION_CODENAME=unsupported",
        "ID=ubuntu\nID=ubuntu\nVERSION_CODENAME=resolute",
        "ID=ubuntu\nVERSION_CODENAME=$(touch injected)",
        "VERSION_CODENAME=resolute",
        "ID=ubuntu\nVERSION_CODENAME='resolute",
        "",
    ] {
        let (_d, files, mut host, cfg, input) = fixture("orbit");
        fs::write(files.path("/etc/os-release"), release).unwrap();
        let err = apply(&files, &mut host, &cfg, &input).unwrap_err();
        assert!(matches!(err, SetupError::Unsupported { .. }), "{release:?}");
        assert!(
            err.to_string()
                .starts_with("node.bootstrap_os_unsupported:"),
            "{err}"
        );
        assert!(host.0.borrow().events.is_empty());
    }

    for bad in [
        json!({"login_user": "orbit", "public_key": "ssh-ed25519 AAAA\n", "harden_ssh": true}),
        json!({"login_user": "orbit", "public_key": format!("ssh-ed25519 {}", "A".repeat(16385)), "harden_ssh": true}),
        json!({"login_user": "orbit", "public_key": "ssh-ed25519 AAAA", "harden_ssh": true, "packages": []}),
        json!({"login_user": "orbit", "public_key": "ssh-ed25519 AAAA", "harden_ssh": true, "packages": ["--allow-unauthenticated"]}),
        json!({"login_user": "orbit", "public_key": "ssh-ed25519 AAAA", "harden_ssh": true, "releases": []}),
        json!({"login_user": "orbit", "public_key": "ssh-ed25519 AAAA", "harden_ssh": true, "releases": ["../bad"]}),
        json!({"login_user": "orbit", "public_key": "ssh-ed25519 AAAA", "harden_ssh": true, "dns_policy": "other"}),
    ] {
        let err = Input::from_params(&bad).unwrap_err();
        assert!(err.starts_with("node.bootstrap_invalid:"), "{bad}: {err}");
    }
}

#[test]
fn refuses_unowned_or_changed_dns_before_resolver_writes() {
    for case in [
        "missing",
        "link",
        "dir-link",
        "mode",
        "owner",
        "other-link",
        "split",
        "injection",
        "extra",
        "server",
        "servers",
        "domains",
        "preserve",
    ] {
        let (_d, files, mut host, cfg, mut input) = fixture("orbit");
        let marker = files.path("/etc/wireguard/orbit.dns-link");
        match case {
            "missing" => fs::remove_file(&marker).unwrap(),
            "link" => {
                fs::rename(&marker, marker.with_extension("save")).unwrap();
                symlink(marker.with_extension("save"), &marker).unwrap();
            }
            "dir-link" => {
                fs::rename(files.path("/etc/wireguard"), files.path("/etc/real")).unwrap();
                symlink("real", files.path("/etc/wireguard")).unwrap();
            }
            "mode" => fs::set_permissions(&marker, fs::Permissions::from_mode(0o666)).unwrap(),
            "owner" => {
                let different = Files {
                    root: files.root.clone(),
                    uid: files.uid + 1,
                    gid: files.gid,
                };
                assert!(matches!(
                    apply(&different, &mut host, &cfg, &input),
                    Err(SetupError::Dns { .. })
                ));
                continue;
            }
            "other-link" => fs::write(&marker, "eth0\n10.44.0.1\n.\n").unwrap(),
            "split" => fs::write(&marker, "orbit\n10.44.0.1\norbit\ntest\n").unwrap(),
            "injection" => fs::write(&marker, "orbit\n$(touch injected)\n.\n").unwrap(),
            "extra" => fs::write(&marker, "orbit\n10.44.0.1\n.\nextra\n").unwrap(),
            "server" => host.0.borrow_mut().dns = "192.0.2.1".into(),
            "servers" => host.0.borrow_mut().dns = "10.44.0.1 192.0.2.1".into(),
            "domains" => host.0.borrow_mut().domain = "~. extra".into(),
            "preserve" => input.dns_policy = DnsPolicy::Preserve,
            _ => unreachable!(),
        }
        let err = apply(&files, &mut host, &cfg, &input).unwrap_err();
        assert!(matches!(err, SetupError::Dns { .. }), "{case}: {err}");
        let s = host.0.borrow();
        assert!(!s.exists, "{case}");
        assert!(
            !s.events
                .iter()
                .any(|a| a[0] == "/usr/bin/resolvectl" && a.len() == 4),
            "{case}"
        );
    }
}

#[test]
fn restores_both_properties_on_each_failure_and_never_creates_the_account() {
    for failure in [
        "clear-dns",
        "clear-domain",
        "underlay",
        "update",
        "install",
        "timeout",
        "restore-dns",
        "restore-domain",
    ] {
        let (_d, files, mut host, cfg, input) = fixture("orbit");
        host.0.borrow_mut().fail = failure.into();
        let error = apply(&files, &mut host, &cfg, &input).unwrap_err();
        if failure.starts_with("restore") {
            assert_eq!(error, SetupError::Recovery, "{failure}");
        }
        let s = host.0.borrow();
        assert!(!s.exists, "{failure}");
        let tail = &s.events[s.events.len() - 2..];
        assert_eq!(
            tail[0],
            ["/usr/bin/resolvectl", "dns", "orbit", "10.44.0.1"]
        );
        assert_eq!(tail[1], ["/usr/bin/resolvectl", "domain", "orbit", "~."]);
        if !failure.starts_with("restore") {
            assert_eq!((&*s.dns, &*s.domain), ("10.44.0.1", "~."));
        }
    }
}

#[test]
fn parses_source_hosts_and_rejects_unknown_transports_and_injection() {
    assert_eq!(
        packages::source_hosts(
            "'https://user:secret@archive.example.test:443/p' 0\n\
             'http://[2001:db8::1]/p' 0\n\
             'file:/local' 0\n\
             'copy:/local' 0\n\
             'cdrom:test' 0\n\
             'http://archive.example.test/other' 0"
        )
        .unwrap(),
        ["archive.example.test", "2001:db8::1"]
    );
    for source in [
        "'mirror+https://archive.example.test/p' 0",
        "'https://$(touch injected)/p' 0",
    ] {
        let (_d, files, mut host, cfg, input) = fixture("orbit");
        host.0.borrow_mut().uris = source.into();
        assert!(matches!(
            apply(&files, &mut host, &cfg, &input),
            Err(SetupError::Dns { .. })
        ));
        assert!(
            !host
                .0
                .borrow()
                .events
                .iter()
                .any(|a| a[0] == "/usr/bin/resolvectl")
        );
    }
    let (_d, files, mut host, cfg, input) = fixture("orbit");
    host.0.borrow_mut().fail = "sources".into();
    assert!(matches!(
        apply(&files, &mut host, &cfg, &input),
        Err(SetupError::Failed { ref stage, .. }) if stage == "package-sources"
    ));
}

#[test]
fn preserves_existing_directory_modes_and_keys_and_refuses_linked_paths_before_packages() {
    for bad in [
        "",
        ".ssh",
        ".orbit",
        ".ssh/authorized_keys",
        "sudoers-dir",
        "sudoers-rule",
    ] {
        let (_d, files, mut host, cfg, input) = fixture("orbit");
        let home = host.0.borrow().home.clone();
        fs::create_dir_all(home.join(".ssh")).unwrap();
        fs::create_dir_all(home.join(".orbit")).unwrap();
        host.0.borrow_mut().exists = true;
        match bad {
            "sudoers-dir" => {
                fs::remove_dir_all(files.path("/etc/sudoers.d")).unwrap();
                symlink(files.path("/etc"), files.path("/etc/sudoers.d")).unwrap();
            }
            "sudoers-rule" => {
                symlink(
                    files.path("/etc/os-release"),
                    files.path("/etc/sudoers.d/orbit-orbit"),
                )
                .unwrap();
            }
            _ => {
                let path = if bad.is_empty() {
                    home.clone()
                } else {
                    home.join(bad)
                };
                if path.is_dir() {
                    fs::remove_dir_all(&path).unwrap();
                }
                symlink(files.path("/etc"), path).unwrap();
            }
        }
        let err = apply(&files, &mut host, &cfg, &input).unwrap_err();
        assert!(matches!(err, SetupError::Unsafe { .. }), "{bad}: {err}");
        assert!(mutations(&host.0.borrow()).is_empty(), "{bad}");
    }

    let (_d, files, mut host, cfg, input) = fixture("orbit");
    let home = host.0.borrow().home.clone();
    fs::create_dir_all(home.join(".ssh")).unwrap();
    fs::create_dir_all(home.join(".orbit")).unwrap();
    for p in [&home, &home.join(".ssh"), &home.join(".orbit")] {
        fs::set_permissions(p, fs::Permissions::from_mode(0o751)).unwrap();
    }
    fs::write(home.join(".ssh/authorized_keys"), "unrelated key").unwrap();
    host.0.borrow_mut().exists = true;
    apply(&files, &mut host, &cfg, &input).unwrap();
    for p in [&home, &home.join(".ssh"), &home.join(".orbit")] {
        assert_eq!(fs::metadata(p).unwrap().mode() & 0o777, 0o751);
    }
    assert_eq!(
        fs::read_to_string(home.join(".ssh/authorized_keys")).unwrap(),
        "unrelated key\nssh-ed25519 GATEWAY\n"
    );
}

#[test]
fn validates_sudo_before_publishing_access_and_reports_account_creation_failure() {
    for failure in ["useradd", "visudo"] {
        let (_d, files, mut host, cfg, input) = fixture("orbit");
        host.0.borrow_mut().fail = failure.into();
        assert!(matches!(
            apply(&files, &mut host, &cfg, &input),
            Err(SetupError::Failed { .. })
        ));
        assert!(!host.0.borrow().home.join(".ssh/authorized_keys").exists());
        assert!(!files.path("/etc/sudoers.d/orbit-orbit").exists());
    }
}

#[test]
fn peer_lock_blocks_before_package_changes() {
    let (_d, files, mut host, mut cfg, input) = fixture("orbit");
    cfg.peer_lock_wait = Duration::ZERO;
    let lock_path = files.path("/run/lock/orbit-wireguard.lock");
    let lock_str = lock_path.to_string_lossy();
    let _held =
        orbit_host::lock_exclusive(&orbit_host::NodeSystem::new(), &lock_str, Duration::ZERO)
            .unwrap();
    let err = apply(&files, &mut host, &cfg, &input).unwrap_err();
    assert!(matches!(err, SetupError::Failed { ref stage, .. } if stage == "peer-lock"));
    assert!(mutations(&host.0.borrow()).is_empty());
}

#[test]
fn holds_the_actual_peer_lock_through_both_restoration_calls() {
    struct Recovery {
        fake: FakeHost,
        lock_path: PathBuf,
        calls: usize,
    }
    impl Host for Recovery {
        fn execute(&mut self, call: &Invocation) -> Result<CommandOutput, String> {
            let lock_str = self.lock_path.to_string_lossy();
            let busy = orbit_host::lock_exclusive(
                &orbit_host::NodeSystem::new(),
                &lock_str,
                Duration::ZERO,
            );
            assert_eq!(busy.map(drop).map_err(|f| f.code), Err("host.lock_busy"));
            self.calls += 1;
            self.fake.execute(call)
        }
    }
    let (_d, files, mut host, cfg, input) = fixture("orbit");
    let lock_path = files.path("/run/lock/orbit-wireguard.lock");
    let mut recovery = Recovery {
        fake: host.clone(),
        lock_path: lock_path.clone(),
        calls: 0,
    };
    run_setup(&files, &mut host, &mut recovery, &NoopSshd, &cfg, &input).unwrap();
    assert_eq!(recovery.calls, 2);
    // Explicit unlock on FileLock drop releases the lock immediately.
    let lock_str = lock_path.to_string_lossy();
    assert!(
        orbit_host::lock_exclusive(&orbit_host::NodeSystem::new(), &lock_str, Duration::ZERO)
            .is_ok()
    );
}

#[test]
fn checks_strict_modes_login_shell_and_key_with_options() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    fs::create_dir_all(home.join(".ssh")).unwrap();
    let keys = home.join(".ssh/authorized_keys");
    fs::write(
        &keys,
        "ssh-ed25519 OTHER x\nfrom=\"10.0.0.1\" ssh-ed25519 GW gw\n",
    )
    .unwrap();
    for (path, mode) in [(&home, 0o755), (&home.join(".ssh"), 0o700), (&keys, 0o600)] {
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }
    let acct = account::Account {
        name: "orbit".into(),
        uid: unsafe { libc::geteuid() },
        gid: unsafe { libc::getegid() },
        home: home.clone(),
        shell: "/bin/bash".into(),
    };
    let gw = account::key_fields("ssh-ed25519 GW").unwrap();
    account::check_key_login(&acct, &gw).unwrap();

    let missing = account::key_fields("ssh-ed25519 NOPE").unwrap();
    assert!(
        account::check_key_login(&acct, &missing)
            .unwrap_err()
            .to_string()
            .contains("does not hold")
    );

    fs::set_permissions(&keys, fs::Permissions::from_mode(0o666)).unwrap();
    assert!(
        account::check_key_login(&acct, &gw)
            .unwrap_err()
            .to_string()
            .contains("not be writable")
    );

    let locked = account::Account {
        shell: "/usr/sbin/nologin".into(),
        ..acct
    };
    assert!(
        account::check_key_login(&locked, &gw)
            .unwrap_err()
            .to_string()
            .contains("no login shell")
    );
}

#[test]
fn refuses_uid_zero_and_unsafe_homes() {
    for (uid, home) in [
        (0, PathBuf::from("/home/orbit")),
        (1001, PathBuf::from("/")),
        (1001, PathBuf::from("home/orbit")),
        (1001, PathBuf::from("")),
    ] {
        let (_d, files, mut host, cfg, input) = fixture("orbit");
        {
            let mut s = host.0.borrow_mut();
            s.exists = true;
            s.uid = uid;
            s.home = home.clone();
        }
        let err = apply(&files, &mut host, &cfg, &input).unwrap_err();
        assert!(
            matches!(err, SetupError::Failed { ref stage, .. } if stage == "account"),
            "uid={uid} home={home:?}: {err}"
        );
        assert!(mutations(&host.0.borrow()).is_empty());
    }
}

#[test]
fn parses_passwd_and_validates_key_fields() {
    let a = account::Account::parse("orbit:x:1001:1001::/home/orbit:/bin/bash\n").unwrap();
    assert_eq!(
        (a.uid, a.gid, a.home.as_path(), a.shell.as_str()),
        (1001, 1001, Path::new("/home/orbit"), "/bin/bash")
    );
    assert!(account::Account::parse("bad").is_none());
    assert_eq!(
        account::key_fields("ssh-ed25519 AAAA c"),
        Some(("ssh-ed25519".into(), "AAAA".into()))
    );
    assert_eq!(account::key_fields("AAAA"), None);
}
