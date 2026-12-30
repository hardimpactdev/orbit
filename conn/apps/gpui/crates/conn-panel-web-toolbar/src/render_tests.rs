//! Headless renders of the bar and every panel, so a render panic or a duplicate AccessKit id
//! fails here before it reaches the live app.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use conn_theme::Tokens;
use conn_web_toolbar::model::ToolbarData;
use gpui_kit::TestSupportExt as _;
use gpui_kit::prelude::*;
use gpui_kit::test::{TestEventExt as _, TestQueryExt as _, TestWindowExt as _};
use gpui_kit::{
    AnyWindowHandle, Bounds, Context, Entity, MouseButton, Pixels, Point, TestAppContext, Window,
    WindowBounds, WindowOptions, canvas, div, point, px, size,
};
use serde_json::{Value, json};

use super::{PanelId, WebToolbar, WebToolbarEvent};
use conn_ui::theme::apply_kit_theme;

fn data(value: Value) -> ToolbarData {
    match value {
        Value::Object(map) => map,
        _ => ToolbarData::new(),
    }
}

pub(crate) fn payload() -> ToolbarData {
    data(json!({
        "request_id": "r1",
        "profiler": {
            "total_wall_time": { "formattedValue": "41ms", "value": 41.27 },
            "total_allocated_memory": { "formattedValue": "12 MB", "value": 12582912 },
            "total_real_memory": { "formattedValue": "14 MB", "value": 14680064 },
            "stages": [
                { "label": "Bootstrapping", "color": "#FC3D46", "wall_time": { "measurement": { "value": 8.28 } },
                  "memory_real_delta": { "measurement": { "value": 2048 } } },
                { "label": "Controller", "color": "#64BAFF", "wall_time": { "measurement": { "value": 20 } },
                  "memory_real_delta": { "measurement": { "value": 26368 } } }
            ]
        },
        "request": {
            "method": "GET", "uri": "/posts", "route_name": "posts.index", "route_uri": "posts",
            "controller_action": "App\\Http\\Controllers\\PostController@index",
            "ip_address": "127.0.0.1", "is_inertia": true,
            "headers": { "accept": ["text/html"] },
            "middleware": [{ "class": "App\\Http\\Middleware\\Authenticate" }]
        },
        "response": {
            "status_code": 200, "size": "9.97 KB", "content_type": "text/html",
            "headers": { "content-type": ["text/html"] },
            "cookies": [{ "name": "session", "value": "abc", "path": "/", "secure": true, "http_only": true }]
        },
        "inertia": {
            "component": "Posts/Index", "version": "2.0",
            "props": { "posts": [{ "id": 1 }], "flag": true }
        },
        "queries": {
            "databases": [{ "driver": "mysql", "name": "app" }],
            "queries": [
                { "sql": "select * from `posts` where id = 1", "duration": 1.5, "is_duplicate": true,
                  "offset": 0.0, "percentage": 0.4, "file": "app/Models/Post.php", "line": 10, "bindings": [] },
                { "sql": "select count(*) from users", "duration": 4.5, "is_slow": true,
                  "offset": 0.4, "percentage": 0.6 }
            ]
        },
        "models": [{ "model": "App\\Models\\Post", "retrieved": 3, "created": 1 }],
        "framework": { "name": "Laravel", "version": "12.1.0", "environment": "local", "debug": true },
        "php": {
            "version": "8.4.1", "sapi": "fpm-fcgi", "memory_limit": "128M", "max_execution_time": "30",
            "settings": { "post_max_size": "8M", "display_errors": "1", "error_reporting": "22527" },
            "opcache": { "enabled": true, "hit_rate": 99.5, "memory_used": 1048576, "memory_free": 2097152 },
            "extensions": ["json", "mbstring"],
            "fpm": { "pool": "www", "active_processes": 2, "idle_processes": 3, "listen_queue": 0,
                     "settings": { "pm": "dynamic", "pm.max_children": "10" } }
        }
    }))
}

pub(crate) fn mount(cx: &mut TestAppContext) -> (AnyWindowHandle, Entity<WebToolbar>) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        let theme = conn_theme::theme_by_id("dark-ocean").expect("built-in theme");
        let tokens = Tokens::derive(&theme);
        apply_kit_theme(&tokens, cx);
        gpui_kit::open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                    Point::default(),
                    size(px(1000.0), px(800.0)),
                ))),
                ..Default::default()
            },
            cx,
            |window, cx| {
                window.activate_window();
                cx.new(|cx| {
                    let mut bar = WebToolbar::new(
                        tokens,
                        Rc::new(RefCell::new(None)),
                        Rc::new(Cell::new(Some(conn_web::Rect {
                            x: 0.0,
                            y: 0.0,
                            width: 1000.0,
                            height: 700.0,
                        }))),
                        cx,
                    );
                    bar.orbit.offline_for_test();
                    bar
                })
            },
        )
        .expect("window opens")
    })
}

pub(crate) fn has(cx: &mut TestAppContext, window: AnyWindowHandle, label: &str) -> bool {
    cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        window.try_find_by_label(label).is_some()
    })
    .unwrap_or(false)
}

/// A panel with a page over a bar, `width` wide: how Browser and the API panel host it.
struct DockHost {
    bar: Entity<WebToolbar>,
    area: Rc<Cell<Option<conn_web::Rect>>>,
    width: f32,
    /// Where the page was pressed, from its own corner.
    pressed: Vec<(f32, f32)>,
    renders: usize,
}

impl Render for DockHost {
    fn render(&mut self, _: &mut Window, cx: &mut Context<'_, Self>) -> impl IntoElement {
        self.renders += 1;
        let area = self.area.clone();
        let bar = self
            .bar
            .read(cx)
            .is_visible()
            .then(|| WebToolbar::element(&self.bar, cx));
        div()
            .flex()
            .flex_col()
            .w(px(self.width))
            .h(px(600.0))
            .child(
                div()
                    .id("page")
                    .test_support()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|host, event: &gpui_kit::MouseDownEvent, _, _| {
                            let page = host.area.get().expect("page bounds");
                            host.pressed.push((
                                f32::from(event.position.x) - page.x,
                                f32::from(event.position.y) - page.y,
                            ));
                        }),
                    )
                    .child(
                        canvas(
                            move |bounds, _, _| {
                                area.set(Some(conn_web::Rect {
                                    x: f32::from(bounds.origin.x),
                                    y: f32::from(bounds.origin.y),
                                    width: f32::from(bounds.size.width),
                                    height: f32::from(bounds.size.height),
                                }));
                            },
                            |_, (), _, _| {},
                        )
                        .absolute()
                        .inset_0(),
                    ),
            )
            .children(bar)
    }
}

