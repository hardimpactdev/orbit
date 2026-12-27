use serde_json::{Map, Value, json};

use super::*;
use crate::validation::{Reference, Validator};

/// The paths that fail when `value` is written to `section`.
fn failures(section: &str, value: &Value) -> Vec<String> {
    let mut v = Validator::default();
    check(&mut v, section, "v", value);
    match v.finish() {
        Ok(()) => Vec::new(),
        Err(refusal) => {
            let mut paths: Vec<String> = refusal
                .details
                .unwrap()
                .as_object()
                .unwrap()
                .keys()
                .cloned()
                .collect();
            paths.sort();
            paths
        }
    }
}

fn passes(section: &str, value: &Value) -> bool {
    failures(section, value).is_empty()
}

fn workspace() -> Value {
    json!({"id": "w1", "name": "Work", "color": "blue", "icon": null})
}

#[test]
fn section_names_are_the_named_sections_and_device_types() {
    for known in [
        "workspaces",
        "appearance",
        "attachedThreads",
        "sidebarHiddenThreads",
        "panels",
        "threadTabs",
        "devices.iphone",
        "devices.mac-mini2",
    ] {
        assert!(is_known(known), "{known}");
    }
    for unknown in [
        "theme",
        "devices",
        "devices.",
        "devices.Phone",
        "devices.x",
        "devices.a.b",
        "devices.1phone",
        "devices.abcdefghijklmnopqrstuvwxy",
    ] {
        assert!(!is_known(unknown), "{unknown}");
    }
}

#[test]
fn workspaces_are_a_list_of_workspaces_with_distinct_ids() {
    assert!(passes(WORKSPACES, &json!([])));
    assert!(passes(WORKSPACES, &json!([workspace()])));
    assert!(
        !passes(WORKSPACES, &Value::Null),
        "workspaces cannot be removed"
    );
    assert!(!passes(WORKSPACES, &json!({})));
    assert_eq!(
        failures(WORKSPACES, &json!([workspace(), workspace()])),
        ["v.1.id"]
    );
    let mut no_icon = workspace();
    no_icon.as_object_mut().unwrap().remove("icon");
    assert_eq!(failures(WORKSPACES, &json!([no_icon])), ["v.0.icon"]);
    let mut extra = workspace();
    extra["owner"] = json!("me");
    assert_eq!(failures(WORKSPACES, &json!([extra])), ["v.0.owner"]);
    let mut blank = workspace();
    blank["name"] = json!("  ");
    assert_eq!(failures(WORKSPACES, &json!([blank])), ["v.0.name"]);
}

#[test]
fn a_workspace_picture_is_a_png_jpeg_or_webp_data_url() {
    let with = |image: &str| {
        let mut w = workspace();
        w["image"] = json!(image);
        json!([w])
    };
    assert!(passes(
        WORKSPACES,
        &with("data:image/png;base64,iVBORw0KGgo=")
    ));
    assert!(passes(WORKSPACES, &with("data:image/webp;base64,UklGR+/a")));
    assert!(!passes(
        WORKSPACES,
        &with("data:image/svg+xml;base64,PHN2Zz4=")
    ));
    assert!(!passes(WORKSPACES, &with("https://example.com/a.png")));
    let mut refs = workspace();
    refs["projectRefs"] = json!(["env-1:orbit", "env 1:orbit", "orbit"]);
    assert_eq!(
        failures(WORKSPACES, &json!([refs])),
        ["v.0.projectRefs.1", "v.0.projectRefs.2"]
    );
}

#[test]
fn appearance_holds_a_mode_a_contrast_and_safe_colors() {
    let fine = json!({
        "schema": 1, "mode": "dark", "contrast": 100,
        "themes": {"dark": {"id": "nord", "source": "builtin", "colors": {"background": "#2e3440"}}},
        "customThemes": [{"id": "c1", "name": "Mine", "appearance": "light", "colors": {"accent": "rgb(1, 2, 3)"}}],
    });
    assert!(passes(APPEARANCE, &fine));
    let mut bad = fine.clone();
    bad["mode"] = json!("dim");
    bad["contrast"] = json!(201);
    assert_eq!(failures(APPEARANCE, &bad), ["v.contrast", "v.mode"]);
    let mut markup = fine.clone();
    markup["customThemes"][0]["colors"]["accent"] = json!("<script>");
    assert_eq!(
        failures(APPEARANCE, &markup),
        ["v.customThemes.0.colors.accent"]
    );
    let mut float = fine;
    float["schema"] = json!(1.0);
    assert_eq!(failures(APPEARANCE, &float), ["v.schema"]);
}

