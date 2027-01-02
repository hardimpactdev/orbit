//! What Tasks keeps of the advisories that affect a place, from the agent's own catalogs to the three reads that show it.

use orbit_agent::advisories::fixture::exploited;
use orbit_proto::rpc::ManagerScan;

use super::*;
use crate::db::routes;

/// The minute tick that matches every place whose observation or catalogs changed.
async fn follow() {
    let work = crate::extensions::registry()
        .find("tasks")
        .unwrap()
        .scheduled_work();
    crate::extensions::schedule::tick("tasks", &work[7])
        .await
        .unwrap();
}

/// The findings of a read.
fn kept(body: &Value) -> &Value {
    &body["data"]["advisory_findings"]
}

/// The names of each finding with what became of it.
fn named(findings: &Value) -> Vec<(Vec<&str>, &str, Option<&str>)> {
    let items = findings["items"].as_array().unwrap().iter();
    items
        .map(|item| {
            let ids = item["ids"].as_array().unwrap().iter();
            let ids = ids.map(|id| id.as_str().unwrap()).collect();
            let status = item["status"].as_str().unwrap();
            (ids, status, item["closed_reason"].as_str())
        })
        .collect()
}

/// The one item of `findings` that has the name `id`.
fn item<'a>(findings: &'a Value, id: &str) -> &'a Value {
    let mut items = findings["items"].as_array().unwrap().iter();
    items
        .find(|item| item["ids"].as_array().unwrap().contains(&json!(id)))
        .unwrap_or_else(|| panic!("no finding of {id}: {findings}"))
}

/// Everything that is kept, in a stable order. When it was last seen and matched is not in it.
async fn stored() -> Vec<String> {
    let mut all = Vec::new();
    for statement in [
        "SELECT json_array(name, advisory_id) FROM task_advisory_names ORDER BY name",
        "SELECT json_array(record, package, advisory_id, facts) FROM task_advisory_records ORDER BY record, package",
        "SELECT json_array(id, advisory_id, project_id, instance_id, node_id, components, first_seen_at, closed_at, closed_reason)
         FROM task_advisory_findings ORDER BY id",
        "SELECT json_array(id, advisory_id, finding_id, record, package, at, kind, before, after) FROM task_advisory_changes ORDER BY id",
    ] {
        for row in db::sql(statement).unwrap().select().await.unwrap() {
            all.push(row.try_get(0).unwrap());
        }
    }
    all
}

/// An advisory for the crate `itoa` below `fixed`.
fn itoa(id: &str, fixed: &str) -> Value {
    let events = json!([{"introduced": "0"}, {"fixed": fixed}]);
    advisory(id, Ecosystem::Cargo, "itoa", &events)
}

fn with(mut advisory: Value, key: &str, value: Value) -> Value {
    advisory[key] = value;
    advisory
}

/// The kinds of the changes of `item` that are among `of`, the latest first.
fn kinds<'a>(item: &'a Value, of: &[&str]) -> Vec<&'a str> {
    let changes = item["changes"].as_array().unwrap().iter();
    changes
        .map(|change| change["kind"].as_str().unwrap())
        .filter(|kind| of.contains(kind))
        .collect()
}

fn change<'a>(item: &'a Value, kind: &str) -> &'a Value {
    let mut changes = item["changes"].as_array().unwrap().iter();
    changes.find(|change| change["kind"] == kind).unwrap()
}