/// A mounted [`DockHost`] and its docked bar.
struct Dock {
    window: AnyWindowHandle,
    host: Entity<DockHost>,
    bar: Entity<WebToolbar>,
}

impl Dock {
    fn mount(cx: &mut TestAppContext) -> Self {
        let dock = cx.update(|cx| {
            gpui_kit::init(cx);
            let theme = conn_theme::theme_by_id("dark-ocean").expect("built-in theme");
            let tokens = Tokens::derive(&theme);
            apply_kit_theme(&tokens, cx);
            let area = Rc::new(Cell::new(None));
            let bar = cx.new(|cx| {
                let view = Rc::new(RefCell::new(None));
                let mut bar = WebToolbar::new(tokens, view, area.clone(), cx).docked();
                bar.orbit.panic_on_hub_for_test();
                bar.height_path =
                    std::env::temp_dir().join(format!("conn-dock-{}.json", cx.entity_id()));
                bar.resize.preferred = 384.0;
                bar
            });
            let shown = bar.clone();
            let (window, host) = gpui_kit::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                        Point::default(),
                        size(px(1000.0), px(800.0)),
                    ))),
                    ..Default::default()
                },
                cx,
                |window, cx| {
                    window.activate_window();
                    cx.new(|_| DockHost {
                        bar: shown,
                        area,
                        width: 900.0,
                        pressed: Vec::new(),
                        renders: 0,
                    })
                },
            )
            .expect("window opens");
            Self { window, host, bar }
        });
        // The window's activation resets the pointer: have it behind us.
        cx.run_until_parked();
        dock
    }

    fn draw<R>(
        &self,
        cx: &mut TestAppContext,
        f: impl FnOnce(&mut Window, &mut gpui_kit::App) -> R,
    ) -> R {
        cx.update_window(self.window, |_, window, cx| {
            window.render_frame(cx);
            f(window, cx)
        })
        .expect("the window is open")
    }

    fn resize(&self, cx: &mut TestAppContext, width: f32) {
        cx.update(|cx| {
            self.host.update(cx, |host, cx| {
                host.width = width;
                cx.notify();
            });
        });
    }

    fn bounds(&self, cx: &mut TestAppContext, id: &str) -> Option<Bounds<Pixels>> {
        let id = gpui_kit::SharedString::from(id.to_owned());
        self.draw(cx, |window, _| window.try_find(id).map(|el| el.bounds()))
    }

    fn item(&self, cx: &mut TestAppContext, id: PanelId) -> Option<Bounds<Pixels>> {
        self.bounds(cx, &format!("laravel-toolbar-item-{}", id.key()))
    }

    fn click(&self, cx: &mut TestAppContext, id: PanelId) {
        let id = gpui_kit::SharedString::from(format!("laravel-toolbar-item-{}", id.key()));
        self.draw(cx, |window, cx| window.click(id, cx));
    }

    /// Moves the pointer and lets the hover delays pass.
    fn point_at(&self, cx: &mut TestAppContext, at: Point<Pixels>) {
        self.draw(cx, |window, cx| window.pointer_move(at, None, cx));
        // The delay starts once its task ran.
        cx.run_until_parked();
        cx.executor()
            .advance_clock(std::time::Duration::from_millis(150));
        cx.run_until_parked();
    }

    /// Presses the page at `at`; the presses it got so far, from its own corner.
    fn press(&self, cx: &mut TestAppContext, at: Point<Pixels>) -> Vec<(f32, f32)> {
        self.draw(cx, |window, cx| {
            window.pointer_move(at, None, cx);
            window.pointer_down(at, MouseButton::Left, cx);
            window.pointer_up(at, MouseButton::Left, cx);
        });
        cx.read(|cx| self.host.read(cx).pressed.clone())
    }
}

const METRICS: [PanelId; 4] = [
    PanelId::Timings,
    PanelId::Memory,
    PanelId::Database,
    PanelId::Models,
];