#[test]
fn a_thread_set_names_each_thread_once_with_ids_of_its_pattern() {
    let set = |threads: Value| json!({"schema": 1, "threads": threads});
    assert!(passes(ATTACHED_THREADS, &set(json!([]))));
    let thread = json!({"environmentId": "e1", "threadId": "t1"});
    assert!(passes(ATTACHED_THREADS, &set(json!([thread]))));
    assert_eq!(
        failures(ATTACHED_THREADS, &set(json!([thread, thread]))),
        ["v.threads"]
    );
    assert_eq!(
        failures(
            SIDEBAR_HIDDEN_THREADS,
            &set(json!([{"environmentId": "e:1", "threadId": "t 1"}]))
        ),
        ["v.threads.0.environmentId", "v.threads.0.threadId"]
    );
    let long = "x".repeat(255);
    assert!(passes(
        ATTACHED_THREADS,
        &set(json!([{"environmentId": long, "threadId": long}]))
    ));
    assert!(!passes(ATTACHED_THREADS, &set(json!({}))));
    let many = |n: usize| {
        set(Value::Array(
            (0..n)
                .map(|i| json!({"environmentId": "e", "threadId": format!("t{i}")}))
                .collect(),
        ))
    };
    assert!(passes(ATTACHED_THREADS, &many(500)));
    assert_eq!(failures(ATTACHED_THREADS, &many(501)), ["v.threads"]);
}

#[test]
fn a_device_section_holds_scalars_or_short_lists_of_them() {
    let device = |values: Value| json!({"schema": 1, "values": values});
    assert!(passes(
        "devices.iphone",
        &device(
            json!({"fontSize": 14, "compact": true, "font": "Inter", "pinned": ["a", 1], "last": null})
        )
    ));
    assert_eq!(
        failures("devices.iphone", &device(json!({"nested": {"a": 1}}))),
        ["v.values.nested"]
    );
    assert_eq!(
        failures("devices.iphone", &device(json!({"list": vec![1; 33]}))),
        ["v.values.list"]
    );
    assert_eq!(
        failures("devices.iphone", &device(json!({"long": "x".repeat(513)}))),
        ["v.values.long"]
    );
    assert_eq!(
        failures("devices.iphone", &device(json!({"snake_case": 1}))),
        ["v.values"]
    );
    assert_eq!(failures("devices.iphone", &device(json!({}))), ["v.values"]);
}

#[test]
fn sections_have_size_limits() {
    let big = json!({"schema": 1, "values": {"a": "x".repeat(512), "b": "x".repeat(512)}});
    assert!(passes("devices.mac", &big));
    let values: Map<String, Value> = (0..128)
        .map(|i| (format!("k{i}"), json!("x".repeat(512))))
        .collect();
    assert_eq!(
        failures("devices.mac", &json!({"schema": 1, "values": values})),
        ["v"],
        "a device section over 64 KB"
    );
}

/// One thread's tabs of every destination, as a device shares them.
fn thread_tabs_value() -> Value {
    json!({"schema": 1, "threads": [{
        "environmentId": "env-1", "threadId": "t1", "selected": "page",
        "tabs": [
            {"id": "page", "kind": "browser", "title": "Board",
                "destination": {"type": "url", "url": "https://app.example.test/board?tab=open"}},
            {"id": "file", "kind": "file", "destination": {"type": "file", "path": "src/a.rs", "line": 3}},
            {"id": "document", "kind": "file", "destination": {"type": "document", "project": "orbit", "entry": 9}},
            {"id": "pull", "kind": "pull-requests",
                "destination": {"type": "pullRequest", "host": "gitlab.example.test",
                    "repository": "group/team/app", "number": 7}},
            {"id": "terminal", "kind": "terminal", "destination": {"type": "terminal", "terminalId": "term-1"}},
            {"id": "addon", "kind": "addon:not-installed", "destination": {"type": "route", "route": "/a?view=b"}}
        ],
        "closed": ["earlier"]
    }]})
}

