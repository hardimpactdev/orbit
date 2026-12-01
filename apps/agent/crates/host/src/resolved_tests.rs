//! `resolved.link.ensure` against a fake `resolvectl`. This VM may not have the binary, so the fake stands in for it on
//! `PATH` the way the host tests answer commands: it records every argv and keeps one setting per link.

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::Path;

use serde_json::{json, Value};

use super::*;

struct Setting {
    servers: Vec<String>,
    domains: Vec<String>,
    default_route: bool,
}

struct Fake {
    root: tempfile::TempDir,
    links: RefCell<BTreeMap<String, Setting>>,
    ran: RefCell<Vec<Vec<String>>>,
    /// A change verb that fails, such as `domain`.
    fail: RefCell<Option<&'static str>>,
    /// A read prints every link, plus a `Global:` line for `dns`, so the parser must select the named one.
    show_all: Cell<bool>,
    /// The next change stores a different server list, so the read-back differs.
    spoil: Cell<bool>,
}

impl Fake {
    fn new() -> Self {
        Self {
            root: tempfile::tempdir().expect("a scratch root"),
            links: RefCell::default(),
            ran: RefCell::default(),
            fail: RefCell::default(),
            show_all: Cell::default(),
            spoil: Cell::default(),
        }
    }

    fn insert(&self, name: &str, setting: Setting) {
        self.links.borrow_mut().insert(name.to_owned(), setting);
    }

    fn held(&self, name: &str) -> (Vec<String>, Vec<String>, bool) {
        let links = self.links.borrow();
        let setting = links.get(name).expect("the link");
        (
            setting.servers.clone(),
            setting.domains.clone(),
            setting.default_route,
        )
    }

    fn sets(&self) -> Vec<Vec<String>> {
        self.ran
            .borrow()
            .iter()
            .filter(|argv| argv.len() > 3)
            .cloned()
            .collect()
    }

    fn render(&self, verb: &str, asked: &str) -> String {
        let links = self.links.borrow();
        let shown: Vec<(&str, &Setting)> = if self.show_all.get() {
            links
                .iter()
                .map(|(name, setting)| (name.as_str(), setting))
                .collect()
        } else {
            links
                .get(asked)
                .map(|setting| vec![(asked, setting)])
                .unwrap_or_default()
        };
        let mut out = String::new();
        if self.show_all.get() && verb == "dns" {
            out.push_str("Global: 9.9.9.9\n");
        }
        for (offset, (name, setting)) in shown.into_iter().enumerate() {
            let values = match verb {
                "dns" => setting.servers.join(" "),
                "domain" => setting.domains.join(" "),
                "default-route" => String::from(if setting.default_route { "yes" } else { "no" }),
                _ => String::new(),
            };
            let _ = writeln!(out, "Link {} ({name}): {values}", offset + 2);
        }
        out
    }

    fn write(&self, argv: &[String]) -> Result<String, String> {
        let [program, verb, link, rest @ ..] = argv else {
            return Err(format!("not a resolvectl argv: {argv:?}"));
        };
        if program != "resolvectl" || !matches!(verb.as_str(), "dns" | "domain" | "default-route") {
            return Err(format!("not a fixed resolvectl command: {argv:?}"));
        }
        if rest.is_empty() {
            return Err(format!("a change names no value: {argv:?}"));
        }
        let mut links = self.links.borrow_mut();
        let Some(setting) = links.get_mut(link.as_str()) else {
            return Err(format!("no link {link}"));
        };
        match verb.as_str() {
            "dns" => setting.servers = cleared(rest),
            "domain" => setting.domains = cleared(rest),
            "default-route" => {
                setting.default_route = match rest {
                    [value] if value == "yes" => true,
                    [value] if value == "no" => false,
                    _ => return Err(format!("default-route takes yes or no: {argv:?}")),
                };
            }
            _ => return Err(format!("not a fixed verb: {verb}")),
        }
        if self.spoil.replace(false) {
            setting.servers = vec!["9.9.9.9".to_owned()];
        }
        Ok(String::new())
    }
}