#[gpui_kit::test]
fn the_bar_shows_the_page_request_and_its_counters(cx: &mut TestAppContext) {
    let (window, bar) = mount(cx);
    assert!(
        !has(cx, window, "Timings"),
        "nothing to show before the page reports"
    );
    cx.update(|cx| {
        bar.update(cx, |bar, cx| {
            bar.on_page_data(Some(payload()), "http://x/", cx)
        })
    });
    for label in [
        "Requests on this page",
        "Request details",
        "Timings",
        "Memory",
        "Database queries",
        "Eloquent models",
    ] {
        assert!(has(cx, window, label), "{label}");
    }

    // Docked under a page, with a route no bar has room for.
    let dock = Dock::mount(cx);
    let mut long = payload_value();
    long["request"]["route_name"] =
        json!("admin.catalogue.books.editions.reviews.moderation.index");
    let long = data(long);
    cx.update(|cx| {
        dock.bar.update(cx, |bar, cx| {
            bar.on_page_data(Some(long), "https://dock.test/", cx);
        });
    });
    let mut shown = Vec::new();
    let mut routes = Vec::new();
    for width in [900.0, 672.0, 671.0, 520.0, 440.0, 399.0, 360.0, 300.0] {
        dock.resize(cx, width);
        let bar = dock.bounds(cx, "laravel-toolbar-bar").expect("the bar");
        assert_eq!(bar.size, size(px(width), px(37.0)), "{width}");
        assert_eq!(bar.bottom(), px(600.0), "{width}");
        assert_eq!(
            dock.item(cx, PanelId::Environment).is_some(),
            width >= 672.0,
            "{width}: the versions"
        );
        let metrics = METRICS.map(|id| dock.item(cx, id));
        let count = metrics.iter().flatten().count();
        assert!(
            metrics[..count].iter().all(Option::is_some),
            "{width}: the last metric goes first"
        );
        // Whatever is there is whole and in the bar, Orbit at every width.
        let request = dock.item(cx, PanelId::Request).expect("the request");
        let orbit = dock.item(cx, PanelId::Orbit).expect("Orbit");
        assert_eq!(orbit.size, size(px(24.0), px(24.0)), "{width}");
        let mut end = bar.left();
        let row = [dock.item(cx, PanelId::Requests), Some(request)]
            .into_iter()
            .chain(metrics)
            .chain([Some(orbit), dock.item(cx, PanelId::Environment)]);
        for item in row.flatten() {
            assert!(
                item.left() >= end + px(2.0),
                "{width}: {item:?} after {end}"
            );
            assert_eq!(item.top(), bar.top() + px(7.0), "{width}");
            assert_eq!(item.size.height, px(24.0), "{width}");
            end = item.right();
        }
        assert_eq!(end, bar.right() - px(6.0), "{width}: the bar is full");
        shown.push(count);
        routes.push(request.size.width);
    }
    assert_eq!(shown[0], 4, "{shown:?}");
    // The versions leave at 672px and make room for what they pushed out.
    assert!(shown[2] >= shown[1], "{shown:?}");
    assert!(shown[2..].is_sorted_by(|a, b| a >= b), "{shown:?}");
    assert!(shown[6] < 4, "{shown:?}");
    assert_eq!(routes[2], routes[3], "a route has at most 18 characters");
    assert!(routes[5] < routes[4], "and 12 in a narrow bar: {routes:?}");

    // Narrow, Orbit opens on hover and stays on a click, without asking the Hub.
    dock.resize(cx, 360.0);
    let orbit = dock.item(cx, PanelId::Orbit).expect("Orbit").center();
    let request = dock.item(cx, PanelId::Request).expect("a request").center();
    let page = point(px(180.0), px(40.0));
    dock.point_at(cx, orbit);
    assert!(has(cx, dock.window, "orbit panel"), "hovered");
    dock.point_at(cx, page);
    assert!(!has(cx, dock.window, "orbit panel"), "left");
    dock.click(cx, PanelId::Orbit);
    let sheet = dock.bounds(cx, "laravel-toolbar-sheet").expect("a flyout");
    let load = dock
        .bounds(cx, "laravel-toolbar-orbit-load")
        .expect("its button");
    assert!(load.right() < sheet.right(), "{load:?} in {sheet:?}");
    dock.point_at(cx, request);
    assert!(has(cx, dock.window, "request panel"), "over the pinned one");
    let sheet = dock.bounds(cx, "laravel-toolbar-sheet").expect("a flyout");
    // The pointer crosses the bar's edge on its way, faster than the delay.
    let edge = point(request.x, sheet.bottom() + px(3.0));
    dock.draw(cx, |window, cx| window.pointer_move(edge, None, cx));
    dock.point_at(cx, sheet.center());
    assert!(has(cx, dock.window, "request panel"), "kept by the pointer");
    dock.point_at(cx, page);
    assert!(
        has(cx, dock.window, "orbit panel"),
        "the pinned one is back"
    );

    // The flyout is in line with the containers, right over the bar, and keeps its height.
    let bar = dock.bounds(cx, "laravel-toolbar-bar").expect("the bar");
    let sheet = dock.bounds(cx, "laravel-toolbar-sheet").expect("a flyout");
    assert_eq!(sheet.left(), bar.left() + px(4.0));
    assert_eq!(sheet.right(), bar.right() - px(4.0));
    assert_eq!(sheet.bottom(), bar.top());
    assert_eq!(sheet.size.height, px(384.0));
    dock.draw(cx, |window, cx| {
        let grip = sheet.origin + point(px(100.0), px(20.0));
        window.drag(grip, grip - point(px(0.0), px(40.0)), cx);
    });
    let sheet = dock.bounds(cx, "laravel-toolbar-sheet").expect("a flyout");
    assert_eq!(sheet.size.height, px(424.0));
    let path = cx.read(|cx| dock.bar.read(cx).height_path.clone());
    assert_eq!(
        super::read_panel_height(&path),
        424.0,
        "the height is saved"
    );
    std::fs::remove_file(&path).expect("the saved height");
    dock.draw(cx, |window, cx| {
        let grip = sheet.origin + point(px(100.0), px(20.0));
        window.drag(grip, point(grip.x, px(1.0)), cx);
    });
    let sheet = dock.bounds(cx, "laravel-toolbar-sheet").expect("a flyout");
    assert_eq!(sheet.top(), px(4.0), "4px of the page stay above it");
    std::fs::remove_file(&path).expect("the saved height");

    // What a query asks for still leaves the bar as an event.
    let seen = Rc::new(RefCell::new(Vec::new()));
    let sink = seen.clone();
    cx.update(|cx| {
        cx.subscribe(&dock.bar, move |_, event: &WebToolbarEvent, _| {
            sink.borrow_mut().push(event.clone());
        })
        .detach();
        dock.bar.update(cx, |bar, cx| {
            bar.set_project_root(Some("/srv/app".into()), cx);
            bar.toggle(PanelId::Database, cx);
        });
    });
    dock.draw(cx, |window, cx| {
        window.click("source-query.0", cx);
        window.click("open-query-0", cx);
    });
    assert_eq!(
        &*seen.borrow(),
        &[
            WebToolbarEvent::OpenSource {
                file: "app/Models/Post.php".to_owned(),
                line: Some(10),
            },
            WebToolbarEvent::OpenQuery("select * from `posts` where id = 1".to_owned()),
        ]
    );

    // An open panel follows the width it is given at once, with nothing else to redraw it.
    cx.update(|cx| {
        dock.bar
            .update(cx, |bar, cx| bar.toggle(PanelId::Requests, cx))
    });
    for (width, wide) in [(900.0, true), (360.0, false), (900.0, true)] {
        dock.resize(cx, width);
        cx.run_until_parked();
        let column = cx
            .update_window(dock.window, |_, window, _| {
                window.try_find("sort-requests-component").is_some()
            })
            .expect("window");
        assert_eq!(column, wide, "{width}");
    }
}

#[gpui_kit::test]
fn every_panel_renders_with_a_payload(cx: &mut TestAppContext) {
    let (window, bar) = mount(cx);
    cx.update(|cx| {
        bar.update(cx, |bar, cx| {
            bar.on_page_data(Some(payload()), "http://x/", cx)
        })
    });
    for (panel, label) in [
        (PanelId::Requests, "requests panel"),
        (PanelId::Request, "request panel"),
        (PanelId::Timings, "timings panel"),
        (PanelId::Memory, "memory panel"),
        (PanelId::Database, "database panel"),
        (PanelId::Models, "models panel"),
        (PanelId::Environment, "environment panel"),
        (PanelId::Orbit, "orbit panel"),
    ] {
        cx.update(|cx| bar.update(cx, |bar, cx| bar.toggle(panel, cx)));
        assert!(has(cx, window, label), "{label}");
        cx.update(|cx| bar.update(cx, |bar, cx| bar.toggle(panel, cx)));
    }
}