#[test]
fn thread_tabs_reject_unsafe_values() {
    const MARKER: &str = "synthetic-marker";
    assert!(passes(THREAD_TABS, &thread_tabs_value()));
    assert!(passes(THREAD_TABS, &json!({"schema": 1, "threads": []})));
    assert!(passes(THREAD_TABS, &Value::Null), "the section is optional");

    let refused = |pointer: &str, value: Value| {
        let mut section = thread_tabs_value();
        let (parent, key) = pointer.rsplit_once('/').unwrap();
        let parent = section.pointer_mut(parent).unwrap();
        match key.parse::<usize>() {
            Ok(index) => parent[index] = value,
            Err(_) => parent[key] = value,
        }
        let mut v = Validator::default();
        check(&mut v, THREAD_TABS, "v", &section);
        let refusal = v.finish().expect_err(pointer);
        let details = refusal.details.unwrap().to_string();
        assert!(!details.contains(MARKER), "{details}");
        assert!(!refusal.message.contains(MARKER));
        failures(THREAD_TABS, &section)
    };
    let page = "/threads/0/tabs/0/destination/url";
    for url in [
        "https://app.example.test/?access_token=synthetic-marker",
        "https://app.example.test/reset?reset_key=synthetic-marker",
        "https://app.example.test/reset?reset%5Fkey=synthetic-marker",
        "https://app.example.test/console?apiKey1=synthetic-marker",
        "https://app.example.test/console?api%4Bey1=synthetic-marker",
        "https://app.example.test/sign-in?codeverifier=synthetic-marker",
        "https://app.example.test/sign-in?%63odeverifier=synthetic-marker",
        "http://localhost:5173/?bridge=synthetic-marker",
        "http://localhost:5173/?bridge_hub=synthetic-marker",
        "https://app.example.test/run?query=SELECT%20synthetic-marker",
        "https://sam:synthetic-marker@app.example.test/",
        "https://app.example.test/#id_token=synthetic-marker",
        "file:///home/synthetic-marker",
    ] {
        assert_eq!(refused(page, json!(url)), ["v.threads.0"], "{url}");
    }
    for (pointer, value) in [
        (
            "/threads/0/tabs/0/title",
            json!("password: synthetic-marker"),
        ),
        (
            "/threads/0/tabs/1/destination/path",
            json!("/home/synthetic-marker/a.rs"),
        ),
        ("/threads/0/tabs/1/destination/contents", json!(MARKER)),
        ("/threads/0/tabs/4/destination/command", json!(MARKER)),
        (
            "/threads/0/tabs/5/destination/route",
            json!("/a?session=synthetic-marker"),
        ),
        (
            "/threads/0/tabs/5/destination/data",
            json!({"query": MARKER}),
        ),
        (
            "/threads/0/tabs/5/destination/route",
            json!("/run?query=SELECT%20synthetic-marker"),
        ),
        (
            "/threads/0/tabs/3/destination/host",
            json!("sam:synthetic-marker@example.test"),
        ),
        (
            "/threads/0/tabs/0/title",
            json!("Console apiKey1=synthetic-marker"),
        ),
        (
            "/threads/0/tabs/5/destination/route",
            json!("/sign-in?codeverifier=synthetic-marker"),
        ),
        ("/threads/0/environmentId", json!("token=synthetic-marker")),
        ("/threads/0/threadId", json!("apiKey1:synthetic-marker")),
        ("/threads/0/tabs/0/id", json!("password:synthetic-marker")),
        (
            "/threads/0/threadId",
            json!("https://sam:synthetic-marker@example.test/"),
        ),
        ("/threads/0/synthetic-marker", json!(true)),
        ("/threads/0/focused", json!(true)),
    ] {
        assert_eq!(refused(pointer, value), ["v.threads.0"], "{pointer}");
    }
    assert_eq!(
        refused("/threads/0/selected", json!("none")),
        ["v.threads.0.selected"]
    );
    assert_eq!(
        refused("/threads/0/tabs/1/id", json!("page")),
        ["v.threads.0.tabs.1.id"]
    );
    assert_eq!(refused("/activeThread", json!(MARKER)), ["v"]);
    assert_eq!(refused("/schema", json!(2)), ["v.schema"]);

    let thread = |id: usize, tabs: usize| {
        let tabs: Vec<Value> = (0..tabs)
            .map(|n| json!({"id": format!("tab-{n}"), "kind": "browser", "title": "x".repeat(200)}))
            .collect();
        json!({"environmentId": "env-1", "threadId": id.to_string(), "tabs": tabs})
    };
    let section = |threads: Vec<Value>| json!({"schema": 1, "threads": threads});
    let large = |count: usize| section((0..count).map(|id| thread(id, 100)).collect());
    assert!(passes(THREAD_TABS, &large(9)));
    assert_eq!(failures(THREAD_TABS, &large(12)), ["v"], "over 256 KB");
    let tabs = section(vec![thread(0, 101)]);
    assert_eq!(failures(THREAD_TABS, &tabs), ["v.threads.0.tabs"]);
    let threads = section((0..501).map(|id| thread(id, 0)).collect());
    assert_eq!(failures(THREAD_TABS, &threads), ["v.threads"]);
    let twice = section(vec![thread(0, 1), thread(0, 1)]);
    assert_eq!(failures(THREAD_TABS, &twice), ["v.threads.1"]);
}