#[tokio::test]
async fn tasks_advisory_findings_share_one_identity_at_every_place_and_close_only_with_evidence() {
    let feeds = Feeds::start().await;
    let scored = |score: &str| json!([{"type": "CVSS_V3", "score": score}]);
    let rustsec = with(itoa("RUSTSEC-1", "1.0.16"), "aliases", json!(["CVE-1"]));
    let rustsec = with(rustsec, "severity", scored("CVSS:3.1/synthetic-low"));
    let ghsa = with(
        itoa("GHSA-1", "1.0.16"),
        "aliases",
        json!(["CVE-1", "RUSTSEC-1"]),
    );
    // It is about something like it, which makes it no other name of the same.
    let other = with(
        itoa("GHSA-2", "1.0.17"),
        "related",
        json!(["CVE-1", "GHSA-1"]),
    );
    // At first nobody says that the two records are of the same.
    let apart = with(ghsa.clone(), "aliases", json!([]));
    feeds.publish(Ecosystem::Cargo, &[rustsec.clone(), apart, other.clone()]);
    let app = crate::app::testing_mcp_from(hub("http://127.0.0.1:9"));
    app.scope(async || {
        let d = Deployed::start(&app, &feeds).await;
        reconcile().await;
        for instance in [d.default, d.production, d.feature, d.task] {
            d.finds(instance, Ok(running(COMMIT, &[("itoa", "1.0.15")])));
            end(&app, instance, "deploy", COMMIT, true).await;
        }
        follow().await;
        let project = async || kept(&read_project(&app).await.1).clone();
        let at = async |instance: i64| kept(&read_instance(&app, instance).await.1).clone();
        assert_eq!(project().await["open"], 3);
        // The older finding of two that turn out to be one stays.
        let apart = project().await;
        let pair = ["GHSA-1", "RUSTSEC-1"].map(|id| item(&apart, id));
        let first = pair.into_iter().min_by_key(|item| item["id"].as_i64()).unwrap();
        // No feature or task Instance has any.
        let places = db::sql(
            "SELECT json_group_array(instance_id) FROM
                (SELECT DISTINCT instance_id FROM task_advisory_findings WHERE instance_id IS NOT NULL ORDER BY 1)",
        );
        let places = places.unwrap().scalar::<String>().await.unwrap();
        assert_eq!(places.unwrap(), json!([d.default, d.production]).to_string());

        // From here on no source and no Instance can be read. Only the Metrics node is asked.
        for instance in [d.default, d.production] {
            d.finds(instance, Err("dependencies.agent_unavailable: synthetic"));
        }
        let scans = agent_scans(&app).await;
        let mut now = Utc::now();
        let mut publish = async |advisories: &[&Value]| {
            let advisories: Vec<_> = advisories.iter().copied().cloned().collect();
            feeds.publish(Ecosystem::Cargo, &advisories);
            now += TimeDelta::hours(7);
            d.metrics.refresh(now).await;
            follow().await;
        };

        // The explicit aliases make them one at each place, which keeps when it was first seen. What is related stays apart.
        publish(&[&rustsec, &ghsa, &other]).await;
        let (one, two) = (vec!["CVE-1", "GHSA-1", "RUSTSEC-1"], vec!["GHSA-2"]);
        let mut ids = BTreeSet::new();
        for findings in [project().await, at(d.default).await, at(d.production).await] {
            assert_eq!(findings["state"], "current", "{findings}");
            let mut names = named(&findings);
            names.sort();
            assert_eq!(names, [(one.clone(), "open", None), (two.clone(), "open", None)]);
            let found = item(&findings, "CVE-1");
            let records = found["advisories"].as_array().unwrap().iter();
            assert_eq!(records.map(|one| &one["id"]).collect::<Vec<_>>(), ["GHSA-1", "RUSTSEC-1"]);
            assert_eq!(found["components"].as_array().unwrap().len(), 1, "{found}");
            let fixes = json!({"GHSA-1": "1.0.16", "RUSTSEC-1": "1.0.16"});
            assert_eq!(found["components"][0]["advisories"], fixes);
            assert_eq!(kinds(found, &["united"]), ["united"]);
            ids.insert(found["id"].as_i64().unwrap());
        }
        assert_eq!(ids.len(), 3, "each place has one of its own");
        let found = project().await;
        let found = item(&found, "CVE-1");
        assert_eq!((&found["id"], &found["first_seen_at"]), (&first["id"], &first["first_seen_at"]));
        let record = &found["advisories"][1];
        assert_eq!(record["database"]["licence"], "CC0-1.0");
        assert_eq!(record["severity"], json!({"basis":"cvss","kind":"CVSS_V3","score":"CVSS:3.1/synthetic-low"}));
        assert_eq!(record["affected_ranges"], json!([{"introduced":"0","fixed":"1.0.16","last_affected":null,"limits":[]}]));
        assert!(record["known_exploited"].is_null() && record["withdrawn_at"].is_null());
        assert_eq!(found["evidence"]["observation"]["commit"], COMMIT);
        assert_eq!(found["evidence"]["catalogs"]["cargo"].as_str().unwrap().len(), 64);

        // The same again changes nothing, and neither does a deployment that nobody can read.
        let before = stored().await;
        follow().await;
        publish(&[&rustsec, &ghsa, &other]).await;
        assert_eq!(stored().await, before);
        end(&app, d.production, "deploy", NEXT_COMMIT, true).await;
        follow().await;
        assert_eq!(stored().await, before);
        let stale = at(d.production).await;
        assert_eq!((&stale["state"], &stale["open"]), (&json!("stale"), &json!(2)));
        let tried = agent_scans(&app).await;
        assert_eq!(tried, scans + 1, "only the deployment had it tried");

        // A new advisory for what is saved, and another fix and severity of a known one.
        let revised = with(itoa("RUSTSEC-1", "1.0.18"), "aliases", json!(["CVE-1"]));
        let revised = with(revised, "severity", scored("CVSS:3.1/synthetic-high"));
        let new = itoa("GHSA-3", "1.0.16");
        feeds.publish(Catalog::KnownExploited, &[exploited("CVE-1", "2026-12-30")]);
        publish(&[&revised, &ghsa, &other, &new]).await;
        let findings = project().await;
        assert_eq!(findings["open"], 3);
        assert_eq!(item(&findings, "GHSA-3")["status"], "open");
        // What is known to be exploited comes first.
        assert_eq!(findings["items"][0]["id"], first["id"]);
        let found = item(&findings, "CVE-1");
        assert_eq!(kinds(found, &["severity", "fixed_versions"]), ["fixed_versions", "severity"]);
        let fix = change(found, "fixed_versions");
        assert_eq!((&fix["before"], &fix["after"]), (&json!(["1.0.16"]), &json!(["1.0.18"])));
        let severity = change(found, "severity");
        assert_eq!(severity["before"]["score"], "CVSS:3.1/synthetic-low");
        assert_eq!(severity["after"]["score"], "CVSS:3.1/synthetic-high");
        assert_eq!(found["severity"]["score"], "CVSS:3.1/synthetic-high");
        assert_eq!(found["components"][0]["advisories"]["RUSTSEC-1"], "1.0.18");
        let exploited = json!({"cve":"CVE-1","added_on":"2026-12-30"});
        assert_eq!(found["advisories"][1]["known_exploited"], exploited);
        let before = stored().await;
        publish(&[&revised, &ghsa, &other, &new]).await;
        assert_eq!(stored().await, before);

        // A catalog that could not be checked closes nothing, whatever is published by now.
        feeds.fail(Some(Failure::Refused));
        publish(&[]).await;
        assert_eq!(stored().await, before);
        assert_eq!(project().await["state"], "stale");
        feeds.fail(None);

        // One record is withdrawn, and the other still names the same advisory.
        let gone = |record: &Value| with(record.clone(), "withdrawn", json!("2027-01-01T00:00:00Z"));
        publish(&[&gone(&revised), &ghsa, &other, &new]).await;
        let findings = project().await;
        let found = item(&findings, "CVE-1");
        assert_eq!((&found["status"], kinds(found, &["withdrawn"])), (&json!("open"), vec!["withdrawn"]));
        assert_eq!(found["advisories"][1]["withdrawn_at"], "2027-01-01T00:00:00Z");
        assert_eq!(found["components"][0]["advisories"], json!({"GHSA-1": "1.0.16"}));

        // Then both are, and the range of another is revised. That closes them where the observation is confirmed. Production still
        // waits for the deployment that nobody could read.
        publish(&[&gone(&revised), &gone(&ghsa), &itoa("GHSA-2", "1.0.14"), &new]).await;
        for findings in [project().await, at(d.default).await] {
            assert_eq!((&findings["open"], &findings["closed"]), (&json!(1), &json!(2)));
            assert_eq!(item(&findings, "GHSA-2")["closed_reason"], "revised");
            let closed = item(&findings, "CVE-1");
            assert_eq!(closed["closed_reason"], "withdrawn");
            assert_eq!(closed["advisories"][0]["withdrawn_at"], "2027-01-01T00:00:00Z");
            assert!(closed["closed_at"].is_string() && closed["exposure"].is_null());
            assert_eq!(closed["components"][0]["version"], "1.0.15");
        }
        let waiting = at(d.production).await;
        assert_eq!((&waiting["state"], &waiting["open"], &waiting["closed"]), (&json!("stale"), &json!(3), &json!(0)));

        // It is published again. The same finding opens with all that it had.
        publish(&[&revised, &ghsa, &other, &new]).await;
        let findings = project().await;
        let again = item(&findings, "CVE-1");
        assert_eq!((&again["id"], &again["first_seen_at"]), (&first["id"], &first["first_seen_at"]));
        assert_eq!((&again["status"], &again["closed_at"]), (&json!("open"), &Value::Null));
        assert_eq!(kinds(again, &["closed", "reopened", "united"]), ["reopened", "closed", "united"]);

        // None of that had an Instance or a repository read.
        assert_eq!(agent_scans(&app).await, tried);

        // Once the deployment is read, what it updated is closed with that as its evidence.
        d.finds(d.production, Ok(running(NEXT_COMMIT, &[("itoa", "1.0.17"), ("ryu", "1.0.20")])));
        pass(1).await;
        minute().await;
        follow().await;
        let findings = at(d.production).await;
        assert_eq!(findings["state"], "current");
        for (id, status, reason) in [
            ("GHSA-2", "closed", Some("updated")),
            ("GHSA-3", "closed", Some("updated")),
            ("CVE-1", "open", None),
        ] {
            let found = item(&findings, id);
            let became = (found["status"].as_str().unwrap(), found["closed_reason"].as_str());
            assert_eq!(became, (status, reason), "{found}");
            assert_eq!(found["evidence"]["observation"]["commit"], NEXT_COMMIT);
        }
        let found = item(&findings, "CVE-1");
        assert_eq!(found["components"][0]["advisories"], json!({"RUSTSEC-1": "1.0.18"}));
        let moved = change(found, "components");
        assert_eq!(moved["before"], json!([{"name":"itoa","version":"1.0.15"}]));
        assert_eq!(moved["after"], json!([{"name":"itoa","version":"1.0.17"}]));

        // A package that is gone is another reason, and another place keeps its own.
        d.finds(d.production, Ok(running(COMMIT, &[("ryu", "1.0.20")])));
        end(&app, d.production, "deploy", COMMIT, true).await;
        follow().await;
        assert_eq!(item(&at(d.production).await, "CVE-1")["closed_reason"], "removed");
        assert_eq!(project().await["open"], 3);
    })
    .await;
}