#[gpui_kit::test]
fn the_request_panel_tabs_and_the_environment_tabs_render(cx: &mut TestAppContext) {
    use super::panels::EnvironmentTab;
    use super::requests::RequestTab;
    let (window, bar) = mount(cx);
    cx.update(|cx| {
        bar.update(cx, |bar, cx| {
            bar.on_page_data(Some(payload()), "http://x/", cx)
        })
    });
    cx.update(|cx| bar.update(cx, |bar, cx| bar.toggle(PanelId::Request, cx)));
    for tab in [
        RequestTab::Props,
        RequestTab::Request,
        RequestTab::Response,
        RequestTab::Cookies,
        RequestTab::Route,
    ] {
        cx.update(|cx| bar.update(cx, |bar, _| bar.request_tab = tab));
        assert!(has(cx, window, "Route"), "{tab:?}");
    }
    cx.update(|cx| {
        bar.update(cx, |bar, cx| {
            bar.toggle(PanelId::Request, cx);
            bar.toggle(PanelId::Environment, cx);
        });
    });
    for tab in [
        EnvironmentTab::Php,
        EnvironmentTab::Fpm,
        EnvironmentTab::Framework,
    ] {
        cx.update(|cx| bar.update(cx, |bar, _| bar.env_tab = tab));
        assert!(has(cx, window, "PHP"), "{tab:?}");
    }
}

#[gpui_kit::test]
fn a_page_without_data_clears_the_bar(cx: &mut TestAppContext) {
    let (window, bar) = mount(cx);
    cx.update(|cx| {
        bar.update(cx, |bar, cx| {
            bar.on_page_data(Some(payload()), "http://x/", cx)
        })
    });
    assert!(has(cx, window, "Timings"));
    cx.update(|cx| bar.update(cx, |bar, cx| bar.on_page_data(None, "http://x/other", cx)));
    assert!(!has(cx, window, "Timings"));
    assert!(!cx.update(|cx| bar.read(cx).is_visible()));
}

#[gpui_kit::test]
fn open_in_database_emits_the_query_with_its_bindings(cx: &mut TestAppContext) {
    let (_window, bar) = mount(cx);
    let seen = Rc::new(RefCell::new(Vec::new()));
    let sink = seen.clone();
    cx.update(|cx| {
        cx.subscribe(&bar, move |_, event: &WebToolbarEvent, _| {
            sink.borrow_mut().push(event.clone());
        })
        .detach();
        bar.update(cx, |bar, cx| bar.open_query("select 1".to_owned(), cx));
    });
    assert_eq!(
        &*seen.borrow(),
        &[WebToolbarEvent::OpenQuery("select 1".to_owned())]
    );
}

#[gpui_kit::test]
fn a_source_link_asks_for_the_files_panel_only_inside_the_project(cx: &mut TestAppContext) {
    let (_window, bar) = mount(cx);
    let seen = Rc::new(RefCell::new(Vec::new()));
    let sink = seen.clone();
    cx.update(|cx| {
        cx.subscribe(&bar, move |_, event: &WebToolbarEvent, _| {
            sink.borrow_mut().push(event.clone());
        })
        .detach();
        bar.update(cx, |bar, cx| {
            // No project root yet: nothing opens and no link is clickable.
            assert!(!bar.can_open_source());
            assert_eq!(bar.source_link_target("app/X.php", Some(4)), None);
            bar.open_source("app/X.php:4", cx);
            // A root on another machine (an Orbit container) need not exist on this Mac.
            bar.set_project_root(Some("/home/orbit/workspaces/app".into()), cx);
            assert!(bar.can_open_source());
            assert_eq!(
                bar.source_link_target("/home/orbit/workspaces/app/app/X.php", Some(4))
                    .as_deref(),
                Some("/home/orbit/workspaces/app/app/X.php:4")
            );
            assert_eq!(bar.source_link_target("/etc/passwd", Some(1)), None);
            assert_eq!(bar.source_link_target("../secret.php", None), None);
            bar.open_source("/home/orbit/workspaces/app/app/X.php:4", cx);
            bar.open_source("resources/js/Pages/Home.vue", cx);
            bar.open_source("/etc/passwd:1", cx);
            bar.open_source("../../etc/passwd", cx);
        });
    });
    assert_eq!(
        &*seen.borrow(),
        &[
            WebToolbarEvent::OpenSource {
                file: "app/X.php".to_owned(),
                line: Some(4),
            },
            WebToolbarEvent::OpenSource {
                file: "resources/js/Pages/Home.vue".to_owned(),
                line: None,
            },
        ]
    );
}

#[gpui_kit::test]
fn the_orbit_panel_renders_every_tab_for_a_known_instance(cx: &mut TestAppContext) {
    use conn_web_toolbar::orbit::{
        Dependency, OrbitDependencies, OrbitPage, OrbitProcess, ProcessStatus,
    };

    use super::orbit::{OrbitState, OrbitTab};
    let (window, bar) = mount(cx);
    cx.update(|cx| {
        bar.update(cx, |bar, cx| {
            bar.on_page_data(Some(payload()), "http://x/", cx)
        })
    });
    assert!(
        !has(cx, window, "Orbit"),
        "no Orbit entry for a host Orbit cannot serve"
    );
    cx.update(|cx| {
        bar.update(cx, |bar, cx| {
            bar.on_page_data(Some(payload()), "https://dlf.test/", cx)
        })
    });
    let process = |id, name: &str, status| OrbitProcess {
        id,
        name: name.to_owned(),
        command: Some("vp dev".to_owned()),
        status,
        cpu: Some(1.5),
        memory_bytes: Some(2048.0),
    };
    cx.update(|cx| {
        bar.update(cx, |bar, cx| {
            bar.orbit.state = OrbitState::Ready {
                page: OrbitPage {
                    domain: "dlf.test".to_owned(),
                    instance_id: 27,
                    node_name: Some("beast".to_owned()),
                },
                error: Some("Could not stop queue: refused".to_owned()),
            };
            bar.orbit.set_processes_for_test(vec![
                process(1, "vite", ProcessStatus::Running),
                process(2, "queue", ProcessStatus::Crashed),
                process(3, "cache", ProcessStatus::Unknown),
            ]);
            bar.orbit.set_dependencies_for_test(OrbitDependencies {
                composer: Some(vec![Dependency {
                    id: "laravel/framework".to_owned(),
                    name: "laravel/framework".to_owned(),
                    version: "12.1.0".to_owned(),
                    constraint: Some("^12".to_owned()),
                    development: false,
                }]),
                javascript: None,
                package_manager: Some("bun".to_owned()),
                composer_error: None,
                javascript_error: None,
            });
            bar.toggle(PanelId::Orbit, cx);
        });
    });
    assert!(has(cx, window, "Orbit"), "the bar item");
    assert!(has(cx, window, "orbit panel"));
    for tab in [
        OrbitTab::Processes,
        OrbitTab::Logs,
        OrbitTab::Composer,
        OrbitTab::Javascript,
        OrbitTab::Instance,
    ] {
        cx.update(|cx| bar.update(cx, |bar, _| bar.orbit.tab = tab));
        assert!(has(cx, window, "orbit panel"), "{tab:?}");
    }
    cx.update(|cx| bar.update(cx, |bar, _| bar.orbit.tab = OrbitTab::Processes));
    assert!(has(cx, window, "Stop vite"));
    assert!(has(cx, window, "Start queue"));
    assert!(has(cx, window, "Restart cache"));
    assert!(has(cx, window, "Start all"));
}