fn cleared(rest: &[String]) -> Vec<String> {
    if rest.len() == 1 && rest[0].is_empty() {
        Vec::new()
    } else {
        rest.to_vec()
    }
}

fn setting(servers: &[&str], domains: &[&str], route: &str) -> Setting {
    Setting {
        servers: servers.iter().copied().map(str::to_owned).collect(),
        domains: domains.iter().copied().map(str::to_owned).collect(),
        default_route: route == "yes",
    }
}

fn order(link: &str, servers: &[&str], domains: &[&str], route: &str) -> Value {
    json!({"link": link, "servers": servers, "domains": domains, "default_route": route == "yes"})
}

fn assert_named(fake: &Fake, link: &str, other: &str) {
    for argv in fake.ran.borrow().iter() {
        assert_eq!(
            argv.first().map(String::as_str),
            Some("resolvectl"),
            "{argv:?}"
        );
        assert!(
            matches!(
                argv.get(1).map(String::as_str),
                Some("dns" | "domain" | "default-route")
            ),
            "{argv:?}"
        );
        assert_eq!(argv.get(2).map(String::as_str), Some(link), "{argv:?}");
        assert!(!argv.iter().any(|arg| arg == other), "{argv:?}");
    }
}

impl System for Fake {
    fn root(&self) -> &Path {
        self.root.path()
    }

    fn run(&self, seconds: u32, argv: &[String]) -> Result<String, String> {
        self.ran.borrow_mut().push(argv.to_vec());
        if seconds != 10 {
            return Err(format!("time limit {seconds}"));
        }
        let [program, verb, link] = argv else {
            return Err(format!("not a resolvectl read: {argv:?}"));
        };
        if program != "resolvectl" || !matches!(verb.as_str(), "dns" | "domain" | "default-route") {
            return Err(format!("not a fixed resolvectl command: {argv:?}"));
        }
        Ok(self.render(verb, link))
    }

    fn status(&self, _seconds: u32, argv: &[String]) -> Result<(Option<i32>, Vec<u8>), String> {
        Err(format!("no status command: {argv:?}"))
    }

    fn change(&self, seconds: u32, argv: &[String]) -> Result<String, String> {
        self.ran.borrow_mut().push(argv.to_vec());
        if seconds != 10 {
            return Err(format!("time limit {seconds}"));
        }
        if self.fail.borrow().as_deref() == argv.get(1).map(String::as_str) {
            return Err("scripted failure".to_owned());
        }
        self.write(argv)
    }

    fn run_clean(&self, _limit: std::time::Duration, argv: &[String]) -> Result<String, String> {
        Err(format!("no clean run: {argv:?}"))
    }

    fn blob(&self, sha256: &str) -> Result<Vec<u8>, String> {
        Err(format!("no blob {sha256}"))
    }
}

#[test]
fn link_ensure_converges_the_servers_domains_and_flag() {
    let fake = Fake::new();
    fake.insert("eth0", setting(&["8.8.8.8"], &["~public.example"], "yes"));
    fake.insert("wg0", setting(&["1.1.1.1"], &["~old.example"], "yes"));
    let input = order("wg0", &["10.44.0.1", "10.44.0.2"], &["~.", "~a.test"], "no");
    assert_eq!(link_ensure(&fake, &input).expect("converged"), 3);
    assert_eq!(
        fake.sets(),
        vec![
            strings(&["resolvectl", "dns", "wg0", "10.44.0.1", "10.44.0.2"]),
            strings(&["resolvectl", "domain", "wg0", "~.", "~a.test"]),
            strings(&["resolvectl", "default-route", "wg0", "no"]),
        ]
    );
    assert_eq!(
        fake.held("wg0"),
        (
            vec!["10.44.0.1".to_owned(), "10.44.0.2".to_owned()],
            vec!["~.".to_owned(), "~a.test".to_owned()],
            false
        )
    );
    assert_eq!(
        fake.held("eth0"),
        (
            vec!["8.8.8.8".to_owned()],
            vec!["~public.example".to_owned()],
            true
        )
    );
    assert_named(&fake, "wg0", "eth0");
}