/// An active Route of the node that has the Instances.
async fn route(
    domain: &str,
    instance: Option<i64>,
    publication: &str,
    upstream: Option<&str>,
) -> i64 {
    let new = routes::NewRoute {
        domain: domain.into(),
        publication: publication.into(),
        node: NODE.into(),
        instance_id: instance,
        web_root: None,
        upstream: upstream.map(str::to_owned),
    };
    let id = routes::insert(&new, Utc::now()).await.unwrap().unwrap();
    routes::set_status(id, "active", Utc::now()).await.unwrap();
    id
}

async fn set(statement: &'static str, id: i64) {
    let set = db::sql(statement).unwrap().bind(id);
    set.statement().await.unwrap();
}

#[tokio::test]
async fn tasks_advisory_findings_tell_public_production_from_uncertain_reach() {
    const LIVE: &str = "UPDATE instances SET release_live = '1111111111111111111111111111111111111111' WHERE id = ?1";
    let feeds = Feeds::start().await;
    publish(&feeds, 1);
    let app = crate::app::testing_mcp_from(hub("http://127.0.0.1:9"));
    app.scope(async || {
        let d = Deployed::start(&app, &feeds).await;
        set("UPDATE projects SET type = 'laravel-app', root = 'public' WHERE id = ?1", d.project).await;
        set("UPDATE instances SET power = 'awake', status = 'active' WHERE project_id = ?1", d.project).await;
        // Composer recorded that one of two affected packages is installed. Cargo records nothing.
        let package = |ecosystem: &str, name: &str, version: &str| {
            json!({"ecosystem":ecosystem,"name":name,"version":version})
        };
        let log = package("composer", "psr/log", "3.0.2");
        let container = package("composer", "psr/container", "2.0.2");
        let live = |release: Value| json!({
            "lockfiles":["Cargo.lock","composer.lock"], "registries":true,
            "packages":[log, container, package("cargo", "itoa", "1.0.15")],
            "observed":{"commit":COMMIT,"release":release,"installed":[{
                "manifest":"vendor/composer/installed.json","ecosystem":"composer","missing":[container],"extra":[],
            }]},
        });
        d.finds(d.production, Ok(live(json!("instance-7-fixture"))));
        d.finds(d.default, Ok(live(Value::Null)));
        reconcile().await;
        for instance in [d.default, d.production] {
            end(&app, instance, "deploy", COMMIT, true).await;
        }
        follow().await;
        let (installed, missing, unrecorded) =
            ("GHSA-composer-fixture", "GHSA-new-fixture", "RUSTSEC-2000-0001");
        let at = async |instance: i64, id: &str| {
            let body = read_instance(&app, instance).await.1;
            item(kept(&body), id)["exposure"].clone()
        };
        let unconfirmed = async |id: &str, reason: &str| {
            let found = at(d.production, id).await;
            assert_eq!(found["status"], "unconfirmed", "{id}: {found}");
            assert_eq!(found["reason"], reason, "{id}: {found}");
            found
        };
        let matches = stored().await;

        // Nothing tells which release is live, and then no Route gets there.
        unconfirmed(installed, "release_unknown").await;
        set(LIVE, d.production).await;
        unconfirmed(installed, "no_public_route").await;
        let inner = route("shop.internal", Some(d.production), "private", None).await;
        let none = unconfirmed(installed, "no_public_route").await;
        assert_eq!((&none["routes"], &none["release"]), (&json!([]), &json!("instance-7-fixture")));

        // A public proxy in front of its private Route, and a public Route of its own.
        let front = route("shop.example", None, "public", Some("https://shop.internal")).await;
        let via_proxy = json!({"route_id":front,"domain":"shop.example","via":"public_proxy"});
        let confirmed = |routes: Value| json!({
            "status":"public_production","reason":null,"release":"instance-7-fixture","routes":routes,
        });
        assert_eq!(at(d.production, installed).await, confirmed(json!([via_proxy])));
        let direct = route("direct.example", Some(d.production), "public", None).await;
        let via_own = json!({"route_id":direct,"domain":"direct.example","via":"direct"});
        assert_eq!(at(d.production, installed).await, confirmed(json!([via_own, via_proxy])));
        // The same Routes confirm nothing of a package that is not installed, or that nobody knows to be.
        for (id, reason) in [(missing, "not_installed"), (unrecorded, "installation_unknown")] {
            assert_eq!(unconfirmed(id, reason).await["routes"], json!([via_own, via_proxy]));
        }

        // A Route that is inactive or removed is no way in, however often that is read.
        routes::set_status(front, "failed", Utc::now()).await.unwrap();
        assert_eq!(at(d.production, installed).await, confirmed(json!([via_own])));
        routes::delete(direct).await.unwrap();
        for _ in 0..2 {
            assert_eq!(unconfirmed(installed, "no_public_route").await["routes"], json!([]));
        }
        routes::set_status(front, "active", Utc::now()).await.unwrap();
        let input = json!({"route_id":inner});
        let mut change = crate::operations::record(NODE, "route.update", input).await.unwrap();
        db::sql("UPDATE operations SET status = 'running' WHERE id = ?1")
            .unwrap().bind(change.id.to_string()).statement().await.unwrap();
        unconfirmed(installed, "route_changing").await;
        change.status = db::Status::Failed;
        change.finished_at = Some(Utc::now());
        db::finish_operation(&change).await.unwrap();
        assert_eq!(at(d.production, installed).await, confirmed(json!([via_proxy])));

        // It does not run, or another release is live than the one that was observed.
        set("UPDATE instances SET power = 'asleep' WHERE id = ?1", d.production).await;
        unconfirmed(installed, "not_running").await;
        set("UPDATE instances SET power = 'awake', release_live = 'another' WHERE id = ?1", d.production).await;
        unconfirmed(installed, "release_unknown").await;
        set(LIVE, d.production).await;

        // A public Route to a development Instance reaches no production, and a lockfile is none either.
        route("preview.example", Some(d.default), "public", None).await;
        assert_eq!(
            at(d.default, installed).await,
            json!({"status":"unconfirmed","reason":"not_production","release":null,"routes":[]})
        );
        let body = read_project(&app).await.1;
        assert_eq!(item(kept(&body), unrecorded)["exposure"]["reason"], "lockfile_only");

        // All of that was worked out at each read. No finding changed with it.
        follow().await;
        assert_eq!(stored().await, matches);

        // A deployment that cannot be read leaves the match, and nothing confirms that it is public.
        d.finds(d.production, Err("dependencies.agent_unavailable: synthetic"));
        end(&app, d.production, "deploy", NEXT_COMMIT, true).await;
        follow().await;
        unconfirmed(installed, "release_unknown").await;
        assert_eq!(stored().await, matches);
    })
    .await;
}