fn base64_json(value: &Value) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let bytes = value.to_string().into_bytes();
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let n = chunk
            .iter()
            .enumerate()
            .fold(0u32, |acc, (i, b)| acc | (u32::from(*b) << (16 - 8 * i)));
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(char::from(TABLE[((n >> (18 - 6 * i)) & 63) as usize]));
            } else {
                out.push('=');
            }
        }
    }
    out
}

#[gpui_kit::test]
fn an_api_response_with_toolbar_headers_shows_the_bar_under_the_response(cx: &mut TestAppContext) {
    use conn_api_client::store::ApiRequestDraft;
    use conn_api_client::{ApiHeader, ApiResponse, BodyEncoding};
    let (window, bar) = mount(cx);
    let draft = ApiRequestDraft {
        method: "GET".to_owned(),
        url: "https://app.test/api/posts".to_owned(),
        ..ApiRequestDraft::new(None)
    };
    let response = |headers| ApiResponse {
        error: None,
        status: 200,
        status_text: "OK".to_owned(),
        url: "https://app.test/api/posts".to_owned(),
        headers,
        body: String::new(),
        body_encoding: BodyEncoding::Text,
        size: 0,
        truncated: false,
        duration_ms: 1.0,
    };
    // A response with no toolbar data changes nothing.
    cx.update(|cx| {
        bar.update(cx, |bar, cx| {
            bar.receive_api_response(&draft, &response(Vec::new()), cx)
        })
    });
    assert!(!cx.update(|cx| bar.read(cx).is_visible()));
    cx.update(|cx| {
        bar.update(cx, |bar, cx| {
            bar.set_tab_key("api:project", cx);
            bar.receive_api_response(
                &draft,
                &response(vec![ApiHeader::new(
                    "x-toolbar",
                    base64_json(&payload_value()),
                )]),
                cx,
            );
        });
    });
    assert!(cx.update(|cx| bar.read(cx).is_visible()));
    assert!(has(cx, window, "Timings"));
    // A host that does not dock it has the bar as it was.
    let undocked = |cx: &mut TestAppContext, id: &'static str| {
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            window.find(id).bounds()
        })
        .expect("window")
    };
    let row = undocked(cx, "laravel-toolbar-bar");
    assert_eq!(row.size.height, px(48.0));
    let requests = undocked(cx, "laravel-toolbar-item-requests");
    assert_eq!(requests.origin, point(px(10.0), px(12.5)));
    // Another project's tab starts empty.
    cx.update(|cx| bar.update(cx, |bar, cx| bar.set_tab_key("api:other", cx)));
    assert!(!cx.update(|cx| bar.read(cx).is_visible()));

    // Docked, the API panel has one bar under the response, and none before it has data.
    let dock = Dock::mount(cx);
    dock.resize(cx, 500.0);
    assert_eq!(dock.bounds(cx, "laravel-toolbar-bar"), None);
    cx.update(|cx| {
        dock.bar.update(cx, |bar, cx| {
            bar.set_tab_key("api:project", cx);
            bar.receive_api_response(
                &draft,
                &response(vec![ApiHeader::new(
                    "x-toolbar",
                    base64_json(&payload_value()),
                )]),
                cx,
            );
        });
    });
    let bars = dock.draw(cx, |window, _| {
        window
            .find_all_by_label("Laravel toolbar")
            .iter()
            .map(|bar| bar.bounds())
            .collect::<Vec<_>>()
    });
    let page = dock.bounds(cx, "page").expect("the response");
    assert_eq!(bars.len(), 1);
    assert_eq!(bars[0].size, size(px(500.0), px(37.0)));
    assert_eq!(bars[0].top(), page.bottom());
    assert!(dock.item(cx, PanelId::Orbit).is_some());
}

fn payload_value() -> Value {
    Value::Object(payload())
}

// ─── php-data-bridge v0.3.1 fixtures, with the Orbit Hub unavailable ─────

/// The bar can be off screen when the button goes up, as after a switch of tabs, so it sees no
/// release. The next move with no button ends the resize, and a later drag elsewhere is not its own.
#[gpui_kit::test]
fn a_resize_ends_when_its_release_was_not_seen(cx: &mut TestAppContext) {
    let dock = Dock::mount(cx);
    cx.update(|cx| {
        dock.bar.update(cx, |bar, cx| {
            bar.on_page_update(data(json!({ "request_id": "r1", "profiler": {} })), cx);
            bar.toggle(PanelId::Orbit, cx);
        });
    });
    let sheet = dock.bounds(cx, "laravel-toolbar-sheet").expect("a flyout");
    let grip = sheet.origin + point(px(100.0), px(20.0));
    let above = grip - point(px(0.0), px(40.0));
    dock.draw(cx, |window, cx| {
        window.pointer_move(grip, None, cx);
        window.pointer_down(grip, MouseButton::Left, cx);
    });
    assert!(cx.read(|cx| dock.bar.read(cx).drag.is_some()), "it runs");
    dock.draw(cx, |window, cx| window.pointer_move(above, None, cx));
    assert!(cx.read(|cx| dock.bar.read(cx).drag.is_none()), "it ended");
    dock.draw(cx, |window, cx| {
        window.pointer_move(above, Some(MouseButton::Left), cx);
    });
    assert_eq!(dock.bounds(cx, "laravel-toolbar-sheet"), Some(sheet));
    let path = cx.read(|cx| dock.bar.read(cx).height_path.clone());
    let _ = std::fs::remove_file(path);
}

mod bridge {
    use super::*;
    use conn_web::ToolbarResponse;

    macro_rules! fixture {
        ($name:literal) => {
            include_str!(concat!(
                "../../conn-web-toolbar/tests/fixtures/php-data-bridge-v0.3.1/",
                $name,
                ".json"
            ))
        };
    }

    fn load(text: &str) -> Value {
        serde_json::from_str(text).expect("fixture json")
    }

    fn url(fixture: &Value) -> String {
        fixture["request"]["url"].as_str().expect("url").to_owned()
    }

    fn header(fixture: &Value, name: &str) -> Option<String> {
        fixture["response"]["headers"]
            .as_array()?
            .iter()
            .find(|pair| pair[0].as_str() == Some(name))
            .and_then(|pair| pair[1].as_str())
            .map(str::to_owned)
    }