#[test]
fn link_ensure_repeats_with_zero_changes() {
    let fake = Fake::new();
    fake.insert("wg0", setting(&["1.1.1.1"], &["~old.example"], "yes"));
    let input = order("wg0", &["10.44.0.1"], &["~a.test"], "no");
    assert_eq!(link_ensure(&fake, &input).expect("converged"), 3);
    fake.ran.borrow_mut().clear();
    assert_eq!(link_ensure(&fake, &input).expect("repeat"), 0);
    assert!(
        fake.sets().is_empty(),
        "a repeat changes nothing: {:?}",
        fake.ran.borrow()
    );
    let ran = fake.ran.borrow();
    let verbs: Vec<&str> = ran.iter().map(|argv| argv[1].as_str()).collect();
    assert_eq!(
        verbs,
        [
            "dns",
            "domain",
            "default-route",
            "dns",
            "domain",
            "default-route"
        ]
    );
}

#[test]
fn link_ensure_treats_another_spelling_of_an_address_as_unchanged() {
    let fake = Fake::new();
    fake.insert("wg0", setting(&["2001:db8::1"], &["~a.test"], "no"));
    assert_eq!(
        link_ensure(&fake, &order("wg0", &["2001:0db8::1"], &["~a.test"], "no"))
            .expect("same address"),
        0
    );
    assert!(fake.sets().is_empty(), "the same address is not set again");
}

#[test]
fn link_ensure_selects_dns_for_the_named_link_only() {
    let fake = Fake::new();
    // `eth0` is first and already holds the desired domains and flag, with different servers. Taking its line would set
    // DNS and leave the domains and the flag. `Global:` is a third trap for the server list.
    fake.show_all.set(true);
    fake.insert("eth0", setting(&["8.8.8.8"], &["~kept.example"], "no"));
    fake.insert("wg0", setting(&["10.44.0.1"], &["~old.example"], "yes"));
    let input = order("wg0", &["10.44.0.1"], &["~kept.example"], "no");
    assert_eq!(link_ensure(&fake, &input).expect("selected"), 2);
    assert_eq!(
        fake.sets(),
        vec![
            strings(&["resolvectl", "domain", "wg0", "~kept.example"]),
            strings(&["resolvectl", "default-route", "wg0", "no"])
        ]
    );
    assert_eq!(
        fake.held("eth0"),
        (
            vec!["8.8.8.8".to_owned()],
            vec!["~kept.example".to_owned()],
            false
        )
    );
    assert_eq!(fake.held("wg0").0, vec!["10.44.0.1".to_owned()]);
    assert_named(&fake, "wg0", "eth0");
}

#[test]
fn a_failed_resolvectl_leaves_the_recorded_argv_without_a_second_link() {
    let fake = Fake::new();
    fake.fail.replace(Some("domain"));
    fake.insert("eth0", setting(&["8.8.8.8"], &["~public.example"], "yes"));
    fake.insert("wg0", setting(&["1.1.1.1"], &["~old.example"], "yes"));
    let input = order("wg0", &["10.44.0.1"], &["~kept.example"], "no");
    assert_eq!(
        link_ensure(&fake, &input).expect_err("failed").code,
        "resolved.ensure_failed"
    );
    assert_eq!(
        fake.sets(),
        vec![
            strings(&["resolvectl", "dns", "wg0", "10.44.0.1"]),
            strings(&["resolvectl", "domain", "wg0", "~kept.example"])
        ]
    );
    assert_eq!(
        fake.held("wg0"),
        (
            vec!["10.44.0.1".to_owned()],
            vec!["~old.example".to_owned()],
            true
        )
    );
    assert_eq!(
        fake.held("eth0"),
        (
            vec!["8.8.8.8".to_owned()],
            vec!["~public.example".to_owned()],
            true
        )
    );
    assert_named(&fake, "wg0", "eth0");
}