/// What the Tool Manager `manager` tells of `packages`.
fn told(manager: &str, release: Option<&str>, packages: Value) -> ManagerScan {
    let scan = json!({
        "manager":manager, "scan_state":"complete", "release":release, "packages":packages,
    });
    serde_json::from_value(scan).unwrap()
}

#[tokio::test]
async fn tasks_advisory_findings_of_host_packages_know_ported_fixes_and_leave_the_rest_unknown() {
    let feeds = Feeds::start().await;
    publish(&feeds, 0);
    let until = |fixed: &str| json!([{"introduced":"0"}, {"fixed":fixed}]);
    let noble = advisory(
        "UBUNTU-CVE-1",
        Catalog::Ubuntu,
        "openssh",
        &until("1:9.6p1-3ubuntu13.3"),
    );
    // Another release has another fix, which says nothing of this one.
    let mut jammy = advisory("UBUNTU-CVE-2", Catalog::Ubuntu, "openssh", &until("9:9"));
    jammy["affected"][0]["package"]["ecosystem"] = json!("Ubuntu:22.04:LTS");
    feeds.publish(Catalog::Ubuntu, &[noble, jammy]);
    let crates = ["ripgrep", "time", "fd-find"].map(|name| {
        let id = format!("RUSTSEC-{name}");
        advisory(&id, Ecosystem::Cargo, name, &until("99.0.0"))
    });
    feeds.publish(Ecosystem::Cargo, &crates);
    let app = crate::app::testing_mcp_from(hub("http://127.0.0.1:9"));
    app.scope(async || {
        let d = Deployed::start(&app, &feeds).await;
        let s = state(&app).await;
        let scan = async |mut scans: Vec<ManagerScan>| {
            db::tools::record_scan(NODE, &mut scans, Utc::now()).await.unwrap();
            follow().await;
        };
        let archive = "http://archive.ubuntu.com/ubuntu";
        let one = |architecture: &str, version: &str, origin: &str| json!({
            "version":version, "architecture":architecture, "source":{"name":"openssh","version":version},
            "provenance":[{"origin":origin,"channel":"noble/main"}],
        });
        let row = |name: &str, installed: Value| {
            json!({"name":name,"version":installed[0]["version"],"installed":installed})
        };
        let fixed = "1:9.6p1-3ubuntu13.3";
        let apt = |version: &str| told("apt", Some("Ubuntu 24.04"), json!([
            row("openssh-server", json!([one("amd64", version, archive)])),
            row("openssh-client", json!([one("amd64", version, archive), one("arm64", fixed, archive)])),
            // The same source from an archive of somebody else.
            row("openssh-vendor", json!([one("amd64", "1:9.0p1-1", "https://packages.example/ssh")])),
        ]));
        let formula = |name: &str, tap: &str| row(name, json!([{
            "version":"14.0.0_1", "source":{"name":name,"version":"14.0.0"},
            "provenance":[{"origin":tap,"channel":"bottle"}],
        }]));
        let brew = told("brew", None, json!([
            formula("ripgrep", "homebrew/core"), formula("time", "homebrew/core"), formula("fd", "someone/tap"),
        ]));
        scan(vec![apt("1:9.6p1-3ubuntu13"), brew]).await;
        let shown = async |package: &str| {
            let id = db::sql("SELECT id FROM tools WHERE package = ?1").unwrap().bind(package);
            let id = id.scalar::<i64>().await.unwrap().unwrap();
            let (status, http) = call(&s, Method::GET, &format!("/api/v1/tools/{id}"), None).await;
            assert_eq!(status, StatusCode::OK, "{http}");
            let (mcp, is_error) = tool(&s, "tool-show", json!({"tool":id})).await;
            assert!(!is_error && mcp == http);
            (id, kept(&http).clone())
        };

        // One finding of the node has both packages of the source, and not the architecture that has the fix.
        let (server, findings) = shown("openssh-server").await;
        let (client, same) = shown("openssh-client").await;
        assert_eq!(findings["items"], same["items"]);
        assert_eq!(findings["state"], "current");
        assert_eq!(named(&findings), [(vec!["UBUNTU-CVE-1"], "open", None)]);
        let found = &findings["items"][0];
        let components = found["components"].as_array().unwrap().iter();
        let refers: BTreeSet<_> = components
            .map(|one| {
                assert_eq!(one["advisories"]["UBUNTU-CVE-1"], fixed);
                let text = |key: &str| one[key].as_str().unwrap();
                (one["tool_id"].as_i64().unwrap(), text("architecture"), text("release"))
            })
            .collect();
        assert_eq!(refers, BTreeSet::from([(server, "amd64", "24.04"), (client, "amd64", "24.04")]));
        // Nothing proves which Process uses it, so a public Route to an Instance there says nothing of it.
        route("shop.example", Some(d.production), "public", None).await;
        let found = shown("openssh-server").await.1["items"][0]["exposure"].clone();
        assert_eq!(found, json!({
            "status":"unconfirmed","reason":"unlinked_package","release":null,"routes":[],
        }));

        // `time` is another program than the crate, and a tap of somebody else can have anything.
        for unknown in ["openssh-vendor", "time", "fd"] {
            let findings = shown(unknown).await.1;
            assert_eq!(findings["state"], "unknown", "{unknown}");
            assert_eq!(findings["items"], json!([]), "{unknown}");
        }
        let upstream = shown("ripgrep").await.1;
        assert_eq!(named(&upstream), [(vec!["RUSTSEC-ripgrep"], "open", None)]);
        assert_eq!(upstream["items"][0]["components"][0]["subject_version"], "14.0.0");

        // A scan that could not read a manager closes nothing. The ported fix does, far below the version that has it upstream.
        let before = stored().await;
        let failed = json!({"manager":"apt","scan_state":"incomplete"});
        scan(vec![serde_json::from_value(failed).unwrap()]).await;
        assert_eq!(stored().await, before);
        scan(vec![apt(fixed)]).await;
        let findings = shown("openssh-server").await.1;
        assert_eq!(named(&findings), [(vec!["UBUNTU-CVE-1"], "closed", Some("updated"))]);
        assert_eq!(named(&shown("ripgrep").await.1)[0].1, "open");
    })
    .await;
}

/// Lets `instance` run `release`, which is live with `commit`.
async fn go_live(
    app: &laravel::Application,
    d: &Deployed,
    kind: &str,
    commit: &str,
    release: Value,
) {
    d.finds(d.production, Ok(release));
    end(app, d.production, kind, commit, true).await;
    db::sql(
        "UPDATE instances SET release_live = ?2, power = 'awake', status = 'active' WHERE id = ?1",
    )
    .unwrap()
    .bind(d.production)
    .bind(commit)
    .statement()
    .await
    .unwrap();
}