    /// The response as the browser reads it natively.
    fn native(fixture: &Value, document: bool) -> ToolbarResponse {
        ToolbarResponse {
            document,
            method: fixture["request"]["method"]
                .as_str()
                .unwrap_or("GET")
                .to_owned(),
            url: url(fixture),
            full: header(fixture, "x-toolbar"),
            summary: header(fixture, "x-toolbar-summary"),
        }
    }

    /// `window.__LARAVEL_TOOLBAR_DATA__` of an inline page.
    fn inline(fixture: &Value) -> ToolbarData {
        const MARK: &str = "window.__LARAVEL_TOOLBAR_DATA__=";
        let body = fixture["response"]["body"].as_str().expect("body");
        let start = body.find(MARK).expect("inline data") + MARK.len();
        serde_json::Deserializer::from_str(&body[start..])
            .into_iter::<ToolbarData>()
            .next()
            .expect("object")
            .expect("json")
    }

    /// The `raw` payload of a large fixture's same-origin details reply.
    fn details(fixture: &Value) -> (String, ToolbarData) {
        let id = fixture["details"]["request"]["url"]
            .as_str()
            .and_then(|u| u.rsplit('/').next())
            .expect("id")
            .to_owned();
        let body: Value = serde_json::from_str(
            fixture["details"]["response"]["body"]
                .as_str()
                .expect("body"),
        )
        .expect("details json");
        (id, data(body["raw"].clone()))
    }

    /// A page load as the browser panel reports it: load start, the document's headers, then
    /// DOMContentLoaded with the inline data or without. The Orbit entry makes no request of its
    /// own: with the Hub fake armed, any eager lookup would panic here.
    fn load_page(
        cx: &mut TestAppContext,
        bar: &Entity<WebToolbar>,
        fixture: &Value,
        inline_data: Option<ToolbarData>,
    ) {
        let response = native(fixture, true);
        let page = url(fixture);
        cx.update(|cx| {
            bar.update(cx, |bar, cx| {
                bar.on_response(response, cx);
                bar.on_load_start(cx);
                bar.on_page_data(inline_data, &page, cx);
            });
        });
    }

    /// The bar as mounted, with a Hub client that panics on any use.
    fn mount_without_hub(cx: &mut TestAppContext) -> (AnyWindowHandle, Entity<WebToolbar>) {
        let (window, bar) = mount(cx);
        cx.update(|cx| bar.update(cx, |bar, _| bar.orbit.panic_on_hub_for_test()));
        (window, bar)
    }