fn orbit_panel() -> Value {
    json!({"id": "tasks", "driver": "orbit", "name": "Tasks", "orbitProject": "orbit", "url": "https://tasks.example.com/"})
}

#[test]
fn panels_hold_orbit_panels_with_distinct_ids() {
    let panels = |items: Value| json!({"schema": 2, "items": items});
    let mut v = Validator::default();
    let mut kept = orbit_panel();
    kept["custom"] = json!({"kept": true});
    check(&mut v, PANELS, "v", &panels(json!([kept])));
    let lookups = v.take_lookups();
    assert!(v.finish().is_ok());
    assert_eq!(lookups.len(), 1);
    assert_eq!(lookups[0].reference, Reference::Project);
    assert_eq!(lookups[0].path, "v.items.0.orbitProject");
    assert!(passes(PANELS, &panels(json!([]))));

    assert_eq!(
        failures(PANELS, &json!({"schema": 1, "items": []})),
        ["v.schema"]
    );
    assert_eq!(
        failures(PANELS, &panels(json!([orbit_panel(), orbit_panel()]))),
        ["v.items.1.id"]
    );
    assert_eq!(
        failures(PANELS, &panels(json!([{"id": "Files", "driver": "web"}]))),
        ["v.items.0.driver", "v.items.0.id"]
    );
    let mut nameless = orbit_panel();
    nameless.as_object_mut().unwrap().remove("name");
    assert_eq!(
        failures(PANELS, &panels(json!([nameless]))),
        ["v.items.0.name"]
    );
}

#[test]
fn panels_refuse_builtin_rows_without_reading_them_as_orbit_rows() {
    let panels = |items: Value| json!({"schema": 2, "items": items});
    // A builtin row is refused on its driver alone, however complete it looks as an Orbit row.
    for row in [
        json!({"id": "files", "driver": "builtin"}),
        json!({"id": "files", "driver": "builtin", "custom": {"kept": true}}),
        json!({"id": "files", "driver": "builtin", "name": "Files", "orbitProject": "orbit",
               "url": "https://files.example.com/"}),
    ] {
        assert_eq!(
            failures(PANELS, &panels(json!([row, orbit_panel()]))),
            ["v.items.0.driver"]
        );
    }
    let mut v = Validator::default();
    check(
        &mut v,
        PANELS,
        "v",
        &panels(json!([{"id": "files", "driver": "builtin"}])),
    );
    assert!(
        v.take_lookups().is_empty(),
        "a builtin row looks nothing up"
    );
    let refusal = v.finish().unwrap_err();
    assert_eq!(refusal.status, 422);
    assert_eq!(refusal.code, "validation.failed");
    let message = refusal.details.unwrap()["v.items.0.driver"][0]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(message.contains("must be orbit"), "{message}");
}