/// A production release with the package `psr/log` as `log` says: `installed`, only `locked`, or `gone`.
fn release(commit: &str, log: &str) -> Value {
    let package = json!({"ecosystem":"composer","name":"psr/log","version":"3.0.2"});
    let locked = if log == "gone" {
        json!([])
    } else {
        json!([package])
    };
    let missing = if log == "locked" {
        json!([package])
    } else {
        json!([])
    };
    json!({
        "lockfiles":["composer.lock"], "registries":true, "packages":locked,
        "observed":{"commit":commit,"release":"instance-7-fixture","installed":[{
            "manifest":"vendor/composer/installed.json","ecosystem":"composer","missing":missing,"extra":[],
        }]},
    })
}

/// What was installed in one release says nothing of the next one, which is live before anybody matched it.
#[tokio::test]
async fn tasks_advisory_findings_confirm_exposure_only_with_evidence_of_the_live_deployment() {
    const LOG: &str = "GHSA-composer-fixture";
    let feeds = Feeds::start().await;
    publish(&feeds, 0);
    let app = crate::app::testing_mcp_from(hub("http://127.0.0.1:9"));
    app.scope(async || {
        let d = Deployed::start(&app, &feeds).await;
        set(
            "UPDATE projects SET type = 'laravel-app', root = 'public' WHERE id = ?1",
            d.project,
        )
        .await;
        let first = || release(COMMIT, "installed");
        go_live(&app, &d, "deploy", COMMIT, first()).await;
        route("shop.example", Some(d.production), "public", None).await;
        follow().await;
        let read = async || {
            let findings = kept(&read_instance(&app, d.production).await.1).clone();
            (findings["state"].clone(), item(&findings, LOG).clone())
        };
        let public = |item: &Value| item["exposure"]["status"] == "public_production";
        assert!(public(&read().await.1));
        let waits = async |why: &str| {
            let (state, found) = read().await;
            assert_eq!(state, "stale", "{why}");
            assert_eq!(found["status"], "open", "{why}");
            assert_eq!(found["exposure"]["status"], "unconfirmed", "{why}: {found}");
            assert_eq!(found["exposure"]["reason"], "match_unverified", "{why}");
        };

        // The next release does not have it, or has it only in the lockfile. Nobody has matched that yet.
        go_live(
            &app,
            &d,
            "deploy",
            NEXT_COMMIT,
            release(NEXT_COMMIT, "locked"),
        )
        .await;
        waits("only locked").await;
        go_live(&app, &d, "deploy", COMMIT, release(COMMIT, "gone")).await;
        waits("gone, at the commit that had it").await;
        // Back at a release that has it, it is another deployment all the same.
        go_live(&app, &d, "rollback", COMMIT, first()).await;
        waits("rolled back").await;
        follow().await;
        assert!(public(&read().await.1));

        go_live(
            &app,
            &d,
            "deploy",
            NEXT_COMMIT,
            release(NEXT_COMMIT, "locked"),
        )
        .await;
        follow().await;
        assert_eq!(read().await.1["exposure"]["reason"], "not_installed");
        go_live(&app, &d, "deploy", COMMIT, release(COMMIT, "gone")).await;
        follow().await;
        let (_, closed) = read().await;
        assert_eq!(
            (&closed["closed_reason"], &closed["exposure"]),
            (&json!("removed"), &Value::Null)
        );
        // The rollback brings it back. Until that is matched nothing says so.
        go_live(&app, &d, "rollback", COMMIT, first()).await;
        assert_eq!(read().await.1["exposure"], Value::Null);
        follow().await;
        assert!(public(&read().await.1));
    })
    .await;
}

/// The npm package `@acme/tool`, which only the record of npm has: `Some` says whether that record has it, and `None` that it could
/// not be read.
fn recorded_by_npm(commit: &str, has: Option<bool>) -> Value {
    let tool = json!({"ecosystem":"npm","name":"@acme/tool","version":"1.3.6"});
    let record = has.map(|has| {
        let extra = if has { json!([tool]) } else { json!([]) };
        json!({"manifest":"node_modules/.package-lock.json","ecosystem":"npm","missing":[],"extra":extra})
    });
    json!({
        "lockfiles":[], "registries":true, "packages":[],
        "observed":{"commit":commit,"release":"instance-7-fixture","installed":record.into_iter().collect::<Vec<_>>()},
    })
}

#[tokio::test]
async fn tasks_advisory_findings_keep_a_package_until_its_installation_is_read_again() {
    const TOOL: &str = "GHSA-tool-fixture";
    let feeds = Feeds::start().await;
    publish(&feeds, 0);
    let app = crate::app::testing_mcp_from(hub("http://127.0.0.1:9"));
    app.scope(async || {
        let d = Deployed::start(&app, &feeds).await;
        let after = async |commit: &str, found: Value| {
            d.finds(d.production, Ok(found));
            end(&app, d.production, "deploy", commit, true).await;
            follow().await;
            let body = read_instance(&app, d.production).await.1;
            item(kept(&body), TOOL).clone()
        };
        let first = after(COMMIT, recorded_by_npm(COMMIT, Some(true))).await;
        assert_eq!(
            (&first["status"], &first["components"][0]["unverified"]),
            (&json!("open"), &json!(false))
        );
        let kept_open = |found: &Value, why: &str| {
            assert_eq!(found["status"], "open", "{why}: {found}");
            assert_eq!(found["components"][0]["unverified"], true, "{why}");
            assert_eq!(found["id"], first["id"]);
            for key in ["name", "version", "advisories"] {
                assert_eq!(
                    found["components"][0][key], first["components"][0][key],
                    "{why}"
                );
            }
            // What it refers to is what had it.
            assert_eq!(found["evidence"], first["evidence"], "{why}");
        };

        // The commit is confirmed each time, and the record could not be read.
        for commit in [NEXT_COMMIT, COMMIT] {
            kept_open(
                &after(commit, recorded_by_npm(commit, None)).await,
                "unreadable",
            );
        }
        // A lockfile with a fixed version does not prove that it was installed.
        let mut fixed = recorded_by_npm(NEXT_COMMIT, None);
        fixed["lockfiles"] = json!(["package-lock.json"]);
        fixed["packages"] = json!([{"ecosystem":"npm","name":"@acme/tool","version":"1.4.0"}]);
        kept_open(
            &after(NEXT_COMMIT, fixed.clone()).await,
            "only the lockfile has the fix",
        );

        // The record is there again. First it has the fix, and after that the package not at all.
        fixed["observed"]["installed"] =
            recorded_by_npm(NEXT_COMMIT, Some(false))["observed"]["installed"].clone();
        let closed = after(NEXT_COMMIT, fixed).await;
        assert_eq!(
            (&closed["status"], &closed["closed_reason"]),
            (&json!("closed"), &json!("updated"))
        );
        assert_eq!(
            after(COMMIT, recorded_by_npm(COMMIT, Some(true))).await["status"],
            "open"
        );
        kept_open_again(&after(NEXT_COMMIT, recorded_by_npm(NEXT_COMMIT, None)).await);
        let closed = after(COMMIT, recorded_by_npm(COMMIT, Some(false))).await;
        assert_eq!(
            (&closed["id"], &closed["closed_reason"]),
            (&first["id"], &json!("removed"))
        );

        // That npm left no record is no proof: a release can have its folder without that hidden file. Nobody knows what is in it.
        assert_eq!(
            after(NEXT_COMMIT, recorded_by_npm(NEXT_COMMIT, Some(true))).await["status"],
            "open"
        );
        let mut without = recorded_by_npm(COMMIT, None);
        without["observed"]["absent"] = json!(NPM_RECORDS);
        for commit in [COMMIT, NEXT_COMMIT] {
            without["observed"]["commit"] = json!(commit);
            kept_open_again(&after(commit, without.clone()).await);
        }
        // Nor does a lockfile of that ecosystem, or the record of another manager that has the same folder.
        let mut replaced = without.clone();
        replaced["lockfiles"] = json!(["pnpm-lock.yaml"]);
        replaced["observed"]["absent"] = json!(["node_modules/.package-lock.json"]);
        replaced["observed"]["installed"] = json!([{"manifest":"node_modules/.pnpm/lock.yaml","ecosystem":"npm","missing":[],"extra":[]}]);
        kept_open_again(&after(NEXT_COMMIT, replaced).await);
        // Where the folder itself is gone, so is all that was in it.
        without["observed"]["gone"] = json!(["node_modules"]);
        let closed = after(NEXT_COMMIT, without).await;
        assert_eq!(
            (&closed["id"], &closed["closed_reason"]),
            (&first["id"], &json!("removed"))
        );
    })
    .await;
}

