//! `resolved.link.ensure` against a fake `resolvectl`. This VM may not have the binary, so the fake stands in for it on
//! `PATH` the way the host tests answer commands: it records every argv and keeps one setting per link.

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::Path;

use serde_json::{json, Value};

use super::*;

enum DefaultRoute {
    /// Explicitly configured via `resolvectl default-route` (or fixed in a test fixture).
    Fixed(bool),
    /// Unset (`-1` in systemd-resolved): derived from the link's routing domains until set explicitly.
    Derived,
}

impl DefaultRoute {
    fn effective(&self, domains: &[String]) -> bool {
        match self {
            Self::Fixed(value) => *value,
            Self::Derived => domains.is_empty() || domains.iter().any(|domain| domain == "~."),
        }
    }
}

struct Setting {
    servers: Vec<String>,
    domains: Vec<String>,
    default_route: DefaultRoute,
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
    /// Wrap `resolvectl` output onto indented continuation lines at this column width, matching piped stdout.
    wrap_at: Cell<Option<usize>>,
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
            wrap_at: Cell::default(),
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
            setting.default_route.effective(&setting.domains),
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
            let global = if self.wrap_at.get().is_some() {
                strings(&[
                    "9.9.9.9",
                    "149.112.112.112",
                    "2620:fe::fe",
                    "2620:fe::9",
                    "1.1.1.1",
                    "1.0.0.1",
                    "8.8.8.8",
                    "8.8.4.4",
                ])
            } else {
                strings(&["9.9.9.9"])
            };
            write_wrapped(&mut out, "Global:", &global, self.wrap_at.get());
        }
        for (offset, (name, setting)) in shown.into_iter().enumerate() {
            let items = match verb {
                "dns" => setting.servers.clone(),
                "domain" => setting.domains.clone(),
                "default-route" => vec![String::from(
                    if setting.default_route.effective(&setting.domains) {
                        "yes"
                    } else {
                        "no"
                    },
                )],
                _ => Vec::new(),
            };
            let prefix = format!("Link {} ({name}):", offset + 2);
            write_wrapped(&mut out, &prefix, &items, self.wrap_at.get());
        }
        out
    }

    fn write(&self, argv: &[String]) -> Result<String, String> {
        if let [program, verb, link] = argv {
            if program == "resolvectl" && verb == "revert" {
                self.links.borrow_mut().remove(link.as_str());
                return Ok(String::new());
            }
        }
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
                    [value] if value == "yes" => DefaultRoute::Fixed(true),
                    [value] if value == "no" => DefaultRoute::Fixed(false),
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

fn write_wrapped(out: &mut String, prefix: &str, items: &[String], wrap_at: Option<usize>) {
    let Some(width) = wrap_at else {
        let _ = writeln!(out, "{prefix} {}", items.join(" "));
        return;
    };
    let indent = prefix.len() + 1;
    out.push_str(prefix);
    let mut column = prefix.len();
    for (index, item) in items.iter().enumerate() {
        if index > 0 && column + 1 + item.len() > width {
            out.push('\n');
            for _ in 0..indent {
                out.push(' ');
            }
            out.push_str(item);
            column = indent + item.len();
        } else {
            out.push(' ');
            out.push_str(item);
            column += 1 + item.len();
        }
    }
    out.push('\n');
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
        default_route: DefaultRoute::Fixed(route == "yes"),
    }
}