fn project(id: i64, slug: &str) -> ProjectFacts {
    ProjectFacts {
        id,
        slug: slug.to_owned(),
        name: slug.to_owned(),
        repository_url: None,
        github_repository: None,
        default_branch: None,
        serves_web: true,
    }
}

#[test]
fn accepts_numeric_orbit_project_id_and_enforces_mobile_opt_in() {
    let lookups_of = |p: Value| {
        let mut v = Validator::default();
        check(&mut v, PANELS, "v", &json!({"schema": 2, "items": [p]}));
        let lookups = v.take_lookups();
        (v.finish().is_ok(), lookups)
    };
    let with = |change: &dyn Fn(&mut Value)| {
        let mut p = orbit_panel();
        change(&mut p);
        p
    };

    // A numeric ID is accepted and checked against the source Project its slug names.
    let (ok, lookups) = lookups_of(with(&|p| {
        p["orbitProjectId"] = json!(7);
        p["platforms"] = json!(["desktop", "mobile"]);
    }));
    assert!(ok);
    assert_eq!(lookups.len(), 1);
    assert_eq!(lookups[0].path, "v.items.0.orbitProjectId");
    assert_eq!(lookups[0].value, "7");
    assert_eq!(
        lookups[0].reference,
        Reference::ProjectId {
            slug: "orbit".to_owned()
        }
    );
    assert!(is_source_project(Some(&project(7, "orbit")), "orbit"));

    // An ID of another Project, or of none, does not match the source Project.
    assert!(!is_source_project(Some(&project(8, "shop")), "orbit"));
    assert!(!is_source_project(None, "orbit"));
    for bad in [json!(0), json!(-1), json!("7"), json!(7.5), json!(null)] {
        assert_eq!(
            failures(
                PANELS,
                &json!({"schema": 2, "items": [with(&|p| p["orbitProjectId"] = bad.clone())]})
            ),
            ["v.items.0.orbitProjectId"],
            "{bad}"
        );
    }

    // A legacy slug-only row stays valid, desktop-only, and is checked by slug.
    let (ok, lookups) = lookups_of(orbit_panel());
    assert!(ok);
    assert_eq!(lookups[0].reference, Reference::Project);
    assert_eq!(lookups[0].path, "v.items.0.orbitProject");
    let (ok, _) = lookups_of(with(&|p| p["platforms"] = json!(["desktop"])));
    assert!(ok);
    let (ok, _) = lookups_of(with(&|p| p["platforms"] = json!([])));
    assert!(ok);

    // Mobile opt-in without a valid numeric ID is refused.
    let panels = |p: Value| json!({"schema": 2, "items": [p]});
    assert_eq!(
        failures(
            PANELS,
            &panels(with(&|p| p["platforms"] = json!(["mobile"])))
        ),
        ["v.items.0.platforms"]
    );
    assert_eq!(
        failures(
            PANELS,
            &panels(with(&|p| {
                p["platforms"] = json!(["desktop", "mobile"]);
                p["orbitProjectId"] = json!("orbit");
            }))
        ),
        ["v.items.0.orbitProjectId", "v.items.0.platforms"]
    );

    // Explicit platform declarations must be distinct, known names.
    assert_eq!(
        failures(
            PANELS,
            &panels(with(&|p| p["platforms"] = json!(["watch"])))
        ),
        ["v.items.0.platforms.0"]
    );
    assert_eq!(
        failures(
            PANELS,
            &panels(with(&|p| p["platforms"] = json!(["desktop", "desktop"])))
        ),
        ["v.items.0.platforms.1"]
    );
    assert_eq!(
        failures(PANELS, &panels(with(&|p| p["platforms"] = json!("mobile")))),
        ["v.items.0.platforms"]
    );

    // A builtin row is refused before its fields are read.
    assert_eq!(
        failures(
            PANELS,
            &panels(
                json!({"id": "files", "driver": "builtin", "orbitProjectId": 7, "platforms": ["mobile"]})
            )
        ),
        ["v.items.0.driver"]
    );
}