    fn bars(cx: &mut TestAppContext, window: AnyWindowHandle) -> usize {
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            window.find_all_by_label("Laravel toolbar").len()
        })
        .unwrap_or(0)
    }

    fn shown(cx: &mut TestAppContext, bar: &Entity<WebToolbar>) -> (Option<String>, usize, bool) {
        cx.update(|cx| {
            let bar = bar.read(cx);
            let tab = bar.store.tab(super::super::PAGE_TAB);
            (
                tab.and_then(|t| t.current_id.clone()),
                tab.map_or(0, |t| t.history.len()),
                tab.and_then(|t| t.shown_data()).is_some(),
            )
        })
    }

    #[gpui_kit::test]
    fn every_v031_response_kind_shows_one_bar_without_the_hub(cx: &mut TestAppContext) {
        let (window, bar) = mount_without_hub(cx);
        for (html, inline_page, xhr, large, framework) in [
            (
                fixture!("laravel-html"),
                fixture!("laravel-inline"),
                fixture!("laravel-xhr"),
                fixture!("laravel-large"),
                "Laravel and PHP",
            ),
            (
                fixture!("symfony-html"),
                fixture!("symfony-inline"),
                fixture!("symfony-xhr"),
                fixture!("symfony-large"),
                "Symfony and PHP",
            ),
        ] {
            // Ordinary HTML with a policy: the header payload.
            let html = load(html);
            load_page(cx, &bar, &html, None);
            assert_eq!(bars(cx, window), 1);
            assert!(has(cx, window, "Timings"), "{framework}: html");
            assert!(has(cx, window, framework), "{framework}: html");
            // XHR on that page: relayed from its header.
            let xhr = load(xhr);
            cx.update(|cx| bar.update(cx, |bar, cx| bar.on_response(native(&xhr, false), cx)));
            assert_eq!(shown(cx, &bar).1, 2, "{framework}: page and xhr");
            assert_eq!(bars(cx, window), 1);

            // Inline page: the page reports, and its XHR shows once though the browser also
            // reads the header.
            let inline_page = load(inline_page);
            load_page(cx, &bar, &inline_page, Some(inline(&inline_page)));
            assert_eq!(shown(cx, &bar).1, 1, "{framework}: inline starts over");
            let ToolbarResponse { full, .. } = native(&xhr, false);
            let update = data(
                serde_json::from_slice(&base64_decode(full.as_deref().expect("full")))
                    .expect("json"),
            );
            cx.update(|cx| {
                bar.update(cx, |bar, cx| {
                    bar.on_page_update(update.clone(), cx);
                    bar.on_response(native(&xhr, false), cx);
                    bar.on_page_update(update, cx);
                });
            });
            assert_eq!(shown(cx, &bar).1, 2, "{framework}: inline xhr once");
            assert!(has(cx, window, framework), "{framework}: inline");
            assert_eq!(bars(cx, window), 1);

            // Over 32 KiB: the summary row, then the same-origin details.
            let large = load(large);
            load_page(cx, &bar, &large, None);
            let (current, rows, loaded) = shown(cx, &bar);
            assert_eq!((rows, loaded), (1, false), "{framework}: row only");
            assert!(has(cx, window, "Request details"));
            assert!(!has(cx, window, "Timings"), "{framework}: no payload yet");
            let (id, raw) = details(&large);
            assert_eq!(current.as_deref(), Some(id.as_str()));
            cx.update(|cx| bar.update(cx, |bar, cx| bar.on_details(&id, raw, cx)));
            assert!(shown(cx, &bar).2, "{framework}: details shown");
            assert!(has(cx, window, "Timings"), "{framework}: large");
            assert!(has(cx, window, framework), "{framework}: large");
            assert_eq!(bars(cx, window), 1);
            cx.update(|cx| bar.update(cx, |bar, cx| bar.toggle(PanelId::Database, cx)));
            assert!(has(cx, window, "database panel"), "{framework}");
            cx.update(|cx| bar.update(cx, |bar, cx| bar.toggle(PanelId::Database, cx)));
        }
    }

    #[gpui_kit::test]
    fn the_forced_header_api_response_shows_the_bar_without_the_hub(cx: &mut TestAppContext) {
        use conn_api_client::{ApiHeader, ApiResponse, BodyEncoding};
        let (window, bar) = mount_without_hub(cx);
        for forced in [
            fixture!("laravel-forced-header"),
            fixture!("symfony-forced-header"),
        ] {
            let forced = load(forced);
            let response = ApiResponse {
                error: None,
                status: 200,
                status_text: "OK".to_owned(),
                url: url(&forced),
                headers: vec![ApiHeader::new(
                    "x-toolbar",
                    header(&forced, "x-toolbar").expect("x-toolbar"),
                )],
                body: forced["response"]["body"].as_str().unwrap_or("").to_owned(),
                body_encoding: BodyEncoding::Text,
                size: 0,
                truncated: false,
                duration_ms: 1.0,
            };
            cx.update(|cx| {
                bar.update(cx, |bar, cx| {
                    bar.set_tab_key(&format!("api:{}", url(&forced)), cx);
                    bar.receive_http_response("GET", &url(&forced), &response, cx);
                });
            });
            assert!(has(cx, window, "Timings"));
            assert_eq!(bars(cx, window), 1);
        }
    }

    #[gpui_kit::test]
    fn navigating_away_clears_the_old_bar_at_load_start(cx: &mut TestAppContext) {
        let (window, bar) = mount_without_hub(cx);
        let html = load(fixture!("laravel-html"));
        load_page(cx, &bar, &html, None);
        cx.update(|cx| bar.update(cx, |bar, cx| bar.toggle(PanelId::Timings, cx)));
        assert!(has(cx, window, "timings panel"));
        // The next document starts: the old page's bar and panel go before it says anything.
        cx.update(|cx| bar.update(cx, |bar, cx| bar.on_load_start(cx)));
        assert!(
            !cx.update(|cx| bar.read(cx).is_visible()),
            "cleared at load start"
        );
        assert!(!has(cx, window, "Timings"));
        assert!(!has(cx, window, "timings panel"));
        assert_eq!(cx.update(|cx| bar.read(cx).active()), None);
        // An unrelated page leaves it clean.
        let unrelated = load(fixture!("unrelated"));
        load_page(cx, &bar, &unrelated, None);
        assert!(!cx.update(|cx| bar.read(cx).is_visible()));
        assert!(!has(cx, window, "Request details"));

        // Docked with a panel pinned: the page has its whole area and its input back.
        let dock = Dock::mount(cx);
        let full = dock.bounds(cx, "page").expect("the page");
        load_page(cx, &dock.bar, &html, None);
        dock.click(cx, PanelId::Timings);
        let sheet = dock.bounds(cx, "laravel-toolbar-sheet").expect("a panel");
        let page = dock.bounds(cx, "page").expect("the page");
        assert_eq!(full.bottom() - page.bottom(), px(37.0));
        let on_sheet = sheet.center();
        let on_bar = point(px(450.0), page.bottom() + px(18.0));
        assert_eq!(
            dock.press(cx, on_sheet),
            [],
            "the panel takes its own input"
        );

        // The page paints frames: neither the bar nor its open panel is rendered for them.
        dock.point_at(cx, point(px(450.0), px(20.0)));
        dock.draw(cx, |_, _| {});
        let renders = |cx: &mut TestAppContext| {
            cx.read(|cx| {
                let bar = dock.bar.read(cx).renders_for_test;
                (dock.host.read(cx).renders, bar)
            })
        };
        // Only a notified view draws here: a forced frame would render everything.
        let (page_before, bar_before) = renders(cx);
        for _ in 0..5 {
            cx.update(|cx| dock.host.update(cx, |_, cx| cx.notify()));
            cx.run_until_parked();
        }
        assert_eq!(renders(cx), (page_before + 5, bar_before));
        cx.update(|cx| dock.bar.update(cx, |_, cx| cx.notify()));
        cx.run_until_parked();
        assert_eq!(renders(cx).1, bar_before + 1, "its own change still shows");

        cx.update(|cx| dock.bar.update(cx, |bar, cx| bar.on_load_start(cx)));
        load_page(cx, &dock.bar, &unrelated, None);
        assert_eq!(dock.bounds(cx, "page"), Some(full), "no strip is left");
        assert_eq!(dock.bounds(cx, "laravel-toolbar-sheet"), None);
        let at = |at: Point<Pixels>| (f32::from(at.x), f32::from(at.y));
        dock.press(cx, on_sheet);
        assert_eq!(dock.press(cx, on_bar), [at(on_sheet), at(on_bar)]);
    }

    #[gpui_kit::test]
    fn a_details_reply_after_a_new_document_starts_cannot_restore_the_old_page(
        cx: &mut TestAppContext,
    ) {
        let (window, bar) = mount_without_hub(cx);
        let large = load(fixture!("laravel-large"));
        let (id, raw) = details(&large);
        load_page(cx, &bar, &large, None);
        assert_eq!(shown(cx, &bar), (Some(id.clone()), 1, false));
        // The reply is late: the next document has already started.
        cx.update(|cx| bar.update(cx, |bar, cx| bar.on_load_start(cx)));
        cx.update(|cx| bar.update(cx, |bar, cx| bar.on_details(&id, raw.clone(), cx)));
        assert!(
            !cx.update(|cx| bar.read(cx).is_visible()),
            "nothing restored"
        );
        assert!(!has(cx, window, "Timings"));
        // Nor once the next page shows the same kind of summary again with another id.
        let other = load(fixture!("symfony-large"));
        load_page(cx, &bar, &other, None);
        cx.update(|cx| bar.update(cx, |bar, cx| bar.on_details(&id, raw.clone(), cx)));
        assert!(!shown(cx, &bar).2, "the old id's payload is not taken");
        // A reply naming another request than the one asked about is refused too.
        let (other_id, _) = details(&other);
        cx.update(|cx| bar.update(cx, |bar, cx| bar.on_details(&other_id, raw.clone(), cx)));
        assert!(!shown(cx, &bar).2, "a mismatched payload is refused");
        assert!(!has(cx, window, "Timings"));

        // Docked with a panel pinned, a late reply brings neither back over the next page.
        let dock = Dock::mount(cx);
        let full = dock.bounds(cx, "page").expect("the page");
        load_page(cx, &dock.bar, &large, None);
        dock.click(cx, PanelId::Request);
        assert!(has(cx, dock.window, "request panel"));
        cx.update(|cx| {
            dock.bar.update(cx, |bar, cx| {
                bar.on_load_start(cx);
                bar.on_details(&id, raw.clone(), cx);
            });
        });
        assert_eq!(dock.bounds(cx, "page"), Some(full), "before the next page");
        load_page(cx, &dock.bar, &load(fixture!("unrelated")), None);
        cx.update(|cx| dock.bar.update(cx, |bar, cx| bar.on_details(&id, raw, cx)));
        assert_eq!(dock.bounds(cx, "page"), Some(full), "after it");
        assert_eq!(dock.bounds(cx, "laravel-toolbar-bar"), None);
        let bottom = point(px(450.0), full.bottom() - px(10.0));
        assert_eq!(dock.press(cx, bottom), [(450.0, 590.0)]);
    }

    #[gpui_kit::test]
    fn malformed_toolbar_data_keeps_the_page_clean(cx: &mut TestAppContext) {
        let (window, bar) = mount_without_hub(cx);
        let malformed = load(fixture!("malformed"));
        for case in malformed["cases"].as_array().expect("cases") {
            let response = ToolbarResponse {
                document: true,
                method: "GET".to_owned(),
                url: url(&malformed),
                full: case["x-toolbar"].as_str().map(str::to_owned),
                summary: case["x-toolbar-summary"].as_str().map(str::to_owned),
            };
            let page = url(&malformed);
            cx.update(|cx| {
                bar.update(cx, |bar, cx| {
                    bar.on_response(response, cx);
                    bar.on_load_start(cx);
                    bar.on_page_data(None, &page, cx);
                });
            });
            assert!(!cx.update(|cx| bar.read(cx).is_visible()), "{case}");
            assert_eq!(bars(cx, window), 1, "the bar itself stays one empty strip");
        }
    }

    #[gpui_kit::test]
    fn an_api_details_reply_from_another_origin_is_refused(cx: &mut TestAppContext) {
        use conn_web_toolbar::headers::{parse_toolbar_details, toolbar_details_request};
        let large = load(fixture!("laravel-large"));
        let (id, _) = details(&large);
        let origin = "http://laravel-app.test";
        let request = toolbar_details_request(origin, &id).expect("same-origin request");
        assert_eq!(request.url, format!("{origin}/_toolbar/requests/{id}"));
        assert!(toolbar_details_request("http://laravel-app.test/evil", &id).is_none());
        let reply = |url: &str| conn_api_client::ApiResponse {
            error: None,
            status: 200,
            status_text: "OK".to_owned(),
            url: url.to_owned(),
            headers: Vec::new(),
            body: large["details"]["response"]["body"]
                .as_str()
                .unwrap_or("")
                .to_owned(),
            body_encoding: conn_api_client::BodyEncoding::Text,
            size: 0,
            truncated: false,
            duration_ms: 1.0,
        };
        assert!(parse_toolbar_details(origin, &id, &reply(&request.url)).is_some());
        assert!(
            parse_toolbar_details(origin, &id, &reply("http://elsewhere.test/x")).is_none(),
            "a redirect to another origin"
        );
        // Without a page origin the bar never runs an in-page fetch either.
        let (_window, bar) = mount_without_hub(cx);
        cx.update(|cx| bar.update(cx, |bar, cx| bar.on_load_start(cx)));
        assert_eq!(cx.update(|cx| bar.read(cx).page_origin.clone()), None);
        load_page(cx, &bar, &large, None);
        assert_eq!(
            cx.update(|cx| bar.read(cx).page_origin.clone()).as_deref(),
            Some(origin)
        );
    }

    #[gpui_kit::test]
    #[should_panic(expected = "reached the Orbit Hub")]
    fn the_hub_fake_panics_when_anything_reaches_it(cx: &mut TestAppContext) {
        // The fake is live: only the user's explicit request reaches it.
        let (_window, bar) = mount_without_hub(cx);
        let html = load(fixture!("laravel-html"));
        cx.update(|cx| {
            bar.update(cx, |bar, cx| {
                bar.set_environment("env-27".to_owned(), cx);
                bar.on_page_data(None, &url(&html), cx);
                bar.load_orbit_controls(cx);
            });
        });
    }

    #[gpui_kit::test]
    fn navigation_and_responses_show_an_idle_orbit_entry_without_any_request(
        cx: &mut TestAppContext,
    ) {
        use crate::orbit::OrbitState;
        let (window, bar) = mount_without_hub(cx);
        cx.update(|cx| bar.update(cx, |bar, cx| bar.set_environment("env-27".to_owned(), cx)));
        let html = load(fixture!("laravel-html"));
        load_page(cx, &bar, &html, None);
        let xhr = load(fixture!("laravel-xhr"));
        cx.update(|cx| bar.update(cx, |bar, cx| bar.on_response(native(&xhr, false), cx)));
        assert!(has(cx, window, "Timings"));
        assert!(has(cx, window, "Orbit"), "the idle entry");
        // Opening the panel (hover or click) is not a request either: it offers the load.
        cx.update(|cx| bar.update(cx, |bar, cx| bar.toggle(PanelId::Orbit, cx)));
        assert!(has(cx, window, "orbit panel"));
        assert!(has(cx, window, "Load Orbit controls"));
        assert_eq!(
            cx.update(|cx| bar.read(cx).orbit.state.clone()),
            OrbitState::Idle
        );
        // Another domain: still nothing asked.
        let symfony = load(fixture!("symfony-html"));
        load_page(cx, &bar, &symfony, None);
        assert!(has(cx, window, "Orbit"));
    }

    #[gpui_kit::test]
    fn an_unbound_thread_refuses_controls_without_a_request_and_keeps_diagnostics(
        cx: &mut TestAppContext,
    ) {
        use crate::orbit::OrbitState;
        use conn_web_toolbar::orbit::OrbitRefusal;
        let (window, bar) = mount_without_hub(cx);
        let html = load(fixture!("laravel-html"));
        load_page(cx, &bar, &html, None);
        cx.update(|cx| {
            bar.update(cx, |bar, cx| {
                bar.toggle(PanelId::Orbit, cx);
                bar.load_orbit_controls(cx);
            });
        });
        assert_eq!(
            cx.update(|cx| bar.read(cx).orbit.state.clone()),
            OrbitState::Refused(OrbitRefusal::NoEnvironment)
        );
        assert!(has(cx, window, "Timings"), "diagnostics stay");
        assert!(has(cx, window, "Try again"));
    }

    fn base64_decode(text: &str) -> Vec<u8> {
        let value = |c: u8| -> u32 {
            match c {
                b'A'..=b'Z' => u32::from(c - b'A'),
                b'a'..=b'z' => u32::from(c - b'a') + 26,
                b'0'..=b'9' => u32::from(c - b'0') + 52,
                b'+' => 62,
                _ => 63,
            }
        };
        let mut out = Vec::new();
        for chunk in text.trim_end_matches('=').as_bytes().chunks(4) {
            let n = chunk
                .iter()
                .enumerate()
                .fold(0u32, |acc, (i, &c)| acc | (value(c) << (18 - 6 * i)));
            for i in 0..chunk.len().saturating_sub(1) {
                out.push(((n >> (16 - 8 * i)) & 0xFF) as u8);
            }
        }
        out
    }
}