/// The records that npm and pnpm leave in `node_modules`.
const NPM_RECORDS: [&str; 2] = [
    "node_modules/.package-lock.json",
    "node_modules/.pnpm/lock.yaml",
];

/// A lockfile that names what was installed is another observation of it, and does not take the place of the one that saw it installed.
#[tokio::test]
async fn tasks_advisory_findings_keep_an_installation_beside_the_lockfile_that_names_it() {
    let feeds = Feeds::start().await;
    publish(&feeds, 0);
    let app = crate::app::testing_mcp_from(hub("http://127.0.0.1:9"));
    app.scope(async || {
        let d = Deployed::start(&app, &feeds).await;
        set(
            "UPDATE projects SET type = 'laravel-app', root = 'public' WHERE id = ?1",
            d.project,
        )
        .await;
        route("shop.example", Some(d.production), "public", None).await;
        let after = async |commit: &str, found: Value| {
            go_live(&app, &d, "deploy", commit, found).await;
            follow().await;
            // Another look changes nothing.
            let before = stored().await;
            follow().await;
            assert_eq!(stored().await, before);
            let body = read_instance(&app, d.production).await.1;
            item(kept(&body), "GHSA-tool-fixture").clone()
        };
        let locks = |mut found: Value, version: &str| {
            found["lockfiles"] = json!(["package-lock.json"]);
            found["packages"] = json!([{"ecosystem":"npm","name":"@acme/tool","version":version}]);
            found
        };
        let unreadable = |commit: &str| recorded_by_npm(commit, None);
        let first = after(COMMIT, recorded_by_npm(COMMIT, Some(true))).await;
        assert_eq!(first["exposure"]["status"], "public_production");
        let seen = &first["evidence"]["observation"];
        let installation = |found: &Value, place: usize| {
            let one = &found["components"][place];
            assert_eq!(
                (&found["status"], &found["id"]),
                (&json!("open"), &first["id"]),
                "{found}"
            );
            assert_eq!(
                (&one["version"], &one["installed"]),
                (&json!("1.3.6"), &json!(true))
            );
            assert_eq!(one["manifests"], json!(["node_modules/.package-lock.json"]));
            assert_eq!(
                (&one["unverified"], &one["observation"]),
                (&json!(true), seen),
                "{one}"
            );
            assert_eq!(found["exposure"]["status"], "unconfirmed");
        };

        // The record cannot be read, and the lockfile names the same version. What is known of each stays apart.
        for commit in [NEXT_COMMIT, COMMIT] {
            let found = after(commit, locks(unreadable(commit), "1.3.6")).await;
            assert_eq!(found["components"].as_array().unwrap().len(), 2, "{found}");
            let locked = &found["components"][0];
            assert_eq!(
                (&locked["installed"], &locked["unverified"]),
                (&Value::Null, &json!(false))
            );
            assert!(locked.get("manifests").is_none() && locked.get("observation").is_none());
            assert_eq!(found["evidence"]["observation"]["commit"], commit);
            assert_eq!(found["exposure"]["reason"], "installation_unknown");
            installation(&found, 1);
        }
        // The lockfile goes on to the fix. Only what it said itself is over with that.
        let found = after(NEXT_COMMIT, locks(unreadable(NEXT_COMMIT), "1.4.0")).await;
        let versions = found["components"]
            .as_array()
            .unwrap()
            .iter()
            .map(|one| &one["version"]);
        assert!(
            versions.eq([&json!("1.3.6"), &json!("1.3.6")]),
            "nothing tells what is installed: {found}"
        );
        // Also where npm is known to have left no record.
        let mut without = locks(unreadable(COMMIT), "1.4.0");
        without["observed"]["absent"] = json!(NPM_RECORDS);
        let found = after(COMMIT, without).await;
        assert_eq!(found["components"].as_array().unwrap().len(), 1, "{found}");
        installation(&found, 0);

        // The record is there again and has the same as the lockfile, so one component has all that is known.
        let mut both = locks(recorded_by_npm(NEXT_COMMIT, Some(false)), "1.3.6");
        let found = after(NEXT_COMMIT, both.clone()).await;
        let components = found["components"].as_array().unwrap();
        assert_eq!(components.len(), 1, "{found}");
        assert_eq!(
            (&components[0]["installed"], &components[0]["unverified"]),
            (&json!(true), &json!(false))
        );
        assert!(components[0].get("observation").is_none());
        assert_eq!(found["exposure"]["status"], "public_production");
        // It tells that the fix is installed.
        both = locks(recorded_by_npm(COMMIT, Some(false)), "1.4.0");
        assert_eq!(after(COMMIT, both).await["closed_reason"], "updated");
    })
    .await;
}