#[test]
fn an_orbit_panel_needs_a_web_url_or_a_loopback_or_https_dev_url() {
    let with = |change: &dyn Fn(&mut Value)| {
        let mut p = orbit_panel();
        change(&mut p);
        failures(PANELS, &json!({"schema": 2, "items": [p]}))
    };
    assert_eq!(with(&|_| {}), Vec::<String>::new());
    assert_eq!(
        with(&|p| p["url"] = json!("https://user:pw@example.com/")),
        ["v.items.0.url"]
    );
    assert_eq!(
        with(&|p| p["url"] = json!("ftp://example.com/")),
        ["v.items.0.url"]
    );
    for bad in [
        "https://:443/",
        "https:///path",
        "https://example.com:0/",
        "https://example.com:99999/",
        "https://example.com:http/",
        "https://exa%mple.com/",
        "https://[::1/",
        "https://[::1]x/",
    ] {
        assert_eq!(with(&|p| p["url"] = json!(bad)), ["v.items.0.url"], "{bad}");
    }
    for good in [
        "https://tasks.example.com:8443/a?b#c",
        "http://10.44.0.1",
        "https://[fd00::1]:443/",
        "https://shop.orbit",
    ] {
        assert_eq!(
            with(&|p| p["url"] = json!(good)),
            Vec::<String>::new(),
            "{good}"
        );
    }
    assert_eq!(
        with(&|p| p["previewUrl"] = json!("https://user@example.com/")),
        ["v.items.0.previewUrl"]
    );
    assert_eq!(
        with(&|p| {
            p.as_object_mut().unwrap().remove("url");
        }),
        ["v.items.0.url"]
    );
    let dev = |url: &str| {
        with(&|p| {
            p.as_object_mut().unwrap().remove("url");
            p["dev"] = json!({"node": "mac", "path": "/src/app", "url": url});
        })
    };
    assert_eq!(dev("http://localhost:5173/"), Vec::<String>::new());
    assert_eq!(dev("http://[::1]:8080"), Vec::<String>::new());
    assert_eq!(dev("http://127.0.0.1:5173/app/"), Vec::<String>::new());
    for good in [
        "https://tasks-status-icons.orbit.test/__orbit/vite/",
        "https://tasks-status-icons.orbit.test",
        "https://tasks.orbit.test:8443/app?x=1#top",
        "HTTPS://Tasks.Orbit.Test/",
        "https://10.44.0.1/",
        "https://[fd00::1]:443/",
        "https://[::1]/",
    ] {
        assert_eq!(dev(good), Vec::<String>::new(), "{good}");
    }
    for bad in [
        "http://localhost/",
        "http://127.0.0.1/app",
        "http://example.com:80/",
        "http://tasks.orbit.test/",
        "http://10.44.0.1:5173/",
        "http://127.0.0.1:70000/",
        "http://localhost:0/",
        "http://localhost:http/",
        "http://user@localhost:5173/",
        "https://user:pw@tasks.orbit.test/",
        "https://user@tasks.orbit.test/",
        "https://[:::]/",
        "https://[::1/",
        "https://[::1]x/",
        "https://[1.2.3.4]/",
        "https://tasks..orbit.test/",
        "https://.orbit.test/",
        "https://-tasks.orbit.test/",
        "https://tasks-.orbit.test/",
        "https://999.1.1.1/",
        "https://:443/",
        "https:///path",
        "https://tasks.orbit.test:0/",
        "https://tasks.orbit.test:65536/",
        "https://tasks.orbit.test:/",
        "https://tasks.orbit.test:https/",
        "https://exa%mple.com/",
        "ftp://tasks.orbit.test/",
        "ws://localhost:5173/",
    ] {
        assert_eq!(dev(bad), ["v.items.0.dev.url"], "{bad}");
    }
    let mut p = orbit_panel();
    p["dev"] = json!({"node": "mac", "path": "/src/app", "url": "http://example.com/"});
    let mut v = Validator::default();
    check(&mut v, PANELS, "v", &json!({"schema": 2, "items": [p]}));
    let refusal = v.finish().unwrap_err();
    assert_eq!(
        refusal.details.unwrap()["v.items.0.dev.url"],
        json!([
            "Use an HTTP loopback URL with an explicit port or an HTTPS URL, with no credentials."
        ])
    );
    assert_eq!(
        with(&|p| p["tools"] = json!([{"name": "run"}, {"name": "run"}])),
        ["v.items.0.tools.1.name"]
    );
}