fn derived_setting(servers: &[&str], domains: &[&str]) -> Setting {
    Setting {
        servers: servers.iter().copied().map(str::to_owned).collect(),
        domains: domains.iter().copied().map(str::to_owned).collect(),
        default_route: DefaultRoute::Derived,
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
fn link_ensure_replaces_an_extended_endpoint_and_repeats() {
    let fake = Fake::new();
    // The same addresses, printed with a port, a TLS server name, both, or an interface index. The full endpoint
    // differs from the plain address, so that plain address replaces it.
    fake.insert("eth0", setting(&["8.8.8.8"], &["~public.example"], "yes"));
    fake.insert(
        "wg0",
        setting(
            &[
                "10.44.0.1:853",
                "2001:db8::1#dns.example.com",
                "[2001:db8::2]:853#dns.example.com",
                "fe80::1%2",
            ],
            &["~a.test"],
            "no",
        ),
    );
    let input = order(
        "wg0",
        &["10.44.0.1", "2001:0db8::1", "2001:db8::2", "fe80::1"],
        &["~a.test"],
        "no",
    );
    assert_eq!(link_ensure(&fake, &input).expect("converged"), 1);
    assert_eq!(
        fake.sets(),
        vec![strings(&[
            "resolvectl",
            "dns",
            "wg0",
            "10.44.0.1",
            "2001:0db8::1",
            "2001:db8::2",
            "fe80::1",
        ])]
    );
    assert_eq!(
        fake.held("wg0"),
        (
            strings(&["10.44.0.1", "2001:0db8::1", "2001:db8::2", "fe80::1"]),
            strings(&["~a.test"]),
            false
        )
    );
    assert_eq!(fake.held("eth0").0, vec!["8.8.8.8".to_owned()]);
    assert_named(&fake, "wg0", "eth0");
    fake.ran.borrow_mut().clear();
    assert_eq!(link_ensure(&fake, &input).expect("repeat"), 0);
    assert_eq!(fake.sets(), Vec::<Vec<String>>::new());
}

#[test]
fn link_ensure_refuses_a_server_that_is_not_an_address() {
    for server in [
        "not-an-address",
        "10.44.0.1:nope",
        "10.44.0.1#",
        "[2001:db8::1]",
    ] {
        let fake = Fake::new();
        fake.insert("eth0", setting(&["8.8.8.8"], &["~public.example"], "yes"));
        fake.insert("wg0", setting(&[server], &["~a.test"], "no"));
        assert_eq!(
            link_ensure(&fake, &order("wg0", &["10.44.0.1"], &["~a.test"], "no"))
                .expect_err("unreadable")
                .code,
            "resolved.ensure_failed",
            "{server}"
        );
        assert_eq!(fake.sets(), Vec::<Vec<String>>::new());
        assert_eq!(fake.held("wg0").0, vec![server.to_owned()]);
        assert_eq!(fake.held("eth0").0, vec!["8.8.8.8".to_owned()]);
    }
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

#[test]
fn link_ensure_reads_wrapped_multiline_dns_output() {
    let fake = Fake::new();
    fake.show_all.set(true);
    fake.wrap_at.set(Some(80));
    let other_servers = [
        "2001:db8:aaaa::1",
        "2001:db8:aaaa::2",
        "2001:db8:aaaa::3",
        "2001:db8:aaaa::4",
        "2001:db8:aaaa::5",
    ];
    let servers = [
        "2001:db8:1::1",
        "2001:db8:2::2",
        "2001:db8:3::3",
        "2001:db8:4::4",
        "2001:db8:5::5",
        "2001:db8:6::6",
    ];
    fake.insert("eth0", setting(&other_servers, &["~public.example"], "yes"));
    fake.insert("wg0", setting(&servers, &["~a.test"], "no"));
    fake.insert("zz0", setting(&other_servers, &["~other.example"], "yes"));

    assert!(
        fake.render("dns", "wg0")
            .lines()
            .any(|line| line.starts_with(' ')),
        "dns fixture must wrap onto indented continuation lines"
    );

    let unchanged = order("wg0", &servers, &["~a.test"], "no");
    assert_eq!(link_ensure(&fake, &unchanged).expect("unchanged"), 0);
    assert_eq!(fake.sets(), Vec::<Vec<String>>::new());

    let updated_servers = [
        "2001:db8:1::1",
        "2001:db8:2::2",
        "2001:db8:3::3",
        "2001:db8:4::4",
        "2001:db8:5::5",
        "2001:db8:6::6",
        "2001:db8:7::7",
    ];
    let updated = order("wg0", &updated_servers, &["~a.test"], "no");
    assert_eq!(link_ensure(&fake, &updated).expect("converged"), 1);
    let mut expected_argv = strings(&["resolvectl", "dns", "wg0"]);
    expected_argv.extend(strings(&updated_servers));
    assert_eq!(fake.sets(), vec![expected_argv]);
    assert_eq!(
        fake.held("wg0"),
        (strings(&updated_servers), strings(&["~a.test"]), false)
    );
    assert_eq!(fake.held("eth0").0, strings(&other_servers));
    assert_eq!(fake.held("zz0").0, strings(&other_servers));
    fake.ran.borrow_mut().clear();
    assert_eq!(link_ensure(&fake, &updated).expect("repeat"), 0);
    assert_eq!(fake.sets(), Vec::<Vec<String>>::new());
}

#[test]
fn link_ensure_reads_wrapped_multiline_domain_output() {
    let fake = Fake::new();
    fake.show_all.set(true);
    fake.wrap_at.set(Some(80));
    let other_domains = [
        "~other-one.example.test",
        "~other-two.example.test",
        "~other-three.example.test",
        "~other-four.example.test",
    ];
    let domains = [
        "~alpha.internal.example",
        "~bravo.internal.example",
        "~charlie.internal.example",
        "~delta.internal.example",
        "~echo.internal.example",
    ];
    fake.insert("eth0", setting(&["8.8.8.8"], &other_domains, "yes"));
    fake.insert("wg0", setting(&["10.44.0.1"], &domains, "no"));
    fake.insert("zz0", setting(&["8.8.4.4"], &other_domains, "yes"));

    assert!(
        fake.render("domain", "wg0")
            .lines()
            .any(|line| line.starts_with(' ')),
        "domain fixture must wrap onto indented continuation lines"
    );

    let unchanged = order("wg0", &["10.44.0.1"], &domains, "no");
    assert_eq!(link_ensure(&fake, &unchanged).expect("unchanged"), 0);
    assert_eq!(fake.sets(), Vec::<Vec<String>>::new());

    let updated_domains = [
        "~alpha.internal.example",
        "~bravo.internal.example",
        "~charlie.internal.example",
        "~delta.internal.example",
        "~echo.internal.example",
        "~foxtrot.internal.example",
    ];
    let updated = order("wg0", &["10.44.0.1"], &updated_domains, "no");
    assert_eq!(link_ensure(&fake, &updated).expect("converged"), 1);
    let mut expected_argv = strings(&["resolvectl", "domain", "wg0"]);
    expected_argv.extend(strings(&updated_domains));
    assert_eq!(fake.sets(), vec![expected_argv]);
    assert_eq!(
        fake.held("wg0"),
        (strings(&["10.44.0.1"]), strings(&updated_domains), false)
    );
    assert_eq!(fake.held("eth0").1, strings(&other_domains));
    assert_eq!(fake.held("zz0").1, strings(&other_domains));
    fake.ran.borrow_mut().clear();
    assert_eq!(link_ensure(&fake, &updated).expect("repeat"), 0);
    assert_eq!(fake.sets(), Vec::<Vec<String>>::new());
}

#[test]
fn link_ensure_reconciles_derived_default_route_from_yes_to_no_after_domain_write() {
    let fake = Fake::new();
    fake.insert("eth0", setting(&["8.8.8.8"], &["~public.example"], "yes"));
    // Derived default_route starts as `yes` with no routing domains, then flips to `no` once `~corp.example` is added.
    fake.insert("wg0", derived_setting(&["10.44.0.1"], &[]));

    let input = order("wg0", &["10.44.0.1"], &["~corp.example"], "yes");
    assert_eq!(link_ensure(&fake, &input).expect("converged"), 2);
    assert_eq!(
        fake.sets(),
        vec![
            strings(&["resolvectl", "domain", "wg0", "~corp.example"]),
            strings(&["resolvectl", "default-route", "wg0", "yes"]),
        ]
    );
    assert_eq!(
        fake.held("wg0"),
        (
            vec!["10.44.0.1".to_owned()],
            vec!["~corp.example".to_owned()],
            true
        )
    );
    assert_named(&fake, "wg0", "eth0");
    fake.ran.borrow_mut().clear();
    assert_eq!(link_ensure(&fake, &input).expect("repeat"), 0);
    assert_eq!(fake.sets(), Vec::<Vec<String>>::new());
}

#[test]
fn link_ensure_reconciles_derived_default_route_from_no_to_yes_when_clearing_domains() {
    let fake = Fake::new();
    fake.insert("eth0", setting(&["8.8.8.8"], &["~public.example"], "yes"));
    // Derived default_route starts as `no` with `~corp.example`, then flips to `yes` when domains are cleared.
    fake.insert("wg0", derived_setting(&["10.44.0.1"], &["~corp.example"]));

    let input = order("wg0", &["10.44.0.1"], &[], "no");
    assert_eq!(link_ensure(&fake, &input).expect("converged"), 2);
    assert_eq!(
        fake.sets(),
        vec![
            strings(&["resolvectl", "domain", "wg0", ""]),
            strings(&["resolvectl", "default-route", "wg0", "no"]),
        ]
    );
    assert_eq!(
        fake.held("wg0"),
        (vec!["10.44.0.1".to_owned()], Vec::new(), false)
    );
    assert_named(&fake, "wg0", "eth0");
    fake.ran.borrow_mut().clear();
    assert_eq!(link_ensure(&fake, &input).expect("repeat"), 0);
    assert_eq!(fake.sets(), Vec::<Vec<String>>::new());
}

#[test]
fn link_ensure_reconciles_derived_default_route_from_no_to_yes_when_adding_root_domain() {
    let fake = Fake::new();
    fake.insert("eth0", setting(&["8.8.8.8"], &["~public.example"], "yes"));
    // Derived default_route starts as `no` with `~corp.example`, then flips to `yes` when `~.` is added.
    fake.insert("wg0", derived_setting(&["10.44.0.1"], &["~corp.example"]));

    let input = order("wg0", &["10.44.0.1"], &["~.", "~corp.example"], "no");
    assert_eq!(link_ensure(&fake, &input).expect("converged"), 2);
    assert_eq!(
        fake.sets(),
        vec![
            strings(&["resolvectl", "domain", "wg0", "~.", "~corp.example"]),
            strings(&["resolvectl", "default-route", "wg0", "no"]),
        ]
    );
    assert_eq!(
        fake.held("wg0"),
        (
            vec!["10.44.0.1".to_owned()],
            vec!["~.".to_owned(), "~corp.example".to_owned()],
            false
        )
    );
    assert_named(&fake, "wg0", "eth0");
    fake.ran.borrow_mut().clear();
    assert_eq!(link_ensure(&fake, &input).expect("repeat"), 0);
    assert_eq!(fake.sets(), Vec::<Vec<String>>::new());
}

#[test]
fn link_revert_runs_only_behind_both_guards() {
    let fake = Fake::new();
    let order = json!({"link": "orbit", "state": "reverted", "unless_path": "/etc/wireguard/orbit.dns-link"});
    // No link: nothing to revert.
    assert_eq!(link_ensure(&fake, &order).expect("no link"), 0);
    std::fs::create_dir_all(fake.root.path().join("sys/class/net/orbit")).unwrap();
    // A WireGuard DNS hook owns the link: it stays.
    std::fs::create_dir_all(fake.root.path().join("etc/wireguard")).unwrap();
    std::fs::write(fake.root.path().join("etc/wireguard/orbit.dns-link"), "").unwrap();
    assert_eq!(link_ensure(&fake, &order).expect("guarded"), 0);
    assert!(fake.ran.borrow().is_empty());
    std::fs::remove_file(fake.root.path().join("etc/wireguard/orbit.dns-link")).unwrap();
    assert_eq!(link_ensure(&fake, &order).expect("reverted"), 1);
    assert_eq!(*fake.ran.borrow(), vec![strings(&["resolvectl", "revert", "orbit"])]);
    for bad in [
        json!({"link": "orbit", "state": "present", "unless_path": "/etc/wireguard/orbit.dns-link"}),
        json!({"link": "orbit", "state": "reverted", "unless_path": "relative"}),
        json!({"link": "orbit x", "state": "reverted", "unless_path": "/etc/x"}),
    ] {
        assert_eq!(link_ensure(&fake, &bad).unwrap_err().code, "host.input_invalid");
    }
}