/// Some managers leave no record, so all that is known comes from the lockfile. A release without one says nothing of the package.
#[tokio::test]
async fn tasks_advisory_findings_keep_a_locked_package_until_a_lockfile_is_read_again() {
    let feeds = Feeds::start().await;
    publish(&feeds, 0);
    let app = crate::app::testing_mcp_from(hub("http://127.0.0.1:9"));
    app.scope(async || {
        let d = Deployed::start(&app, &feeds).await;
        for (ecosystem, lockfile, name, version, id) in [
            ("cargo", "Cargo.lock", "itoa", "1.0.15", "RUSTSEC-2000-0001"),
            ("npm", "bun.lock", "@acme/tool", "1.3.6", "GHSA-tool-fixture"),
        ] {
            let after = async |commit: &str, lockfiles: Value, packages: Value| {
                d.finds(d.production, Ok(json!({
                    "lockfiles":lockfiles, "registries":true, "packages":packages,
                    "observed":{"commit":commit,"release":"instance-7-fixture","installed":[],"absent":NPM_RECORDS},
                })));
                end(&app, d.production, "deploy", commit, true).await;
                follow().await;
                let body = read_instance(&app, d.production).await.1;
                item(kept(&body), id).clone()
            };
            let package = json!([{"ecosystem":ecosystem,"name":name,"version":version}]);
            assert_eq!(after(COMMIT, json!([lockfile]), package).await["status"], "open");
            kept_open_again(&after(NEXT_COMMIT, json!([]), json!([])).await);
            // The lockfile of another ecosystem does not know either.
            kept_open_again(&after(COMMIT, json!(["composer.lock"]), json!([])).await);
            let closed = after(NEXT_COMMIT, json!([lockfile]), json!([])).await;
            assert_eq!(closed["closed_reason"], "removed", "{closed}");
        }
    })
    .await;
}

/// A withdrawal says that an advisory is over. What it leaves out is what was known before.
#[tokio::test]
async fn tasks_advisory_findings_keep_what_a_sparse_withdrawal_leaves_out() {
    let feeds = Feeds::start().await;
    let mut record = with(
        itoa("RUSTSEC-1", "1.0.16"),
        "published",
        json!("2026-05-01T08:00:00Z"),
    );
    record["modified"] = json!("2026-06-01T08:00:00Z");
    record["aliases"] = json!(["CVE-1"]);
    record["upstream"] = json!(["CVE-2"]);
    record["severity"] = json!([{"type":"CVSS_V3","score":"CVSS:3.1/synthetic"}]);
    let other = itoa("RUSTSEC-2", "1.0.16");
    feeds.publish(Ecosystem::Cargo, &[record.clone(), other.clone()]);
    feeds.publish(Catalog::KnownExploited, &[exploited("CVE-2", "2026-12-30")]);
    let app = crate::app::testing_mcp_from(hub("http://127.0.0.1:9"));
    app.scope(async || {
        let d = Deployed::start(&app, &feeds).await;
        reconcile().await;
        d.finds(d.production, Ok(running(COMMIT, &[("itoa", "1.0.15")])));
        end(&app, d.production, "deploy", COMMIT, true).await;
        follow().await;
        // The same record counts for every place that has it.
        let read = async || {
            let (project, instance) = (
                read_project(&app).await.1,
                read_instance(&app, d.production).await.1,
            );
            [project, instance].map(|body| item(kept(&body), "RUSTSEC-1").clone())
        };
        let first = read().await;
        assert_eq!(
            first[0]["advisories"][0]["published_at"],
            "2026-05-01T08:00:00Z"
        );
        let mut now = Utc::now();
        let mut publish = async |advisories: &[Value]| {
            feeds.publish(Ecosystem::Cargo, advisories);
            now += TimeDelta::hours(7);
            d.metrics.refresh(now).await;
            follow().await;
        };
        let sparse = |modified: &str| {
            json!({
                "id":"RUSTSEC-1", "modified":modified, "withdrawn":"2027-01-01T00:00:00Z",
            })
        };
        publish(&[sparse("2027-01-01T00:00:00Z"), other.clone()]).await;
        let closed = read().await;
        for (closed, first) in closed.iter().zip(&first) {
            assert_eq!(
                (&closed["id"], &closed["closed_reason"]),
                (&first["id"], &json!("withdrawn"))
            );
            assert_eq!(
                (&closed["ids"], &closed["components"]),
                (&first["ids"], &first["components"])
            );
            let mut expected = first["advisories"][0].clone();
            expected["modified_at"] = json!("2027-01-01T00:00:00Z");
            expected["withdrawn_at"] = json!("2027-01-01T00:00:00Z");
            assert_eq!(closed["advisories"][0], expected);
            let all = [
                "closed",
                "reopened",
                "withdrawn",
                "aliases",
                "affected",
                "severity",
                "fixed_versions",
                "known_exploited",
            ];
            assert_eq!(kinds(closed, &all), ["closed", "withdrawn"]);
        }
        // Once more, and with one that has a package and no date. Neither closes it again or takes anything away.
        publish(&[
            sparse("2027-01-01T00:00:00Z"),
            other.clone(),
            itoa("RUSTSEC-3", "0.1.0"),
        ])
        .await;
        assert_eq!(
            read().await.map(|one| one["changes"].clone()),
            closed.map(|one| one["changes"].clone())
        );
        record.as_object_mut().unwrap().remove("published");
        publish(&[record, other]).await;
        for again in read().await {
            assert_eq!(again["status"], "open");
            assert_eq!(
                again["advisories"][0]["published_at"],
                "2026-05-01T08:00:00Z"
            );
            assert_eq!(again["advisories"][0]["withdrawn_at"], Value::Null);
        }
    })
    .await;
}

fn kept_open_again(found: &Value) {
    assert_eq!(
        (&found["status"], &found["components"][0]["unverified"]),
        (&json!("open"), &json!(true))
    );
}

#[tokio::test]
async fn tasks_advisory_findings_of_a_removed_package_wait_for_a_current_catalog() {
    let feeds = Feeds::start().await;
    publish(&feeds, 0);
    let app = crate::app::testing_mcp_from(hub("http://127.0.0.1:9"));
    app.scope(async || {
        let d = Deployed::start(&app, &feeds).await;
        d.finds(d.production, Ok(running(COMMIT, &[("itoa", "1.0.15")])));
        end(&app, d.production, "deploy", COMMIT, true).await;
        follow().await;
        let read = async || {
            let findings = kept(&read_instance(&app, d.production).await.1).clone();
            (
                findings["state"].clone(),
                item(&findings, "RUSTSEC-2000-0001").clone(),
            )
        };
        let (state, first) = read().await;
        assert_eq!(
            (&state, &first["status"]),
            (&json!("current"), &json!("open"))
        );

        // The crate goes, and nothing else is there, while the feed cannot be checked.
        let now = Utc::now();
        feeds.fail_only(Ecosystem::Cargo, Failure::Refused);
        d.metrics.refresh(now + TimeDelta::hours(7)).await;
        d.finds(d.production, Ok(running(NEXT_COMMIT, &[])));
        end(&app, d.production, "deploy", NEXT_COMMIT, true).await;
        for _ in 0..2 {
            follow().await;
            let (state, found) = read().await;
            assert_eq!(
                (&state, &found["status"]),
                (&json!("stale"), &json!("open")),
                "{found}"
            );
            assert_eq!(found["components"][0]["unverified"], true);
            assert_eq!(found["evidence"], first["evidence"]);
        }

        feeds.fail(None);
        d.metrics.refresh(now + TimeDelta::hours(9)).await;
        for _ in 0..2 {
            follow().await;
            let (state, found) = read().await;
            assert_eq!(
                (&state, &found["closed_reason"]),
                (&json!("current"), &json!("removed"))
            );
            assert_eq!(kinds(&found, &["closed", "reopened"]), ["closed"]);
            assert_eq!(found["evidence"]["observation"]["commit"], NEXT_COMMIT);
        }
    })
    .await;
}