#[test]
fn link_ensure_clears_an_empty_server_list_with_one_empty_argument() {
    let fake = Fake::new();
    fake.insert("eth0", setting(&["8.8.8.8"], &["~public.example"], "yes"));
    fake.insert("wg0", setting(&["10.44.0.1"], &["~a.test"], "no"));
    assert_eq!(
        link_ensure(&fake, &order("wg0", &[], &["~a.test"], "no")).expect("cleared"),
        1
    );
    assert_eq!(
        fake.sets(),
        vec![strings(&["resolvectl", "dns", "wg0", ""])]
    );
    assert_eq!(fake.held("wg0").0, Vec::<String>::new());
    assert_eq!(fake.held("eth0").0, vec!["8.8.8.8".to_owned()]);
    assert_named(&fake, "wg0", "eth0");
}

#[test]
fn link_ensure_refuses_a_read_back_that_differs() {
    let fake = Fake::new();
    fake.spoil.set(true);
    fake.insert("eth0", setting(&["8.8.8.8"], &["~public.example"], "yes"));
    fake.insert("wg0", setting(&["1.1.1.1"], &["~a.test"], "no"));
    assert_eq!(
        link_ensure(&fake, &order("wg0", &["10.44.0.1"], &["~a.test"], "no"))
            .expect_err("read-back")
            .code,
        "resolved.not_converged"
    );
    assert_eq!(fake.held("eth0").0, vec!["8.8.8.8".to_owned()]);
    assert_named(&fake, "wg0", "eth0");
}

#[test]
fn link_ensure_refuses_a_bad_input_before_any_command() {
    let fake = Fake::new();
    fake.insert("eth0", setting(&["8.8.8.8"], &["~public.example"], "yes"));
    let servers = [
        "10.0.0.1", "10.0.0.2", "10.0.0.3", "10.0.0.4", "10.0.0.5", "10.0.0.6", "10.0.0.7",
        "10.0.0.8", "10.0.0.9",
    ];
    for input in [
        json!(["wg0"]),
        json!({"link": "wg0", "servers": ["10.0.0.1"], "domains": ["~a.test"], "default_route": false, "shell": "resolvectl dns eth0 9.9.9.9"}),
        json!({"link": "-wg0", "servers": ["10.0.0.1"], "domains": ["~a.test"], "default_route": false}),
        json!({"link": "2", "servers": ["10.0.0.1"], "domains": ["~a.test"], "default_route": false}),
        json!({"link": "wg0", "servers": ["10.0.0.1;resolvectl"], "domains": ["~a.test"], "default_route": false}),
        json!({"link": "wg0", "servers": ["10.0.0.1", "10.0.0.1"], "domains": ["~a.test"], "default_route": false}),
        json!({"link": "wg0", "servers": servers, "domains": ["~a.test"], "default_route": false}),
        json!({"link": "wg0", "servers": ["10.0.0.1"], "domains": ["a.test"], "default_route": false}),
        json!({"link": "wg0", "servers": ["10.0.0.1"], "domains": ["~a.test", "~a.test"], "default_route": false}),
        json!({"link": "wg0 eth0", "servers": ["10.0.0.1"], "domains": ["~a.test"], "default_route": false}),
    ] {
        assert_eq!(
            link_ensure(&fake, &input).expect_err("refused").code,
            "host.input_invalid",
            "{input}"
        );
    }
    assert!(fake.ran.borrow().is_empty(), "a refused input runs nothing");
    assert_eq!(fake.held("eth0").0, vec!["8.8.8.8".to_owned()]);
}