#[test]
fn a_device_section_lives_under_devices_which_goes_with_its_last_type() {
    let mut settings = Map::new();
    with(
        &mut settings,
        "devices.iphone",
        json!({"schema": 1, "values": {"a": 1}}),
    );
    with(
        &mut settings,
        "devices.mac",
        json!({"schema": 1, "values": {"b": 2}}),
    );
    assert_eq!(settings["devices"].as_object().unwrap().len(), 2);
    with(&mut settings, "devices.iphone", Value::Null);
    with(&mut settings, "devices.mac", Value::Null);
    assert!(!settings.contains_key("devices"));
    with(&mut settings, APPEARANCE, json!({"mode": "dark"}));
    with(&mut settings, APPEARANCE, Value::Null);
    assert!(settings.is_empty());
}

#[test]
fn an_empty_hidden_thread_list_is_stored_as_the_canonical_empty_list() {
    let empty = json!({"schema": 1, "threads": []});
    assert_eq!(stored(SIDEBAR_HIDDEN_THREADS, Value::Null), empty);
    assert_eq!(
        stored(SIDEBAR_HIDDEN_THREADS, json!({"schema": 7, "threads": []})),
        empty
    );
    assert_eq!(stored(ATTACHED_THREADS, Value::Null), Value::Null);
}

#[test]
fn a_document_may_not_grow_past_eight_device_types_but_may_shrink() {
    let with_types = |n: usize| {
        let mut settings = Map::new();
        for i in 0..n {
            with(
                &mut settings,
                &format!("devices.d{i}x"),
                json!({"schema": 1, "values": {"a": 1}}),
            );
        }
        settings
    };
    let check = |after: usize, before: usize| {
        let mut v = Validator::default();
        check_limits(&mut v, &with_types(after), &with_types(before));
        v.finish().is_ok()
    };
    assert!(check(8, 7));
    assert!(!check(9, 8));
    assert!(check(9, 10), "a write that shrinks passes");
}

#[test]
fn a_registered_orbit_panel_names_its_current_project_binding() {
    let settings = |items: Value| -> Map<String, Value> {
        json!({"panels": {"schema": 2, "items": items}})
            .as_object()
            .unwrap()
            .clone()
    };
    let with_id = json!({"id": "shop", "driver": "orbit", "name": "Shop", "orbitProject": "shop",
        "orbitProjectId": 7, "url": "https://shop.example.com/"});
    // A legacy builtin row that a stored document still holds registers nothing.
    let document = settings(json!([
        {"id": "files", "driver": "builtin"},
        orbit_panel(),
        with_id,
        {"id": "off", "driver": "orbit", "name": "Off", "orbitProject": "off", "enabled": false,
         "url": "https://off.example.com/"},
        {"id": "bad", "driver": "orbit", "name": "Bad", "orbitProject": "bad", "orbitProjectId": "7",
         "url": "https://bad.example.com/"},
    ]));
    assert_eq!(
        registered_orbit_panel(&document, "tasks"),
        Some(RegisteredPanel {
            project_slug: "orbit".into(),
            project_id: None
        })
    );
    assert_eq!(
        registered_orbit_panel(&document, "shop"),
        Some(RegisteredPanel {
            project_slug: "shop".into(),
            project_id: Some(7)
        })
    );
    // A legacy builtin, disabled, malformed, unknown or removed panel registers nothing.
    for id in ["files", "off", "bad", "absent"] {
        assert_eq!(registered_orbit_panel(&document, id), None, "{id}");
    }
    assert_eq!(registered_orbit_panel(&settings(json!([])), "tasks"), None);
    assert_eq!(registered_orbit_panel(&Map::new(), "tasks"), None);
}