#[tokio::test]
async fn tasks_advisory_findings_keep_what_a_record_said_and_its_withdrawal() {
    let feeds = Feeds::start().await;
    let ranged = |events: Value, versions: Value| {
        let mut record = advisory("RUSTSEC-1", Ecosystem::Cargo, "itoa", &events);
        record["affected"][0]["versions"] = versions;
        record
    };
    let other = itoa("RUSTSEC-2", "1.0.16");
    let limited = ranged(
        json!([{"introduced":"1.0.0"}, {"limit":"2.0.0"}]),
        json!([]),
    );
    feeds.publish(Ecosystem::Cargo, &[limited, other.clone()]);
    let app = crate::app::testing_mcp_from(hub("http://127.0.0.1:9"));
    app.scope(async || {
        let d = Deployed::start(&app, &feeds).await;
        reconcile().await;
        follow().await;
        let read = async |id: &str| {
            let body = read_project(&app).await.1;
            item(kept(&body), id).clone()
        };
        let mut now = Utc::now();
        let mut publish = async |advisories: &[Value]| {
            feeds.publish(Ecosystem::Cargo, advisories);
            now += TimeDelta::hours(7);
            d.metrics.refresh(now).await;
            follow().await;
        };
        let span = |introduced: &str, limits: Value| {
            json!([{"introduced":introduced,"fixed":null,"last_affected":null,"limits":limits}])
        };
        let first = read("RUSTSEC-1").await;
        assert_eq!(first["advisories"][0]["affected_ranges"], span("1.0.0", json!(["2.0.0"])));
        assert_eq!(first["advisories"][0]["fixed_versions"], json!([]));
        assert_eq!(first["components"][0]["advisories"], json!({"RUSTSEC-1": null}));

        // Another limit, and then a list that is all that still has the version.
        publish(&[ranged(json!([{"introduced":"1.0.0"}, {"limit":"3.0.0"}]), json!([])), other.clone()]).await;
        let found = read("RUSTSEC-1").await;
        let revised = change(&found, "affected");
        assert_eq!(revised["before"], json!([span("1.0.0", json!(["2.0.0"])), []]));
        assert_eq!(revised["after"], json!([span("1.0.0", json!(["3.0.0"])), []]));
        publish(&[ranged(json!([{"introduced":"3.0.0"}]), json!(["1.0.15"])), other.clone()]).await;
        let found = read("RUSTSEC-1").await;
        assert_eq!(found["status"], "open");
        assert_eq!(found["advisories"][0]["affected_ranges"], span("3.0.0", json!([])));
        assert_eq!(found["advisories"][0]["affected_versions"], json!(["1.0.15"]));
        assert_eq!(change(&found, "affected")["after"], json!([span("3.0.0", json!([])), ["1.0.15"]]));

        // It is withdrawn and names no package any more. The other one is just gone.
        let mut retracted = json!({"id":"RUSTSEC-1", "withdrawn":"2027-01-01T00:00:00Z", "aliases":["CVE-1"]});
        retracted["modified"] = json!("2027-01-01T00:00:00Z");
        publish(&[retracted]).await;
        let closed = read("RUSTSEC-1").await;
        assert_eq!((&closed["id"], &closed["closed_reason"]), (&first["id"], &json!("withdrawn")));
        assert_eq!(closed["advisories"][0]["withdrawn_at"], "2027-01-01T00:00:00Z");
        assert_eq!(change(&closed, "withdrawn")["after"], "2027-01-01T00:00:00Z");
        // What it said of the package stays to be seen.
        assert_eq!(closed["advisories"][0]["affected_versions"], json!(["1.0.15"]));
        assert_eq!(kinds(&closed, &["affected"]).len(), 2);
        assert_eq!(closed["components"], found["components"]);
        assert_eq!(read("RUSTSEC-2").await["closed_reason"], "unlisted");
    })
    .await;
}

#[tokio::test]
async fn tasks_advisory_findings_tell_a_package_without_coverage_from_one_without_an_advisory() {
    let feeds = Feeds::start().await;
    publish(&feeds, 0);
    let until = |fixed: &str| json!([{"introduced":"0"}, {"fixed":fixed}]);
    let ssh = advisory(
        "DEBIAN-CVE-1",
        Catalog::Debian,
        "openssh",
        &until("1:9.2p1-2+deb12u3"),
    );
    feeds.publish(Catalog::Debian, &[ssh]);
    feeds.publish(
        Ecosystem::Cargo,
        &[advisory(
            "RUSTSEC-1",
            Ecosystem::Cargo,
            "ripgrep",
            &until("14.0.0"),
        )],
    );
    let app = crate::app::testing_mcp_from(hub("http://127.0.0.1:9"));
    app.scope(async || {
        let _node = Deployed::start(&app, &feeds).await;
        let s = state(&app).await;
        let apt = |release: &str, version: &str| told("apt", Some(release), json!([{
            "name":"openssh-server", "version":version, "installed":[{
                "version":version, "architecture":"amd64", "source":{"name":"openssh","version":version},
                "provenance":[{"origin":"http://deb.debian.org/debian"}],
            }],
        }]));
        let brew = |version: &str| told("brew", None, json!([{
            "name":"ripgrep", "version":version, "installed":[{
                "version":version, "source":{"name":"ripgrep","version":version}, "provenance":[{"origin":"homebrew/core"}],
            }],
        }]));
        let scan = async |apt: ManagerScan, brew: ManagerScan| {
            db::tools::record_scan(NODE, &mut [apt, brew], Utc::now()).await.unwrap();
            follow().await;
            let mut shown = Vec::new();
            for package in ["openssh-server", "ripgrep"] {
                let id = db::sql("SELECT id FROM tools WHERE package = ?1").unwrap().bind(package);
                let id = id.scalar::<i64>().await.unwrap().unwrap();
                let (_, body) = call(&s, Method::GET, &format!("/api/v1/tools/{id}"), None).await;
                let found = kept(&body);
                shown.push((found["state"].clone(), found["open"].clone(), found["uncovered"].clone()));
            }
            shown
        };
        let (clean, unknown) = ((json!("current"), json!(0), json!(0)), (json!("unknown"), json!(0), json!(1)));
        // The catalog is current and has nothing of Debian 11. The formula on the same node can be compared.
        let old = "1:8.4p1-5+deb11u3";
        assert_eq!(scan(apt("Debian GNU/Linux 11", old), brew("14.1.0")).await, [unknown.clone(), clean.clone()]);
        // Nor has it a version that is none, whatever the distribution.
        assert_eq!(scan(apt("Debian GNU/Linux 12", "1:9.2p1-2+deb12u3"), brew("HEAD-1a2b3c4")).await, [clean.clone(), unknown]);
        let open = (json!("current"), json!(1), json!(0));
        assert_eq!(scan(apt("Debian GNU/Linux 12", "1:9.2p1-2+deb12u2"), brew("14.1.0")).await, [open, clean]);
    })
    .await;
}