fn object(value: Value) -> Map<String, Value> {
    let Value::Object(map) = value else {
        panic!("not an object: {value}")
    };
    map
}

/// A profile stored before Conn dropped its built-in panels: legacy rows between Orbit rows, a field Conn added, a
/// theme whose `source` is `builtin`, and other written sections.
fn legacy_profile() -> (Map<String, Value>, Map<String, Value>) {
    let mut shop = orbit_panel();
    shop["id"] = json!("shop");
    shop["custom"] = json!({"kept": true});
    let settings = object(json!({
        "workspaces": [workspace()],
        "appearance": {"schema": 1, "themes": {"dark": {"id": "nord", "source": "builtin"}}},
        "panels": {"schema": 2, "items": [
            {"id": "files", "driver": "builtin", "enabled": true},
            orbit_panel(),
            {"id": "terminal", "driver": "builtin", "custom": 1},
            shop,
        ]},
    }));
    let meta = object(json!({
        "panels": {"version": 3, "updated_at": "2026-12-01T00:00:00+00:00", "updated_by": "mac"},
        "appearance": {"version": 2, "updated_at": "2026-12-02T00:00:00+00:00", "updated_by": "phone"},
    }));
    (settings, meta)
}

#[test]
fn migrating_stored_sections_drops_builtin_panels_and_keeps_the_rest() {
    let (mut settings, mut meta) = legacy_profile();
    let (original, original_meta) = legacy_profile();
    let now = "2026-12-19T12:00:00+00:00";
    assert!(drop_builtin_panels(&mut settings, &mut meta, now));

    let mut shop = orbit_panel();
    shop["id"] = json!("shop");
    shop["custom"] = json!({"kept": true});
    assert_eq!(
        settings["panels"],
        json!({"schema": 2, "items": [orbit_panel(), shop]})
    );
    for kept in ["workspaces", "appearance"] {
        assert_eq!(settings[kept], original[kept], "{kept}");
    }
    assert_eq!(
        settings["appearance"]["themes"]["dark"]["source"],
        "builtin"
    );
    assert_eq!(
        meta["panels"],
        json!({"version": 4, "updated_at": now, "updated_by": null})
    );
    assert_eq!(meta["appearance"], original_meta["appearance"]);
    assert!(passes(PANELS, &settings["panels"]));

    // Running it again changes nothing.
    let (again, again_meta) = (settings.clone(), meta.clone());
    assert!(!drop_builtin_panels(
        &mut settings,
        &mut meta,
        "2026-12-20T00:00:00+00:00"
    ));
    assert_eq!((settings, meta), (again, again_meta));
}

#[test]
fn migrating_stored_sections_leaves_an_all_builtin_panel_list_empty_and_valid() {
    let mut settings = object(json!({"panels": {"schema": 2, "items": [
        {"id": "files", "driver": "builtin"}, {"id": "git", "driver": "builtin"}
    ]}}));
    let mut meta = Map::new();
    assert!(drop_builtin_panels(&mut settings, &mut meta, "now"));
    assert_eq!(settings["panels"], json!({"schema": 2, "items": []}));
    assert!(passes(PANELS, &settings["panels"]));
    // A section never versioned before starts at 1.
    assert_eq!(
        meta["panels"],
        json!({"version": 1, "updated_at": "now", "updated_by": null})
    );
}

#[test]
fn migrating_stored_sections_without_builtin_panels_changes_nothing() {
    for document in [
        json!({}),
        json!({"workspaces": []}),
        json!({"panels": null}),
        json!({"panels": {"schema": 2, "items": []}}),
        json!({"panels": {"schema": 2, "items": [orbit_panel()]}}),
        json!({"appearance": {"schema": 1, "themes": {"dark": {"id": "nord", "source": "builtin"}}}}),
    ] {
        let mut settings = object(document);
        let before = settings.clone();
        let mut meta =
            object(json!({"panels": {"version": 2, "updated_at": "t", "updated_by": "mac"}}));
        let meta_before = meta.clone();
        assert!(!drop_builtin_panels(&mut settings, &mut meta, "now"));
        assert_eq!((settings, meta), (before, meta_before));
    }
}
