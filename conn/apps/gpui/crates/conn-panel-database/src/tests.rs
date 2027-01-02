//! Headless tests of the Database panel's empty state, toolbar and connection form, and the
//! env-gated offscreen renders of each state (`render_design_screenshots`).

use std::path::Path;

use conn_database::api::{ConnectionSource, DatabaseQueryResult, PanelConnection, new_connection};
use conn_database::{DatabaseConnection, DatabaseDriver};
use conn_theme::Tokens;
use gpui_kit::AppContext as _;
use gpui_kit::test::{TestQueryExt as _, TestWindowExt as _};
use gpui_kit::{
    AnyWindowHandle, Bounds, Entity, Pixels, Point, TestAppContext, WindowBounds, WindowOptions,
    px, size,
};

use super::picker::{PickerRows, menu_placement, step_row};
use super::shared::SharedStore;
use super::store::{DatabaseStore, PanelPlace, name_placeholder};
use super::{DISCONNECTED, DatabasePanel};
use conn_ui::empty_state::split_lines;

const PANEL_WIDTH_PX: f32 = 520.0;
const PANEL_HEIGHT_PX: f32 = 700.0;
const PROJECT: &str = "project-1";
const NO_ENV_DESCRIPTION: &str = "This project's .env has no DB_CONNECTION. Connect a database to browse its tables and run read-only queries.";

/// What the panel starts with.
#[derive(Clone, Copy, Default)]
struct Scenario {
    env: bool,
    saved: usize,
    vault: usize,
}

/// A saved connection. `reachable_looking` ones are Postgres on a host (for the renders); the
/// others are SQLite files that do not exist, which a test can open without any network.
fn saved_connection(index: usize, reachable_looking: bool) -> PanelConnection {
    let mut connection = new_connection(None);
    connection.id = format!("manual-{index}");
    connection.name = format!("Staging {index}");
    connection.source = ConnectionSource::Manual;
    if reachable_looking {
        connection.connection.driver = DatabaseDriver::Pgsql;
        connection.connection.host = "db.staging.example".to_owned();
        connection.connection.port = Some(5432);
        connection.connection.database = "app".to_owned();
    } else {
        connection.connection.driver = DatabaseDriver::Sqlite;
        connection.connection.database = "/nonexistent/staging.sqlite".to_owned();
    }
    connection
}

fn vault_connection(index: usize) -> PanelConnection {
    PanelConnection {
        id: format!("vault:{index}"),
        name: format!("Vault database {index}"),
        source: ConnectionSource::Vault,
        connection: DatabaseConnection {
            driver: DatabaseDriver::Pgsql,
            host: "10.0.0.5".to_owned(),
            port: Some(5432),
            database: format!("orders_{index}"),
            username: "reader".to_owned(),
            password: String::new(),
            vault_item_id: Some(format!("item-{index}")),
            ssh: None,
        },
        ssh_host: None,
        organization: None,
    }
}

fn tokens_for(theme: &str) -> Tokens {
    Tokens::derive(&conn_theme::theme_by_id(theme).expect("a built-in theme"))
}

/// A project folder, with a `.env` database when `env` is set.
fn project_folder(env: bool) -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("a temp dir");
    if env {
        std::fs::write(
            dir.path().join(".env"),
            "DB_CONNECTION=sqlite\nDB_DATABASE=orders.sqlite\n",
        )
        .expect("a .env file");
    }
    dir
}

/// Where the panel of [`PROJECT`] keeps its state.
fn project() -> PanelPlace {
    PanelPlace::Project(PROJECT.to_owned())
}

/// Changes the saved state as `panel` itself does.
fn seed(
    panel: &DatabasePanel,
    cx: &mut gpui_kit::Context<'_, DatabasePanel>,
    edit: impl FnOnce(&mut DatabaseStore),
) {
    let by = Some(cx.entity_id());
    panel
        .shared
        .update(cx, |shared, cx| shared.change(by, edit, cx));
}

/// Opens a Database panel in a headless window and fills it from `scenario`.
fn open_panel(
    cx: &mut TestAppContext,
    scenario: Scenario,
    theme: &str,
) -> (AnyWindowHandle, Entity<DatabasePanel>, tempfile::TempDir) {
    open_panel_sized(cx, scenario, theme, PANEL_HEIGHT_PX)
}

/// [`open_panel`] in a window of another height.
fn open_panel_sized(
    cx: &mut TestAppContext,
    scenario: Scenario,
    theme: &str,
    height: f32,
) -> (AnyWindowHandle, Entity<DatabasePanel>, tempfile::TempDir) {
    open_panel_at(cx, scenario, theme, PANEL_WIDTH_PX, height)
}

/// [`open_panel`] in a window of another size.
fn open_panel_at(
    cx: &mut TestAppContext,
    scenario: Scenario,
    theme: &str,
    width: f32,
    height: f32,
) -> (AnyWindowHandle, Entity<DatabasePanel>, tempfile::TempDir) {
    let folder = project_folder(scenario.env);
    let root = folder.path().to_string_lossy().into_owned();
    let tokens = tokens_for(theme);
    let (window, panel) = cx.update(|cx| {
        gpui_kit::init(cx);
        // Each scenario is an app of its own: nothing an earlier panel saved is there.
        SharedStore::start_at(None, cx);
        gpui_kit::open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                    Point::default(),
                    size(px(width), px(height)),
                ))),
                ..Default::default()
            },
            cx,
            |window, cx| cx.new(|cx| DatabasePanel::new(tokens, window, cx)),
        )
        .expect("a window")
    });
    cx.update(|cx| {
        panel.update(cx, |panel, cx| {
            if scenario.saved > 0 {
                seed(panel, cx, |store| {
                    for index in 0..scenario.saved {
                        store.save_connection(&project(), saved_connection(index + 1, false));
                    }
                    // Saving one picks it; start from nothing picked, as a fresh project.
                    store
                        .by_project_key
                        .entry(PROJECT.to_owned())
                        .and_modify(|s| s.connection = None);
                });
            }
            panel.set_project(Some(PROJECT.to_owned()), Some(root), cx);
            if scenario.vault > 0 {
                let token = panel.begin_vault_load_for_test();
                panel.finish_vault_load_for_test(
                    token,
                    (1..=scenario.vault).map(vault_connection).collect(),
                    cx,
                );
            }
        })
    });
    frames(cx, window);
    (window, panel, folder)
}

fn frames(cx: &mut TestAppContext, window: AnyWindowHandle) {
    for _ in 0..3 {
        let _ = cx.update_window(window, |_, w, cx| w.render_frame(cx));
        cx.run_until_parked();
    }
}

fn bounds(cx: &mut TestAppContext, window: AnyWindowHandle, id: &'static str) -> Bounds<Pixels> {
    cx.update_window(window, |_, w, _| w.find(id).bounds())
        .expect("a window")
}

fn shown(cx: &mut TestAppContext, window: AnyWindowHandle, id: &'static str) -> bool {
    cx.update_window(window, |_, w, _| w.try_find(id).is_some())
        .expect("a window")
}

fn labelled(cx: &mut TestAppContext, window: AnyWindowHandle, label: &'static str) -> bool {
    cx.update_window(window, |_, w, _| w.try_find_by_label(label).is_some())
        .expect("a window")
}

fn click(cx: &mut TestAppContext, window: AnyWindowHandle, id: &'static str) {
    cx.update_window(window, |_, w, cx| w.click(id, cx))
        .expect("a window");
    frames(cx, window);
}

fn selected_id(cx: &mut TestAppContext, panel: &Entity<DatabasePanel>) -> Option<String> {
    cx.update(|cx| panel.read(cx).selected_connection(cx).map(|c| c.id))
}

#[test]
fn a_description_that_needs_two_lines_gets_two_even_ones() {
    let words = vec![px(30.0); 17];
    let lines = split_lines(&words, px(4.0), px(380.0));
    assert_eq!(lines.len(), 2);
    assert!(lines[0].len().abs_diff(lines[1].len()) <= 1, "{lines:?}");
    assert_eq!(split_lines(&words[..4], px(4.0), px(380.0)).len(), 1);
    // Three lines of words wrap greedily instead.
    assert_eq!(split_lines(&[px(100.0); 12], px(4.0), px(380.0)).len(), 4);
}

#[gpui_kit::test]
fn without_env_or_vault_the_empty_state_is_a_centred_block_near_the_top(cx: &mut TestAppContext) {
    let (window, _panel, _folder) = open_panel(cx, Scenario::default(), "dark-ocean");
    let block = bounds(cx, window, "db-empty");
    let mark = bounds(cx, window, "db-empty-mark");
    assert_eq!(mark.size, size(px(40.0), px(40.0)));
    let wanted_top = 32.0_f32.max(PANEL_HEIGHT_PX * 0.08);
    assert_eq!(mark.top() - block.top(), px(wanted_top));
    assert!((mark.center().x - px(PANEL_WIDTH_PX / 2.0)).abs() < px(0.5));
    assert!(labelled(cx, window, "No database connected"));
    assert!(labelled(cx, window, NO_ENV_DESCRIPTION));
    assert!(bounds(cx, window, "db-empty-description").size.width <= px(380.0));
    assert!(shown(cx, window, "db-empty-description-0"));
    let add = bounds(cx, window, "db-empty-add");
    assert_eq!(add.size.height, px(32.0));
    assert!((add.center().x - px(PANEL_WIDTH_PX / 2.0)).abs() < px(0.5));
    assert!(add.top() > mark.bottom());
    assert!(!shown(cx, window, "db-pick"));
    // Nothing is open, so the toolbar offers Add where Refresh would be, and no Disconnect.
    assert!(shown(cx, window, "db-add-btn"));
    assert!(!shown(cx, window, "db-refresh-btn"));
    assert!(!shown(cx, window, "db-disconnect-btn"));
}

#[gpui_kit::test]
fn a_disconnected_project_with_an_env_database_lists_it_and_shows_no_empty_state(
    cx: &mut TestAppContext,
) {
    let scenario = Scenario {
        env: true,
        ..Scenario::default()
    };
    let (window, panel, _folder) = open_panel(cx, scenario, "dark-ocean");
    assert_eq!(selected_id(cx, &panel).as_deref(), Some("env"));
    assert!(!shown(cx, window, "db-pick"));
    cx.update(|cx| panel.update(cx, |panel, cx| panel.disconnect(cx)));
    frames(cx, window);
    assert!(shown(cx, window, "db-pick"));
    assert!(!shown(cx, window, "db-empty"), "a database exists");
    assert!(!labelled(cx, window, "No database connected"));
    assert!(!shown(cx, window, "db-empty-add"));
    assert!(labelled(cx, window, "Connections"));
    assert!(shown(cx, window, "db-pick-row-env"));
    assert!(!shown(cx, window, "db-pick-vault"));
}

#[gpui_kit::test]
fn the_list_starts_16px_below_the_toolbar_and_has_no_add_button(cx: &mut TestAppContext) {
    let scenario = Scenario {
        env: true,
        saved: 1,
        vault: 2,
    };
    let (window, panel, _folder) = open_panel(cx, scenario, "dark-ocean");
    cx.update(|cx| panel.update(cx, |panel, cx| panel.disconnect(cx)));
    frames(cx, window);
    let toolbar = bounds(cx, window, "db-toolbar");
    let connections = bounds(cx, window, "db-pick-connections");
    let vault = bounds(cx, window, "db-pick-vault");
    assert_eq!(connections.top() - toolbar.bottom(), px(16.0));
    assert_eq!(connections.size.width, px(300.0));
    assert_eq!(vault.size.width, px(300.0));
    assert!((connections.center().x - px(PANEL_WIDTH_PX / 2.0)).abs() < px(0.5));
    assert_eq!(vault.top() - connections.bottom(), px(16.0));
    assert!(labelled(cx, window, "Connections"));
    assert!(labelled(cx, window, "Vault"));
    assert!(!labelled(cx, window, "Or pick one from Vault"));
    // The toolbar's + adds a connection, so there is no button under the list.
    assert!(!shown(cx, window, "db-empty-add"));
    assert!(shown(cx, window, "db-add-btn"));
    for id in [
        "db-pick-row-env",
        "db-pick-row-manual-1",
        "db-pick-row-vault:1",
        "db-pick-row-vault:2",
    ] {
        let row = bounds(cx, window, id);
        assert_eq!(row.size.width, px(300.0), "{id}");
        assert_eq!(row.size.height, px(34.0), "{id}");
    }
}

#[gpui_kit::test]
fn with_only_vault_databases_the_list_has_just_the_vault_heading(cx: &mut TestAppContext) {
    let scenario = Scenario {
        vault: 1,
        ..Scenario::default()
    };
    let (window, _panel, _folder) = open_panel(cx, scenario, "dark-ocean");
    assert!(!shown(cx, window, "db-empty"));
    assert!(labelled(cx, window, "Vault"));
    assert!(!labelled(cx, window, "Or pick one from Vault"));
    assert!(!labelled(cx, window, "Connections"));
    assert!(!shown(cx, window, "db-pick-connections"));
    assert!(shown(cx, window, "db-pick-row-vault:1"));
    let toolbar = bounds(cx, window, "db-toolbar");
    let vault = bounds(cx, window, "db-pick-vault");
    assert_eq!(vault.top() - toolbar.bottom(), px(16.0));
    assert!(!shown(cx, window, "db-empty-add"));
}

#[gpui_kit::test]
fn a_locked_vault_keeps_its_unlock_row_in_the_list(cx: &mut TestAppContext) {
    let (window, panel, _folder) = open_panel(cx, Scenario::default(), "dark-ocean");
    assert!(shown(cx, window, "db-empty"), "nothing known yet");
    cx.update(|cx| {
        panel.update(cx, |panel, cx| {
            panel.vault_status = Some(conn_desktop::vault::VaultErrorKind::Locked);
            cx.notify();
        })
    });
    frames(cx, window);
    assert!(!shown(cx, window, "db-empty"));
    assert!(labelled(cx, window, "Vault"));
    assert!(shown(cx, window, "db-pick-unlock-vault"));
    click(cx, window, "db-pick-unlock-vault");
    assert!(cx.update(|cx| panel.read(cx).allow_unlock_next));
    // An unavailable Vault holds nothing to pick, so the project is empty again.
    cx.update(|cx| {
        panel.update(cx, |panel, cx| {
            panel.vault_status = Some(conn_desktop::vault::VaultErrorKind::Unavailable);
            cx.notify();
        })
    });
    frames(cx, window);
    assert!(!shown(cx, window, "db-pick-vault"));
    assert!(shown(cx, window, "db-empty"));
}

/// Availability comes from the Vault call itself, not a file on disk: an unreachable Vault ends
/// the load as `Unavailable` with nothing to show, and the project is empty again.
#[gpui_kit::test]
fn an_unreachable_vault_ends_its_load_with_nothing_to_show(cx: &mut TestAppContext) {
    let (window, panel, _folder) = open_panel(cx, Scenario::default(), "dark-ocean");
    cx.update(|cx| {
        panel.update(cx, |panel, cx| {
            let token = panel.begin_vault_load_for_test();
            assert!(panel.vault_status_for_test().2, "loading");
            panel.fail_vault_load_for_test(
                token,
                conn_desktop::vault::VaultErrorKind::Unavailable,
                "Vault is unavailable on this Mac.",
                cx,
            );
        })
    });
    frames(cx, window);
    assert_eq!(
        cx.update(|cx| panel.read(cx).vault_status_for_test()),
        (
            Some(conn_desktop::vault::VaultErrorKind::Unavailable),
            None,
            false
        )
    );
    assert!(!shown(cx, window, "db-pick-vault"));
    assert!(shown(cx, window, "db-empty"));

    // A Vault error keeps its message for the picker.
    cx.update(|cx| {
        panel.update(cx, |panel, cx| {
            let token = panel.begin_vault_load_for_test();
            panel.fail_vault_load_for_test(
                token,
                conn_desktop::vault::VaultErrorKind::Error,
                "Vault did not answer in time.",
                cx,
            );
        })
    });
    assert_eq!(
        cx.update(|cx| panel.read(cx).vault_status_for_test()),
        (
            Some(conn_desktop::vault::VaultErrorKind::Error),
            Some("Vault did not answer in time.".to_owned()),
            false
        )
    );
}

#[gpui_kit::test]
fn clicking_a_row_connects(cx: &mut TestAppContext) {
    let scenario = Scenario {
        env: true,
        saved: 1,
        vault: 1,
    };
    let (window, panel, _folder) = open_panel(cx, scenario, "dark-ocean");
    cx.update(|cx| panel.update(cx, |panel, cx| panel.disconnect(cx)));
    frames(cx, window);
    assert_eq!(selected_id(cx, &panel), None);
    click(cx, window, "db-pick-row-manual-1");
    assert_eq!(selected_id(cx, &panel).as_deref(), Some("manual-1"));
    assert!(!shown(cx, window, "db-pick"));
    assert!(shown(cx, window, "db-disconnect-btn"));
    click(cx, window, "db-disconnect-btn");
    click(cx, window, "db-pick-row-env");
    assert_eq!(selected_id(cx, &panel).as_deref(), Some("env"));
}

#[gpui_kit::test]
fn the_plus_button_and_the_empty_add_button_open_the_form(cx: &mut TestAppContext) {
    let (window, panel, _folder) = open_panel(cx, Scenario::default(), "dark-ocean");
    click(cx, window, "db-add-btn");
    assert!(cx.update(|cx| panel.read(cx).editing.is_some()));
    assert!(shown(cx, window, "db-connection-form"));
    assert!(shown(cx, window, "db-add-btn"), "the toolbar keeps Add");
    cx.update(|cx| panel.update(cx, |panel, cx| panel.cancel_editing(cx)));
    frames(cx, window);
    click(cx, window, "db-empty-add");
    assert!(cx.update(|cx| panel.read(cx).editing.is_some()));
}

#[gpui_kit::test]
fn disconnect_clears_the_selection_and_stays_cleared(cx: &mut TestAppContext) {
    let scenario = Scenario {
        env: true,
        ..Scenario::default()
    };
    let (window, panel, folder) = open_panel(cx, scenario, "dark-ocean");
    assert!(shown(cx, window, "db-refresh-btn"));
    assert!(!shown(cx, window, "db-add-btn"));
    let run = bounds(cx, window, "db-run-btn");
    let disconnect = bounds(cx, window, "db-disconnect-btn");
    assert_eq!(disconnect.size, size(px(24.0), px(24.0)));
    assert!(disconnect.right() <= run.left(), "Run is at the end");
    click(cx, window, "db-disconnect-btn");
    assert_eq!(selected_id(cx, &panel), None);
    assert!(shown(cx, window, "db-pick"));
    assert!(!shown(cx, window, "db-disconnect-btn"));
    // A refresh, a reload of the `.env`, and a restart through the saved file keep it cleared.
    cx.update(|cx| panel.update(cx, |panel, cx| panel.refresh(cx)));
    frames(cx, window);
    assert_eq!(selected_id(cx, &panel), None);
    let json = cx.update(|cx| {
        let store = panel.read(cx).shared.read(cx).store();
        assert_eq!(store.remembered_connection(&project()), Some(DISCONNECTED));
        store.to_persisted_json().expect("json")
    });
    cx.update(|cx| {
        panel.update(cx, |panel, cx| {
            let saved = DatabaseStore::from_persisted_json(&json).expect("a saved store");
            seed(panel, cx, |store| *store = saved);
            panel.set_project(None, None, cx);
            panel.set_project(
                Some(PROJECT.to_owned()),
                Some(folder.path().to_string_lossy().into_owned()),
                cx,
            );
        })
    });
    frames(cx, window);
    assert!(
        cx.update(|cx| panel.read(cx).env_connection.is_some()),
        "the .env database is still there"
    );
    assert_eq!(selected_id(cx, &panel), None);
    assert!(shown(cx, window, "db-pick"));
}

fn close(a: Pixels, b: f32) -> bool {
    (a - px(b)).abs() < px(0.6)
}

/// 36px alone, 37px with the line a connection brings, from a narrow panel to a wide one. The
/// selector takes what the controls after it leave.
#[gpui_kit::test]
fn the_bar_is_36px_and_a_connection_adds_its_line(cx: &mut TestAppContext) {
    let scenario = Scenario {
        env: true,
        ..Scenario::default()
    };
    for width in [360.0_f32, PANEL_WIDTH_PX, 900.0] {
        let (window, panel, _folder) =
            open_panel_at(cx, scenario, "dark-ocean", width, PANEL_HEIGHT_PX);
        assert_eq!(bounds(cx, window, "db-toolbar").size.height, px(37.0));
        let selector = bounds(cx, window, "db-connection-trigger");
        let tools = bounds(cx, window, "db-connection-tools");
        let refresh = bounds(cx, window, "db-refresh-btn");
        let disconnect = bounds(cx, window, "db-disconnect-btn");
        let run = bounds(cx, window, "db-run-btn");
        assert_eq!(selector.origin, point_at(4.0, 4.0));
        assert_eq!(selector.size.height, px(28.0));
        assert_eq!(tools.left() - selector.right(), px(4.0), "at {width}");
        assert!(tools.contains(&refresh.center()) && tools.contains(&disconnect.center()));
        assert_eq!(run.size, size(px(28.0), px(28.0)));
        assert_eq!(run.left() - tools.right(), px(4.0));
        assert_eq!(run.right(), px(width - 4.0));
        // The chevron is at the selector's end, as far in as its icon is at the start.
        let chevron = bounds(cx, window, "db-connection-chevron");
        assert_eq!(selector.right() - chevron.right(), px(10.0));
        let name = bounds(cx, window, "db-connection-name");
        assert!(name.size.width > px(0.0) && name.right() < chevron.left());
        assert!(!shown(cx, window, "db-add-btn"));
        let tables = bounds(cx, window, "db-tables");
        assert!(
            close(tables.size.width, (width * 0.29).clamp(100.0, 208.0)),
            "{tables:?} at {width}"
        );

        // A form is one part with its bar.
        click(cx, window, "db-connection-trigger");
        click(cx, window, "db-menu-add");
        assert_eq!(bounds(cx, window, "db-toolbar").size.height, px(36.0));
        cx.update(|cx| panel.update(cx, |panel, cx| panel.cancel_editing(cx)));

        cx.update(|cx| panel.update(cx, |panel, cx| panel.disconnect(cx)));
        frames(cx, window);
        assert_eq!(bounds(cx, window, "db-toolbar").size.height, px(36.0));
        let selector = bounds(cx, window, "db-connection-trigger");
        let add = bounds(cx, window, "db-add-btn");
        assert_eq!(add.size, size(px(28.0), px(28.0)));
        assert_eq!(add.right(), px(width - 4.0));
        assert_eq!(add.left() - selector.right(), px(4.0));
        assert!(!shown(cx, window, "db-run-btn"));
        assert!(!shown(cx, window, "db-connection-tools"));
    }
}

#[gpui_kit::test]
fn the_menu_hangs_4px_under_the_selector(cx: &mut TestAppContext) {
    let (window, _panel, _folder) = open_panel(cx, menu_scenario(), "dark-ocean");
    open_menu(cx, window);
    let selector = bounds(cx, window, "db-connection-trigger");
    let menu = bounds(cx, window, "db-connection-menu");
    assert_eq!(menu.top() - selector.bottom(), px(4.0));
}

/// The search and the rows share their edges and shape; the search narrows the rows, and Escape
/// empties it and leaves it. The open table stays chosen through both.
#[gpui_kit::test]
fn the_tables_line_up_with_their_search_and_follow_it(cx: &mut TestAppContext) {
    let scenario = Scenario {
        env: true,
        ..Scenario::default()
    };
    let (window, panel, _folder) = open_panel(cx, scenario, "dark-ocean");
    let fixture = lab_fixture();
    cx.update(|cx| {
        panel.update(cx, |panel, cx| {
            show_lab_workspace(panel, cx, &fixture, "", Ok((Vec::new(), Vec::new())));
            cx.notify();
        });
    });
    frames(cx, window);
    const TASKS: &str = "panel.database.table.tasks";
    const USERS: &str = "panel.database.table.users";
    let search = bounds(cx, window, "db-table-filter");
    assert_eq!(search.size.height, px(28.0));
    assert_eq!(
        search.top() - bounds(cx, window, "db-toolbar").bottom(),
        px(4.0)
    );
    // A row's bounds hold the 28px shape and half of the 2px gap on either side of it.
    let first = bounds(cx, window, "panel.database.table.api_tokens");
    let second = bounds(cx, window, "panel.database.table.audit_log");
    assert_eq!(first.top() + px(1.0) - search.bottom(), px(8.0));
    assert_eq!(second.top() - first.top(), px(30.0));
    assert_eq!(
        (first.left(), first.right()),
        (search.left(), search.right())
    );

    click(cx, window, "db-table-filter");
    type_text(cx, window, "TASK");
    assert!(shown(cx, window, TASKS) && shown(cx, window, "panel.database.table.subtasks"));
    assert!(!shown(cx, window, USERS));
    type_text(cx, window, "zzz");
    assert!(shown(cx, window, "db-no-tables"));
    press(cx, window, "escape");
    assert!(shown(cx, window, USERS), "every table is back");
    let (value, focused) = cx
        .update_window(window, |_, window, cx| {
            let input = panel.read(cx).filter_input.clone();
            let handle = gpui_kit::Focusable::focus_handle(&input, cx);
            (
                input.read(cx).value().to_string(),
                handle.is_focused(window),
            )
        })
        .expect("a window");
    assert_eq!((value.as_str(), focused), ("", false));
    let picked = cx.update(|cx| panel.read(cx).picked.clone().map(|picked| picked.table));
    assert_eq!(picked.as_deref(), Some("tasks"));
    assert_eq!(selected_id(cx, &panel).as_deref(), Some("env"));

    click(cx, window, USERS);
    let picked = cx.update(|cx| panel.read(cx).picked.clone().map(|picked| picked.table));
    assert_eq!(picked.as_deref(), Some("users"));
}

/// `count` rows of `columns` columns, as a capped reply when `truncated`.
fn wide_result(columns: usize, count: usize, truncated: bool) -> DatabaseQueryResult {
    let columns: Vec<String> = (0..columns).map(|c| format!("column_{c}")).collect();
    let rows = (0..count)
        .map(|row| {
            columns
                .iter()
                .map(|column| (column.clone(), serde_json::json!(format!("{column} {row}"))))
                .collect()
        })
        .collect();
    DatabaseQueryResult {
        columns,
        rows,
        row_count: count,
        truncated,
        duration_ms: 12.4,
    }
}

/// Answers the query that runs, as the runner would.
fn answer(
    cx: &mut TestAppContext,
    panel: &Entity<DatabasePanel>,
    outcome: Result<DatabaseQueryResult, String>,
) {
    cx.update(|cx| {
        panel.update(cx, |panel, cx| {
            let run = panel.runs.last().expect("a running query").id;
            panel.finish_run(run, outcome, cx);
        });
    });
}

#[gpui_kit::test]
fn a_query_with_no_rows_still_counts_them_and_an_error_is_a_plain_notice(cx: &mut TestAppContext) {
    let scenario = Scenario {
        env: true,
        ..Scenario::default()
    };
    // The narrowest panel: what was cut off still has to be said there.
    for width in [360.0_f32, PANEL_WIDTH_PX] {
        let (window, panel, _folder) =
            open_panel_at(cx, scenario, "dark-ocean", width, PANEL_HEIGHT_PX);
        let fixture = lab_fixture();
        cx.update(|cx| {
            panel.update(cx, |panel, cx| {
                let reply = Ok((vec!["?column?".to_owned()], Vec::new()));
                show_lab_workspace(panel, cx, &fixture, "select 1 where 1 = 0", reply);
                cx.notify();
            });
        });
        frames(cx, window);
        // The lab shows `Rows 0`, not a bare `Rows`, and the table's column count beside Structure.
        assert!(shown(cx, window, "db-result-tabs-rows-count"));
        assert!(shown(cx, window, "db-result-tabs-structure-count"));
        assert!(shown(cx, window, "db-result-duration"));
        assert!(!shown(cx, window, "db-result-truncated"));
        // 10px above and below a 17px line, and the 1px border under it.
        assert_eq!(
            bounds(cx, window, "db-results-header").size.height,
            px(38.0)
        );
        assert!(labelled(cx, window, "Refresh"));

        // The words' 28px start 12px under the box, and the open tab's line runs from x = 4.
        let sql = bounds(cx, window, "db-sql-box");
        let bar = bounds(cx, window, "db-result-bar");
        assert_eq!(bar.top() - sql.bottom(), px(4.0));
        assert_eq!(bar.size.height, px(41.0));
        let underline = bounds(cx, window, "db-result-tabs-underline");
        assert_eq!(underline.size.height, px(2.0));
        assert_eq!(underline.bottom(), bar.bottom());
        assert_eq!(underline.left() - bar.left(), px(4.0));

        // Cut off: said once, beside the tabs, and Rows has no count.
        cx.update(|cx| {
            panel.update(cx, |panel, cx| {
                let query = panel.query.as_mut().expect("a query");
                query.result = Some(std::rc::Rc::new(wide_result(3, 500, true)));
                cx.notify();
            });
        });
        frames(cx, window);
        assert!(!shown(cx, window, "db-result-tabs-rows-count"));
        assert!(shown(cx, window, "db-result-tabs-structure-count"));
        assert!(labelled(cx, window, "First 500 rows · 12 ms"));
        let figures = bounds(cx, window, "db-result-figures");
        let cut = bounds(cx, window, "db-result-truncated");
        assert!(cut.size.width > px(60.0), "{cut:?} at {width}");
        assert!(cut.top() == figures.top() && cut.right() <= figures.right());
        let duration = bounds(cx, window, "db-result-duration");
        assert_eq!(
            duration.top() == figures.top(),
            width > 400.0,
            "without room the duration wraps out of sight: {duration:?} in {figures:?}"
        );

        cx.update(|cx| {
            panel.update(cx, |panel, cx| {
                let reply = Err("no such table: nope");
                show_lab_workspace(panel, cx, &fixture, "select * from nope", reply);
                cx.notify();
            });
        });
        frames(cx, window);
        assert!(shown(cx, window, "db-query-error"));
        assert!(labelled(cx, window, "no such table: nope"));
        // A failed query has no rows to count, to time or to show.
        assert!(!shown(cx, window, "db-result-tabs-rows-count"));
        assert!(!shown(cx, window, "db-result-figures"));
        assert!(!shown(cx, window, "db-results-header"));
        // Structure stays, with its count.
        assert!(shown(cx, window, "db-result-tabs-structure-count"));
        click(cx, window, "db-result-tabs-structure");
        assert!(!shown(cx, window, "db-query-error"));
        assert_eq!(cx.update(|cx| panel.read(cx).tab), "structure");
    }
}

/// A capped result of many columns scrolls both ways and builds only what is in sight. A key
/// typed in the editor builds none of it again.
#[gpui_kit::test]
fn typing_beside_a_full_grid_lays_out_none_of_its_rows(cx: &mut TestAppContext) {
    let scenario = Scenario {
        env: true,
        ..Scenario::default()
    };
    let (window, panel, _folder) = open_panel(cx, scenario, "dark-ocean");
    click(cx, window, "db-sql-box");
    cx.simulate_input(window, "select 1");
    press(cx, window, "cmd-enter");
    answer(cx, &panel, Ok(wide_result(20, 500, true)));
    cx.run_until_parked();
    let grid = cx.update(|cx| panel.read(cx).grid.clone());
    let built = |cx: &mut TestAppContext| {
        cx.update(|cx| {
            let grid = grid.read(cx);
            (grid.renders, grid.rows_built)
        })
    };

    let before = built(cx);
    cx.simulate_input(window, " + 2");
    assert_eq!(
        cx.update(|cx| panel.read(cx).sql_for_test(cx)).as_deref(),
        Some("select 1 + 2")
    );
    assert_eq!(built(cx), before, "a key redraws the panel, not its rows");

    let scroll = |cx: &mut TestAppContext, x: f32, y: f32| {
        cx.update_window(window, |_, w, cx| {
            let delta = gpui_kit::ScrollDelta::Pixels(point_at(x, y));
            w.scroll("db-results-across", delta, cx);
        })
        .expect("a window");
        frames(cx, window);
    };
    assert_eq!(cx.update(|cx| grid.read(cx).scrolled()), (0.0, 0.0));
    let before = built(cx);
    scroll(cx, 0.0, -9000.0);
    scroll(cx, -700.0, 0.0);
    let (across, down) = cx.update(|cx| grid.read(cx).scrolled());
    assert!(down <= -9000.0 && across <= -700.0, "{across}, {down}");
    let after = built(cx);
    let per_frame = (after.1 - before.1) / (after.0 - before.0).max(1);
    assert!(per_frame < 40, "{per_frame} rows a frame, of 500");

    // Another result starts at its first row and column.
    press(cx, window, "cmd-enter");
    answer(cx, &panel, Ok(wide_result(20, 500, true)));
    frames(cx, window);
    assert_eq!(cx.update(|cx| grid.read(cx).scrolled()), (0.0, 0.0));
}

/// The query's box: 3 rows to 12 with its text, never more than 45% of the pane, its first row
/// level with the tables' search. The caret stays in it, and undo gives back rows and text.
#[gpui_kit::test]
fn the_query_box_grows_with_its_text_and_keeps_the_caret_in_view(cx: &mut TestAppContext) {
    let scenario = Scenario {
        env: true,
        ..Scenario::default()
    };
    let (window, panel, _folder) = open_panel(cx, scenario, "dark-ocean");
    let box_height = |cx: &mut TestAppContext| bounds(cx, window, "db-sql-box").size.height;
    let caret = |cx: &mut TestAppContext| {
        cx.update(|cx| {
            let editor = panel.read(cx).sql_input.read(cx);
            assert_eq!(editor.line_height(), Some(px(18.0)));
            let caret = editor.prepaint_caret_geometry().expect("a caret");
            caret.cursor_bounds() + caret.scroll_offset()
        })
    };
    let sql = |cx: &mut TestAppContext| {
        cx.update(|cx| panel.read(cx).sql_for_test(cx))
            .expect("a connection")
    };
    assert_eq!(box_height(cx), px(66.0), "3 rows");
    let area = bounds(cx, window, "db-sql-box");
    let search = bounds(cx, window, "db-table-filter");
    assert_eq!(area.top(), search.top(), "level with the search");
    assert_eq!(area.right(), px(PANEL_WIDTH_PX - 4.0));

    click(cx, window, "db-sql-box");
    frames(cx, window);
    let first = caret(cx);
    assert!(close(first.left() - area.left(), 10.0), "{first:?}");
    assert!(
        (first.center().y - search.center().y - px(1.0)).abs() <= px(1.0),
        "{first:?} beside {search:?}"
    );

    cx.simulate_input(window, "selec");
    assert_eq!(sql(cx), "selec", "an unfinished word is kept as typed");
    for _ in 0..4 {
        press(cx, window, "enter");
    }
    assert_eq!(box_height(cx), px(5.0 * 18.0 + 12.0));
    cx.simulate_input(window, "from users");
    for _ in 0..20 {
        press(cx, window, "enter");
    }
    assert_eq!(box_height(cx), px(12.0 * 18.0 + 12.0));
    let area = bounds(cx, window, "db-sql-box");
    let at = caret(cx);
    assert!(
        at.top() >= area.top() && at.bottom() <= area.bottom(),
        "{at:?} in {area:?}"
    );
    assert!(
        cx.update(|cx| panel.read(cx).sql_input.read(cx).scroll_offset().y) < px(0.0),
        "it scrolls past 12 rows"
    );

    let full = sql(cx);
    for _ in 0..60 {
        press(cx, window, "cmd-z");
    }
    assert_eq!((sql(cx).as_str(), box_height(cx)), ("", px(66.0)));
    for _ in 0..60 {
        press(cx, window, "cmd-shift-z");
    }
    assert_eq!((sql(cx), box_height(cx)), (full, px(12.0 * 18.0 + 12.0)));

    // A low pane keeps room for the results, and a long line takes the rows it wraps to.
    let (window, panel, _folder) = open_panel_at(cx, scenario, "dark-ocean", 360.0, 300.0);
    click(cx, window, "db-sql-box");
    cx.simulate_input(window, &"select 1, ".repeat(10));
    frames(cx, window);
    let rows = cx.update(|cx| {
        let editor = panel.read(cx).sql_input.read(cx);
        assert!(!editor.value().contains('\n'));
        editor.display_map().wrap_row_count()
    });
    assert!(rows > 3, "{rows} rows");
    let height = bounds(cx, window, "db-sql-box").size.height;
    let most = (300.0_f32 - 37.0) * 0.45;
    assert!(
        close(height, (rows as f32 * 18.0 + 12.0).min(most)),
        "{height:?} for {rows} rows, at most {most}"
    );
    for _ in 0..12 {
        press(cx, window, "enter");
    }
    assert!(close(bounds(cx, window, "db-sql-box").size.height, most));
}

/// Play and ⌘↵ or ⌃↵ run what is typed, one query at a time, and a blank editor runs nothing.
#[gpui_kit::test]
fn a_blank_or_busy_editor_runs_nothing(cx: &mut TestAppContext) {
    let scenario = Scenario {
        env: true,
        ..Scenario::default()
    };
    let (window, panel, _folder) = open_panel(cx, scenario, "dark-ocean");
    let runs = |cx: &mut TestAppContext| {
        cx.update(|cx| {
            let panel = panel.read(cx);
            (panel.run_id, panel.runs.len())
        })
    };
    click(cx, window, "db-sql-box");
    cx.simulate_input(window, "  ");
    press(cx, window, "cmd-enter");
    press(cx, window, "ctrl-enter");
    click(cx, window, "db-run-btn");
    assert_eq!(runs(cx), (0, 0), "blank");

    click(cx, window, "db-sql-box");
    press_clear(cx, window);
    cx.simulate_input(window, "selec");
    press(cx, window, "enter");
    cx.simulate_input(window, "1");
    click(cx, window, "db-run-btn");
    assert_eq!(runs(cx), (1, 1));
    click(cx, window, "db-run-btn");
    click(cx, window, "db-sql-box");
    press(cx, window, "cmd-enter");
    press(cx, window, "ctrl-enter");
    assert_eq!(runs(cx), (1, 1), "one at a time");

    answer(cx, &panel, Err("syntax error at \"selec\"".to_owned()));
    frames(cx, window);
    assert!(shown(cx, window, "db-query-error"));
    press(cx, window, "cmd-enter");
    assert_eq!(runs(cx), (2, 1));
    answer(cx, &panel, Ok(wide_result(1, 2, false)));
    frames(cx, window);
    assert!(!shown(cx, window, "db-query-error"));
    press(cx, window, "ctrl-enter");
    assert_eq!(runs(cx), (3, 1));
    assert_eq!(
        cx.update(|cx| panel.read(cx).sql_for_test(cx)).as_deref(),
        Some("selec\n1"),
        "the shortcuts type nothing"
    );
}

#[gpui_kit::test]
fn the_open_vault_database_is_checked_in_the_menu(cx: &mut TestAppContext) {
    let scenario = Scenario {
        env: true,
        vault: 1,
        ..Scenario::default()
    };
    let (window, panel, _folder) = open_panel(cx, scenario, "dark-ocean");
    cx.update(|cx| panel.update(cx, |panel, cx| panel.select_connection("vault:1", cx)));
    frames(cx, window);
    assert_eq!(selected_id(cx, &panel).as_deref(), Some("vault:1"));
    open_menu(cx, window);
    assert!(shown(cx, window, "db-conn-check-vault:1"));
}

#[gpui_kit::test]
fn without_a_project_the_panel_shows_only_the_shared_empty_state(cx: &mut TestAppContext) {
    let (window, panel, _folder) = open_panel(cx, Scenario::default(), "dark-ocean");
    cx.update(|cx| panel.update(cx, |panel, cx| panel.set_project(None, None, cx)));
    frames(cx, window);
    assert!(shown(cx, window, "db-no-project"));
    assert!(shown(cx, window, "db-no-project-title"));
    assert!(!shown(cx, window, "db-toolbar"));
}

#[gpui_kit::test]
fn the_form_is_centred_and_spaces_its_fields_and_buttons(cx: &mut TestAppContext) {
    let (window, _panel, _folder) = open_panel(cx, Scenario::default(), "dark-ocean");
    click(cx, window, "db-add-btn");
    let form = bounds(cx, window, "db-connection-form");
    assert_eq!(form.size.width, px(420.0));
    assert!((form.center().x - px(PANEL_WIDTH_PX / 2.0)).abs() < px(0.5));
    let username = bounds(cx, window, "db-form-row-username");
    let password = bounds(cx, window, "db-form-row-password");
    assert_eq!(password.top() - username.bottom(), px(12.0));
    let cancel = bounds(cx, window, "db-form-cancel");
    let save = bounds(cx, window, "db-form-save");
    assert_eq!(cancel.top() - password.bottom(), px(24.0));
    assert_eq!(save.top() - password.bottom(), px(24.0));
    assert_eq!(
        bounds(cx, window, "db-form-row-name").left(),
        form.left() + px(16.0)
    );
}

#[gpui_kit::test]
fn the_driver_dropdown_matches_the_field_and_marks_the_current_driver(cx: &mut TestAppContext) {
    let (window, panel, _folder) = open_panel(cx, Scenario::default(), "dark-ocean");
    click(cx, window, "db-add-btn");
    let select = bounds(cx, window, "db-driver-select");
    assert_eq!(select.size.height, px(32.0));
    assert_eq!(
        select.size.width,
        bounds(cx, window, "db-form-row-name").size.width
    );
    assert!(!shown(cx, window, "db-driver-menu"));

    click(cx, window, "db-driver-select");
    assert!(cx.update(|cx| {
        panel
            .read(cx)
            .editing
            .as_ref()
            .is_some_and(|f| f.driver_menu_open)
    }));
    let menu = bounds(cx, window, "db-driver-menu");
    assert_eq!(menu.size.width, select.size.width);
    assert_eq!(menu.left(), select.left());
    assert_eq!(menu.top() - select.bottom(), px(4.0));
    let current = cx.update(|cx| {
        panel
            .read(cx)
            .editing
            .as_ref()
            .map(|form| form.draft.connection.driver)
            .expect("a form")
    });
    for driver in DatabaseDriver::ALL {
        let item = format!("db-driver-{}", driver.label());
        let check = format!("db-driver-check-{}", driver.label());
        let (has_item, has_check) = cx
            .update_window(window, |_, w, _| {
                (
                    w.try_find(item.clone()).is_some(),
                    w.try_find(check.clone()).is_some(),
                )
            })
            .expect("a window");
        assert!(has_item, "{item}");
        assert_eq!(has_check, driver == current, "{check}");
    }

    // Choosing another driver closes the menu and moves the check.
    let other = DatabaseDriver::ALL
        .into_iter()
        .find(|driver| *driver != current)
        .expect("another driver");
    let other_item = format!("db-driver-{}", other.label());
    cx.update_window(window, |_, w, cx| w.click(other_item.clone(), cx))
        .expect("a window");
    frames(cx, window);
    let chosen = cx.update(|cx| {
        panel
            .read(cx)
            .editing
            .as_ref()
            .map(|form| (form.draft.connection.driver, form.driver_menu_open))
            .expect("a form")
    });
    assert_eq!(chosen, (other, false));
    assert!(!shown(cx, window, "db-driver-menu"));
}

#[test]
fn the_name_placeholder_is_my_database_until_a_database_is_typed() {
    let mut draft = new_connection(None);
    assert_eq!(name_placeholder(&draft), "My database");
    draft.connection.database = "   ".to_owned();
    assert_eq!(name_placeholder(&draft), "My database");
    draft.connection.database = "orders".to_owned();
    assert_eq!(name_placeholder(&draft), "127.0.0.1/orders");
}

// The connection menu: a search field, a list that scrolls, and a height that fits the window.

const MAX_MENU_HEIGHT_PX: f32 = 420.0;

fn open_menu(cx: &mut TestAppContext, window: AnyWindowHandle) {
    click(cx, window, "db-connection-trigger");
}

fn press(cx: &mut TestAppContext, window: AnyWindowHandle, key: &str) {
    cx.update_window(window, |_, w, cx| w.press(key, cx))
        .expect("a window");
    frames(cx, window);
}

fn type_text(cx: &mut TestAppContext, window: AnyWindowHandle, text: &str) {
    cx.update_window(window, |_, w, cx| w.input(text, cx))
        .expect("a window");
    frames(cx, window);
}

/// The ids of the connections the open menu lists, top to bottom.
fn menu_rows(cx: &mut TestAppContext, panel: &Entity<DatabasePanel>) -> Vec<String> {
    cx.update(|cx| {
        let rows = panel.read(cx).menu_rows(cx);
        (0..rows.len())
            .filter_map(|row| rows.get(row).map(|c| c.id.clone()))
            .collect()
    })
}

fn menu_scenario() -> Scenario {
    Scenario {
        env: true,
        saved: 2,
        vault: 40,
    }
}

#[gpui_kit::test]
fn the_menu_is_capped_and_its_list_scrolls(cx: &mut TestAppContext) {
    let (window, panel, _folder) = open_panel(cx, menu_scenario(), "dark-ocean");
    open_menu(cx, window);
    let menu = bounds(cx, window, "db-connection-menu");
    let list = bounds(cx, window, "db-connection-list");
    assert!(menu.size.height <= px(MAX_MENU_HEIGHT_PX), "{menu:?}");
    assert!(menu.bottom() <= px(PANEL_HEIGHT_PX), "inside the window");
    assert!(list.size.height < px(43.0 * 28.0), "the list is cut short");
    assert!(
        cx.update(|cx| panel.read(cx).menu_scroll.max_offset().y) > px(0.0),
        "and scrolls"
    );
    assert!(shown(cx, window, "db-menu-add"), "the actions stay in view");
    assert!(bounds(cx, window, "db-menu-add").bottom() <= menu.bottom());
    assert!(shown(cx, window, "db-connection-heading"));
    assert!(labelled(cx, window, "Vault"));
}

#[gpui_kit::test]
fn a_short_window_shrinks_the_menu_to_the_room_below_the_trigger(cx: &mut TestAppContext) {
    let (window, _panel, _folder) = open_panel_sized(cx, menu_scenario(), "dark-ocean", 300.0);
    open_menu(cx, window);
    let trigger = bounds(cx, window, "db-connection-trigger");
    let menu = bounds(cx, window, "db-connection-menu");
    assert!(menu.bottom() <= px(300.0 - 8.0), "{menu:?}");
    assert!(menu.top() >= trigger.bottom());
    assert!(menu.size.height < px(MAX_MENU_HEIGHT_PX));
}

#[gpui_kit::test]
fn the_search_has_the_keyboard_when_the_menu_opens(cx: &mut TestAppContext) {
    let (window, panel, _folder) = open_panel(cx, menu_scenario(), "dark-ocean");
    open_menu(cx, window);
    assert!(shown(cx, window, "db-connection-search"));
    type_text(cx, window, "vault database 12");
    assert_eq!(
        cx.update(|cx| panel.read(cx).menu_query.clone()),
        "vault database 12"
    );
    assert_eq!(menu_rows(cx, &panel), vec!["vault:12".to_owned()]);
    // Opened again, the search starts empty.
    click(cx, window, "db-connection-trigger");
    open_menu(cx, window);
    assert_eq!(cx.update(|cx| panel.read(cx).menu_query.clone()), "");
}

#[gpui_kit::test]
fn typing_filters_both_groups_by_name_and_by_host_or_database(cx: &mut TestAppContext) {
    let (window, panel, _folder) = open_panel(cx, menu_scenario(), "dark-ocean");
    open_menu(cx, window);
    assert_eq!(menu_rows(cx, &panel).len(), 43);

    // By name, in the saved group only: the Vault heading goes.
    type_text(cx, window, "STAGING");
    assert_eq!(
        menu_rows(cx, &panel),
        vec!["manual-1".to_owned(), "manual-2".to_owned()]
    );
    assert!(shown(cx, window, "db-connection-heading"));
    assert!(!shown(cx, window, "db-vault-heading"));
    assert!(!shown(cx, window, "db-connection-no-matches"));

    // By database, which the Vault rows show as their target.
    press_clear(cx, window);
    type_text(cx, window, "orders_7");
    assert_eq!(menu_rows(cx, &panel), vec!["vault:7".to_owned()]);
    assert!(!shown(cx, window, "db-connection-heading"));
    assert!(shown(cx, window, "db-vault-heading"));

    // By host, in both groups: both headings stay.
    press_clear(cx, window);
    type_text(cx, window, "ORDERS");
    let rows = menu_rows(cx, &panel);
    assert_eq!(
        rows.first().map(String::as_str),
        Some("env"),
        ".env's database is orders.sqlite"
    );
    assert_eq!(rows.len(), 41);
    assert!(shown(cx, window, "db-connection-heading"));
    assert!(shown(cx, window, "db-vault-heading"));
}

/// Empties the search field the way a user does: select all, delete.
fn press_clear(cx: &mut TestAppContext, window: AnyWindowHandle) {
    press(cx, window, "cmd-a");
    press(cx, window, "backspace");
}

#[gpui_kit::test]
fn nothing_matching_says_so_and_keeps_the_actions(cx: &mut TestAppContext) {
    let (window, panel, _folder) = open_panel(cx, menu_scenario(), "dark-ocean");
    open_menu(cx, window);
    type_text(cx, window, "no such database");
    assert!(menu_rows(cx, &panel).is_empty());
    assert!(shown(cx, window, "db-connection-no-matches"));
    assert!(labelled(cx, window, "No matches"));
    assert!(!shown(cx, window, "db-connection-heading"));
    assert!(!shown(cx, window, "db-vault-heading"));
    assert!(shown(cx, window, "db-menu-add"));
    // Enter with nothing to pick keeps the menu open.
    press(cx, window, "enter");
    assert!(cx.update(|cx| panel.read(cx).menu_open));
    assert_eq!(selected_id(cx, &panel).as_deref(), Some("env"));
    click(cx, window, "db-menu-add");
    assert!(shown(cx, window, "db-connection-form"));
}

#[gpui_kit::test]
fn the_arrow_keys_move_the_highlight_and_enter_picks_the_row(cx: &mut TestAppContext) {
    let (window, panel, _folder) = open_panel(cx, menu_scenario(), "dark-ocean");
    open_menu(cx, window);
    // "database 1" keeps Vault databases 1 and 10 to 19, in that order.
    type_text(cx, window, "database 1");
    let rows = menu_rows(cx, &panel);
    assert_eq!(rows.len(), 11);
    assert_eq!(cx.update(|cx| panel.read(cx).menu_highlight), 0);
    press(cx, window, "down");
    press(cx, window, "down");
    assert_eq!(cx.update(|cx| panel.read(cx).menu_highlight), 2);
    press(cx, window, "up");
    assert_eq!(cx.update(|cx| panel.read(cx).menu_highlight), 1);
    press(cx, window, "up");
    press(cx, window, "up");
    assert_eq!(
        cx.update(|cx| panel.read(cx).menu_highlight),
        10,
        "wraps to the last row"
    );
    press(cx, window, "down");
    press(cx, window, "down");
    assert_eq!(cx.update(|cx| panel.read(cx).menu_highlight), 1);
    press(cx, window, "enter");
    assert_eq!(selected_id(cx, &panel).as_deref(), Some(rows[1].as_str()));
    assert!(
        !cx.update(|cx| panel.read(cx).menu_open),
        "picking closes it"
    );
}

#[gpui_kit::test]
fn the_highlight_scrolls_into_view(cx: &mut TestAppContext) {
    let (window, panel, _folder) = open_panel(cx, menu_scenario(), "dark-ocean");
    open_menu(cx, window);
    // Up from the first row wraps to the last, 43 rows down and out of sight.
    press(cx, window, "up");
    assert_eq!(cx.update(|cx| panel.read(cx).menu_highlight), 42);
    let list = bounds(cx, window, "db-connection-list");
    let last = bounds(cx, window, "db-conn-item-vault:40");
    assert!(
        last.bottom() <= list.bottom() && last.top() >= list.top(),
        "{last:?} in {list:?}"
    );
    press(cx, window, "down");
    let first = bounds(cx, window, "db-conn-item-env");
    assert!(first.top() >= list.top(), "back at the top");
}

#[gpui_kit::test]
fn escape_clears_the_search_first_then_closes_the_menu(cx: &mut TestAppContext) {
    let (window, panel, _folder) = open_panel(cx, menu_scenario(), "dark-ocean");
    open_menu(cx, window);
    type_text(cx, window, "orders");
    assert!(!cx.update(|cx| panel.read(cx).menu_query.is_empty()));
    press(cx, window, "escape");
    assert!(
        cx.update(|cx| panel.read(cx).menu_open),
        "the first Escape keeps the menu"
    );
    assert_eq!(cx.update(|cx| panel.read(cx).menu_query.clone()), "");
    assert_eq!(
        cx.update(|cx| panel.read(cx).menu_input.read(cx).value().to_string()),
        ""
    );
    assert_eq!(menu_rows(cx, &panel).len(), 43, "the full list is back");
    press(cx, window, "escape");
    assert!(!cx.update(|cx| panel.read(cx).menu_open));
    assert!(!shown(cx, window, "db-connection-menu"));
}

#[gpui_kit::test]
fn a_click_in_the_search_keeps_the_menu_open(cx: &mut TestAppContext) {
    let (window, panel, _folder) = open_panel(cx, menu_scenario(), "dark-ocean");
    open_menu(cx, window);
    click(cx, window, "db-connection-search");
    assert!(cx.update(|cx| panel.read(cx).menu_open));
    click(cx, window, "db-conn-item-vault:3");
    assert_eq!(selected_id(cx, &panel).as_deref(), Some("vault:3"));
    assert!(!cx.update(|cx| panel.read(cx).menu_open));
}

#[gpui_kit::test]
fn the_plain_list_scrolls_inside_the_panel(cx: &mut TestAppContext) {
    let scenario = Scenario {
        vault: 40,
        ..Scenario::default()
    };
    let (window, _panel, _folder) = open_panel(cx, scenario, "dark-ocean");
    let pick = bounds(cx, window, "db-pick");
    assert!(
        pick.bottom() <= px(PANEL_HEIGHT_PX),
        "inside the window: {pick:?}"
    );
    let vault = bounds(cx, window, "db-pick-vault");
    assert!(
        vault.size.height > pick.size.height,
        "the list is longer than the panel"
    );
    let before = vault.top();
    cx.update_window(window, |_, w, cx| {
        w.scroll(
            "db-pick",
            gpui_kit::ScrollDelta::Pixels(gpui_kit::point(px(0.0), px(-200.0))),
            cx,
        )
    })
    .expect("a window");
    frames(cx, window);
    assert!(
        bounds(cx, window, "db-pick-vault").top() < before,
        "it scrolled"
    );
}

#[test]
fn the_search_matches_names_hosts_and_databases_without_case() {
    let mut saved = saved_connection(1, true);
    saved.name = "Billing Replica".to_owned();
    let mut vault = vault_connection(1);
    vault.name = "Orders".to_owned();
    let all = vec![saved, vault];
    let ids = |query: &str| -> Vec<String> {
        let rows = PickerRows::new(&all, query);
        (0..rows.len())
            .filter_map(|row| rows.get(row).map(|c| c.id.clone()))
            .collect()
    };
    assert_eq!(ids(""), ["manual-1", "vault:1"]);
    assert_eq!(ids("  billing  "), ["manual-1"], "trimmed");
    assert_eq!(ids("REPLICA"), ["manual-1"]);
    assert_eq!(ids("db.staging"), ["manual-1"], "by host");
    assert_eq!(ids("10.0.0.5"), ["vault:1"], "by host");
    assert_eq!(ids("orders_1"), ["vault:1"], "by database");
    assert!(ids("nothing").is_empty());
    let rows = PickerRows::new(&all, "");
    assert_eq!((rows.connections.len(), rows.vault.len()), (1, 1));
    // The headings are list children too: heading, row, heading, row.
    assert_eq!((rows.child_index(0), rows.child_index(1)), (1, 3));
    let vault_only = PickerRows::new(&all, "orders");
    assert_eq!(vault_only.child_index(0), 1, "one heading above");
}

#[test]
fn stepping_wraps_and_an_empty_list_stays_at_the_first_row() {
    assert_eq!(step_row(0, 1, 3), 1);
    assert_eq!(step_row(2, 1, 3), 0);
    assert_eq!(step_row(0, -1, 3), 2);
    assert_eq!(step_row(5, 1, 0), 0);
}

#[test]
fn the_menu_height_is_the_smaller_of_420_and_the_room_it_has() {
    let trigger = Bounds::new(Point::new(px(4.0), px(4.0)), size(px(200.0), px(28.0)));
    let tall = menu_placement(Some(trigger), 900.0, 2000.0);
    assert!(!tall.opens_up);
    assert_eq!(tall.max_height, 420.0, "capped");
    // 300px window: below the trigger there are 300 - 32 - 4 - 8 = 256px.
    let short = menu_placement(Some(trigger), 300.0, 2000.0);
    assert!(!short.opens_up, "no more room above");
    assert_eq!(short.max_height, 256.0);
    // A menu that fits needs no flip, wherever the trigger is.
    let low = Bounds::new(Point::new(px(8.0), px(500.0)), size(px(200.0), px(32.0)));
    assert!(!menu_placement(Some(low), 600.0, 40.0).opens_up);
    // Near the bottom with a long list: more room above, so it opens upwards and fits there.
    let up = menu_placement(Some(low), 600.0, 2000.0);
    assert!(up.opens_up);
    assert_eq!(up.max_height, 420.0_f32.min(500.0 - 12.0));
    // Before the trigger is measured, the window still bounds it.
    let first = menu_placement(None, 300.0, 2000.0);
    assert_eq!(first.max_height, 284.0);
}

/// Renders each approved state offscreen to PNG, in Dark Ocean and Light. It opens no window on
/// screen and takes no focus: GPUI's headless renderer draws into a texture.
///
/// `CONN_DB_SHOTS_DIR=<dir> cargo test -p conn-app render_design_screenshots -- --ignored`
#[test]
#[cfg(target_os = "macos")]
#[ignore = "writes PNGs; set CONN_DB_SHOTS_DIR"]
fn render_design_screenshots() {
    let Some(dir) = std::env::var_os("CONN_DB_SHOTS_DIR") else {
        return;
    };
    let dir = Path::new(&dir);
    std::fs::create_dir_all(dir).expect("an output folder");
    let mut ctx = gpui_kit::HeadlessAppContext::with_platform(
        // `current_platform(true)` needs the main thread, which libtest does not give a test.
        std::sync::Arc::new(gpui_apple::AppleTextSystem::new()),
        std::sync::Arc::new(conn_assets::superhero::AppAssets),
        gpui_kit::platform::current_headless_renderer,
    );
    for (theme, label) in [("dark-ocean", "dark-ocean"), ("conn-light", "light")] {
        let tokens = tokens_for(theme);
        let (window, panel) = ctx.update(|cx| {
            gpui_kit::init(cx);
            conn_assets::fonts::register(cx);
            conn_ui::theme::apply_kit_theme(&tokens, cx);
            gpui_kit::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                        Point::default(),
                        size(px(PANEL_WIDTH_PX), px(PANEL_HEIGHT_PX)),
                    ))),
                    focus: false,
                    show: false,
                    ..Default::default()
                },
                cx,
                |window, cx| {
                    let tokens = tokens.clone();
                    cx.new(|cx| DatabasePanel::new(tokens, window, cx))
                },
            )
            .expect("a window")
        });
        let env_folder = project_folder(true);
        let bare_folder = project_folder(false);
        let shoot = |ctx: &mut gpui_kit::HeadlessAppContext, name: &str| {
            for _ in 0..3 {
                ctx.update_window(window, |_, w, c| w.render_frame(c))
                    .expect("a frame");
                ctx.run_until_parked();
            }
            let image = ctx.capture_screenshot(window).expect("a screenshot");
            image
                .save(dir.join(format!("{name}-{label}.png")))
                .expect("a saved PNG");
        };
        let set = |ctx: &mut gpui_kit::HeadlessAppContext,
                   root: &Path,
                   edit: &dyn Fn(&mut DatabasePanel, &mut gpui_kit::Context<'_, DatabasePanel>)| {
            ctx.update(|cx| {
                panel.update(cx, |panel, cx| {
                    seed(panel, cx, |store| *store = DatabaseStore::default());
                    panel.vault_connections.clear();
                    panel.vault_status = None;
                    panel.editing = None;
                    panel.place = None;
                    panel.set_project(
                        Some(PROJECT.to_owned()),
                        Some(root.to_string_lossy().into_owned()),
                        cx,
                    );
                    edit(panel, cx);
                });
            });
        };
        // (a) no .env, no Vault.
        set(&mut ctx, bare_folder.path(), &|_, _| {});
        shoot(&mut ctx, "a-empty-no-env");
        // (b) .env, a saved connection and Vault databases, disconnected: the plain list.
        set(&mut ctx, env_folder.path(), &|panel, cx| {
            seed(panel, cx, |store| {
                store.save_connection(&project(), saved_connection(1, true));
            });
            let token = panel.begin_vault_load_for_test();
            panel.finish_vault_load_for_test(token, (1..=2).map(vault_connection).collect(), cx);
            panel.disconnect(cx);
        });
        shoot(&mut ctx, "b-pick-connections-and-vault");
        // (c) Vault only: the list with just the Vault heading.
        set(&mut ctx, bare_folder.path(), &|panel, cx| {
            let token = panel.begin_vault_load_for_test();
            panel.finish_vault_load_for_test(token, vec![vault_connection(1)], cx);
        });
        shoot(&mut ctx, "c-pick-vault-only");
        // (d) a connection open: the toolbar with Disconnect.
        set(&mut ctx, env_folder.path(), &|_, _| {});
        shoot(&mut ctx, "d-connected-toolbar");
        // (e) the Add connection form, driver menu open, a field focused.
        set(&mut ctx, bare_folder.path(), &|_, _| {});
        ctx.update_window(window, |_, window, cx| {
            panel.update(cx, |panel, cx| {
                panel.begin_add_connection(false, window, cx);
                if let Some(form) = panel.editing.as_mut() {
                    form.driver_menu_open = true;
                    form.focus_field_for_test(window, cx);
                }
            });
        })
        .expect("a window");
        shoot(&mut ctx, "e-add-connection-form");
    }
}

/// Renders the open connection menu offscreen, in Dark Ocean and Light, with 40 Vault databases:
/// unfiltered, and filtered by a search.
///
/// `CONN_DB_SHOTS_DIR=<dir> cargo test -p conn-app render_connection_menu_screenshots -- --ignored`
#[test]
#[cfg(target_os = "macos")]
#[ignore = "writes PNGs; set CONN_DB_SHOTS_DIR"]
fn render_connection_menu_screenshots() {
    let Some(dir) = std::env::var_os("CONN_DB_SHOTS_DIR") else {
        return;
    };
    let dir = Path::new(&dir);
    std::fs::create_dir_all(dir).expect("an output folder");
    let mut ctx = gpui_kit::HeadlessAppContext::with_platform(
        std::sync::Arc::new(gpui_apple::AppleTextSystem::new()),
        std::sync::Arc::new(conn_assets::superhero::AppAssets),
        gpui_kit::platform::current_headless_renderer,
    );
    for (theme, label) in [("dark-ocean", "dark-ocean"), ("conn-light", "light")] {
        let tokens = tokens_for(theme);
        let (window, panel) = ctx.update(|cx| {
            gpui_kit::init(cx);
            conn_assets::fonts::register(cx);
            conn_ui::theme::apply_kit_theme(&tokens, cx);
            gpui_kit::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                        Point::default(),
                        size(px(PANEL_WIDTH_PX), px(PANEL_HEIGHT_PX)),
                    ))),
                    focus: false,
                    show: false,
                    ..Default::default()
                },
                cx,
                |window, cx| {
                    let tokens = tokens.clone();
                    cx.new(|cx| DatabasePanel::new(tokens, window, cx))
                },
            )
            .expect("a window")
        });
        let folder = project_folder(true);
        ctx.update(|cx| {
            panel.update(cx, |panel, cx| {
                seed(panel, cx, |store| *store = DatabaseStore::default());
                seed(panel, cx, |store| {
                    store.save_connection(&project(), saved_connection(1, true));
                });
                panel.set_project(
                    Some(PROJECT.to_owned()),
                    Some(folder.path().to_string_lossy().into_owned()),
                    cx,
                );
                let token = panel.begin_vault_load_for_test();
                panel.finish_vault_load_for_test(
                    token,
                    (1..=40).map(vault_connection).collect(),
                    cx,
                );
            });
        });
        let shoot = |ctx: &mut gpui_kit::HeadlessAppContext, name: &str| {
            for _ in 0..3 {
                ctx.update_window(window, |_, w, c| w.render_frame(c))
                    .expect("a frame");
                ctx.run_until_parked();
            }
            let image = ctx.capture_screenshot(window).expect("a screenshot");
            image
                .save(dir.join(format!("{name}-{label}.png")))
                .expect("a saved PNG");
        };
        ctx.update_window(window, |_, window, cx| {
            panel.update(cx, |panel, cx| panel.toggle_menu(window, cx));
        })
        .expect("a window");
        shoot(&mut ctx, "menu-unfiltered");
        // Scrolled to the end with the keyboard: the highlight stays in view.
        ctx.update(|cx| panel.update(cx, |panel, cx| panel.move_menu_highlight(-1, cx)));
        shoot(&mut ctx, "menu-scrolled-to-end");
        ctx.update_window(window, |_, window, cx| {
            panel.update(cx, |panel, cx| {
                panel.reset_menu_search(window, cx);
                panel.menu_input.update(cx, |input, cx| {
                    input.set_value("orders_1", window, cx);
                });
                panel.menu_query = "orders_1".to_owned();
                panel.menu_highlight = 0;
                cx.notify();
            });
        })
        .expect("a window");
        shoot(&mut ctx, "menu-filtered");
        ctx.update_window(window, |_, window, cx| {
            panel.update(cx, |panel, cx| {
                panel
                    .menu_input
                    .update(cx, |input, cx| input.set_value("zzz", window, cx));
                panel.menu_query = "zzz".to_owned();
                cx.notify();
            });
        })
        .expect("a window");
        shoot(&mut ctx, "menu-no-matches");
    }
}

/// The desktop lab's dummy Postgres (`lab-gpui/src/database.ts`): its tables, the `tasks` columns
/// and the rows `select * from "tasks" limit 100` returns, so a render shows what the lab shows.
#[derive(serde::Deserialize)]
struct LabFixture {
    tables: Vec<String>,
    columns: Vec<conn_database::DatabaseColumn>,
    result_columns: Vec<String>,
    rows: Vec<conn_database::DatabaseRow>,
    duration_ms: f64,
}

fn lab_fixture() -> LabFixture {
    serde_json::from_str(include_str!("lab_fixture.json")).expect("the lab fixture")
}

/// The lab's `.env` database (`envDatabase` in `databaseFixture.ts`).
fn lab_env_folder() -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("a temp dir");
    std::fs::write(
        dir.path().join(".env"),
        "DB_CONNECTION=pgsql\nDB_HOST=app-db.orbit\nDB_PORT=5432\nDB_DATABASE=conn_app\nDB_USERNAME=conn\n",
    )
    .expect("a .env file");
    dir
}

/// The lab's Vault database (`vaultDatabase` in `databaseFixture.ts`).
fn lab_vault_connection() -> PanelConnection {
    let mut connection = vault_connection(1);
    connection.id = "vault:orbit".to_owned();
    connection.name = "Orbit development".to_owned();
    connection.connection.host = "orbit-db".to_owned();
    connection.connection.database = "orbit_dev".to_owned();
    connection
}

/// What a finished load of the open connection would leave: its tables, `tasks` picked, and the
/// query `reply` for `sql` (rows, or an error).
fn show_lab_workspace(
    panel: &mut DatabasePanel,
    cx: &mut gpui_kit::Context<'_, DatabasePanel>,
    fixture: &LabFixture,
    sql: &str,
    reply: Result<(Vec<String>, Vec<conn_database::DatabaseRow>), &str>,
) {
    let connection = panel.selected_connection(cx).expect("an open connection");
    let key = conn_database::api::connection_key(&connection);
    let nonce = panel.refresh_nonce;
    panel.tables_load = Some(super::KeyedLoad {
        key: format!("{key}:{nonce}"),
        loading: false,
        data: Some(fixture.tables.clone()),
        error: None,
    });
    panel.picked = Some(super::PickedTable {
        key: key.clone(),
        table: "tasks".to_owned(),
    });
    panel.columns_load = Some(super::KeyedLoad {
        key: format!("{key}:tasks:{nonce}"),
        loading: false,
        data: Some(fixture.columns.clone()),
        error: None,
    });
    seed(panel, cx, |store| {
        store.set_sql(&project(), &connection.id, sql.to_owned());
    });
    panel.synced_sql = None;
    panel.tab = "rows";
    panel.query = Some(match reply {
        Ok((columns, rows)) => super::QueryState {
            key,
            result: Some(std::rc::Rc::new(DatabaseQueryResult {
                row_count: rows.len(),
                columns,
                rows,
                truncated: false,
                duration_ms: fixture.duration_ms,
            })),
            error: None,
        },
        Err(error) => super::QueryState {
            key,
            result: None,
            error: Some(error.to_owned()),
        },
    });
}

/// Renders the states the desktop lab shows (`?panel=database`) at the lab's panel size, in Dark
/// Ocean and Light, for a side-by-side check against the lab's own screenshots. It opens no window
/// on screen and takes no focus.
///
/// `CONN_DB_SHOTS_DIR=<dir> CONN_DB_SHOTS_PREFIX=after cargo test -p conn-panel-database
/// render_lab_parity_screenshots -- --ignored`
#[test]
#[cfg(target_os = "macos")]
#[ignore = "writes PNGs; set CONN_DB_SHOTS_DIR"]
fn render_lab_parity_screenshots() {
    use gpui_kit::Focusable as _;
    use gpui_kit::test::TestEventExt as _;

    const LAB_WIDTH_PX: f32 = 596.0;
    const NARROW_WIDTH_PX: f32 = 360.0;
    const LAB_HEIGHT_PX: f32 = 803.0;
    const LAB_SQL: &str = "select * from \"tasks\" limit 100";
    let Some(dir) = std::env::var_os("CONN_DB_SHOTS_DIR") else {
        return;
    };
    let dir = Path::new(&dir);
    std::fs::create_dir_all(dir).expect("an output folder");
    let prefix = std::env::var("CONN_DB_SHOTS_PREFIX").unwrap_or_else(|_| "native".to_owned());
    let fixture = lab_fixture();
    let rows = || Ok((fixture.result_columns.clone(), fixture.rows.clone()));
    let mut ctx = gpui_kit::HeadlessAppContext::with_platform(
        std::sync::Arc::new(gpui_apple::AppleTextSystem::new()),
        std::sync::Arc::new(conn_assets::superhero::AppAssets),
        gpui_kit::platform::current_headless_renderer,
    );
    for (theme, label, width) in [
        ("dark-ocean", "dark", LAB_WIDTH_PX),
        ("conn-light", "light", LAB_WIDTH_PX),
        ("dark-ocean", "dark-narrow", NARROW_WIDTH_PX),
        ("conn-light", "light-narrow", NARROW_WIDTH_PX),
    ] {
        let tokens = tokens_for(theme);
        let (window, frame) = ctx.update(|cx| {
            gpui_kit::init(cx);
            conn_assets::fonts::register(cx);
            conn_ui::theme::apply_kit_theme(&tokens, cx);
            gpui_kit::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                        Point::default(),
                        size(px(width), px(LAB_HEIGHT_PX)),
                    ))),
                    focus: false,
                    show: false,
                    ..Default::default()
                },
                cx,
                |window, cx| {
                    let panel = cx.new(|cx| DatabasePanel::new(tokens.clone(), window, cx));
                    let background =
                        conn_ui::color::to_hsla(conn_ui::chrome::card_solid_fill(&tokens));
                    cx.new(|_| LabFrame { panel, background })
                },
            )
            .expect("a window")
        });
        let panel = ctx.update(|cx| frame.read(cx).panel.clone());
        let env_folder = lab_env_folder();
        let bare_folder = project_folder(false);
        let settle = |ctx: &mut gpui_kit::HeadlessAppContext| {
            for _ in 0..3 {
                ctx.update_window(window, |_, w, c| w.render_frame(c))
                    .expect("a frame");
                ctx.run_until_parked();
            }
        };
        let shoot = |ctx: &mut gpui_kit::HeadlessAppContext, name: &str| {
            settle(ctx);
            let image = ctx.capture_screenshot(window).expect("a screenshot");
            image
                .save(dir.join(format!("{prefix}-{name}-{label}.png")))
                .expect("a saved PNG");
        };
        let hover = |ctx: &mut gpui_kit::HeadlessAppContext, at: Point<Pixels>| {
            ctx.update_window(window, |_, w, c| w.pointer_move(at, None, c))
                .expect("a pointer move");
            settle(ctx);
        };
        let center_of = |ctx: &mut gpui_kit::HeadlessAppContext, id: &'static str| {
            ctx.update_window(window, |_, w, _| w.find(id).bounds().center())
                .expect("a window")
        };
        let set = |ctx: &mut gpui_kit::HeadlessAppContext,
                   root: Option<&Path>,
                   vault: bool,
                   edit: &dyn Fn(&mut DatabasePanel, &mut gpui_kit::Context<'_, DatabasePanel>)| {
            ctx.update(|cx| {
                panel.update(cx, |panel, cx| {
                    seed(panel, cx, |store| *store = DatabaseStore::default());
                    panel.vault_connections.clear();
                    panel.vault_status = None;
                    panel.editing = None;
                    panel.menu_open = false;
                    panel.place = None;
                    panel.workspace_root = None;
                    if let Some(root) = root {
                        panel.set_project(
                            Some(PROJECT.to_owned()),
                            Some(root.to_string_lossy().into_owned()),
                            cx,
                        );
                    }
                    if vault {
                        let token = panel.begin_vault_load_for_test();
                        panel.finish_vault_load_for_test(token, vec![lab_vault_connection()], cx);
                    }
                    edit(panel, cx);
                    cx.notify();
                });
            });
        };
        let away = point_at(4.0, LAB_HEIGHT_PX - 4.0);

        // The lab's first view: `.env` open on `tasks`, its rows.
        set(&mut ctx, Some(env_folder.path()), true, &|panel, cx| {
            show_lab_workspace(panel, cx, &fixture, LAB_SQL, rows());
        });
        hover(&mut ctx, away);
        shoot(&mut ctx, "connected");
        for (name, id) in [
            ("hover-tool", "db-refresh-btn"),
            ("hover-run", "db-run-btn"),
            ("hover-picker", "db-connection-trigger"),
        ] {
            let at = center_of(&mut ctx, id);
            hover(&mut ctx, at);
            shoot(&mut ctx, name);
        }
        hover(&mut ctx, away);
        ctx.update_window(window, |_, window, cx| {
            panel.update(cx, |panel, cx| {
                let handle = panel.filter_input.read(cx).focus_handle(cx);
                window.focus(&handle, cx);
            });
        })
        .expect("a window");
        shoot(&mut ctx, "search-focus");
        ctx.update_window(window, |_, window, cx| {
            window.blur(cx);
            panel.update(cx, |panel, cx| {
                panel.tab = "structure";
                cx.notify();
            });
        })
        .expect("a window");
        shoot(&mut ctx, "structure");
        ctx.update_window(window, |_, window, cx| {
            panel.update(cx, |panel, cx| {
                panel.tab = "rows";
                panel.toggle_menu(window, cx);
            });
        })
        .expect("a window");
        shoot(&mut ctx, "menu");

        // SQL as it is typed: every key colours what stands there, finished or not, and the box
        // grows with it. The image shows the colours the editor's theme has for them.
        set(&mut ctx, Some(env_folder.path()), true, &|panel, cx| {
            show_lab_workspace(panel, cx, &fixture, "", rows());
            let query = panel.query.as_mut().expect("a query");
            query.result = Some(std::rc::Rc::new(wide_result(6, 500, true)));
        });
        settle(&mut ctx);
        let box_at = |ctx: &mut gpui_kit::HeadlessAppContext| {
            ctx.update_window(window, |_, w, _| w.find("db-sql-box").bounds())
                .expect("a window")
        };
        // How many of the box's pixels have the colour of `name`.
        let coloured = |ctx: &mut gpui_kit::HeadlessAppContext, name: &str| {
            let area = box_at(ctx);
            let wanted = ctx.update(|cx| {
                use gpui_kit::component::ActiveTheme as _;
                let style = cx.theme().highlight_theme.style(name);
                gpui_kit::Rgba::from(style.and_then(|s| s.color).expect("a syntax colour"))
            });
            let image = ctx.capture_screenshot(window).expect("a screenshot");
            let scale = image.width() as f32 / width;
            let inside =
                |x: u32, y: u32| area.contains(&point_at(x as f32 / scale, y as f32 / scale));
            let near = |pixel: &[u8]| {
                [wanted.r, wanted.g, wanted.b]
                    .iter()
                    .zip(pixel)
                    .all(|(want, got)| (want * 255.0 - f32::from(*got)).abs() <= 12.0)
            };
            image
                .enumerate_pixels()
                .filter(|(x, y, pixel)| inside(*x, *y) && near(&pixel.0))
                .count()
        };
        ctx.update_window(window, |_, window, cx| {
            window.activate_window();
            let handle = panel.read(cx).sql_input.focus_handle(cx);
            window.focus(&handle, cx);
        })
        .expect("a window");
        settle(&mut ctx);
        let type_sql = |ctx: &mut gpui_kit::HeadlessAppContext, text: &str| {
            ctx.update_window(window, |_, w, c| w.input(text, c))
                .expect("typed text");
            settle(ctx);
        };
        assert_eq!(coloured(&mut ctx, "keyword"), 0, "nothing typed yet");
        type_sql(&mut ctx, "select id fro");
        shoot(&mut ctx, "typing-unfinished");
        let one_word = coloured(&mut ctx, "keyword");
        assert!(one_word > 0, "`select` is coloured");
        assert_eq!(coloured(&mut ctx, "string"), 0);
        type_sql(&mut ctx, "m tasks where status = 'op");
        assert!(coloured(&mut ctx, "keyword") > one_word, "`from`, `where`");
        assert!(coloured(&mut ctx, "string") > 0, "an open string");
        let three_rows = box_at(&mut ctx).size.height;
        ctx.update_window(window, |_, w, c| {
            w.input("en'", c);
            for line in ["and priority > 2", "order by id", "limit 100"] {
                w.press("enter", c);
                w.input(line, c);
            }
        })
        .expect("typed lines");
        settle(&mut ctx);
        shoot(&mut ctx, "typing-lines");
        assert!(coloured(&mut ctx, "number") > 0, "`2` and `100`");
        assert!(box_at(&mut ctx).size.height > three_rows);
        ctx.update_window(window, |_, w, c| {
            for _ in 0..12 {
                w.press("enter", c);
                w.input("-- more", c);
            }
        })
        .expect("typed lines");
        shoot(&mut ctx, "typing-scrolled");
        assert_eq!(box_at(&mut ctx).size.height, px(12.0 * 18.0 + 12.0));
        ctx.update_window(window, |_, window, cx| window.blur(cx))
            .expect("a window");

        // While its query runs the play button turns into a spinner.
        ctx.update(|cx| {
            panel.update(cx, |panel, cx| panel.run_current_sql(cx));
        });
        shoot(&mut ctx, "running");

        // Vault's database open: its mark in the trigger, and the menu's check beside it.
        set(&mut ctx, Some(env_folder.path()), true, &|panel, cx| {
            panel.select_connection("vault:orbit", cx);
            show_lab_workspace(panel, cx, &fixture, LAB_SQL, Ok((Vec::new(), Vec::new())));
            panel.query = None;
        });
        shoot(&mut ctx, "vault-connected");
        ctx.update_window(window, |_, window, cx| {
            panel.update(cx, |panel, cx| panel.toggle_menu(window, cx));
        })
        .expect("a window");
        shoot(&mut ctx, "vault-menu");

        // A failing query, then one that returns no rows.
        set(&mut ctx, Some(env_folder.path()), true, &|panel, cx| {
            panel.select_connection("vault:orbit", cx);
            show_lab_workspace(
                panel,
                cx,
                &fixture,
                "select * from nope",
                Err("no such table: nope"),
            );
        });
        shoot(&mut ctx, "query-error");
        set(&mut ctx, Some(env_folder.path()), true, &|panel, cx| {
            panel.select_connection("vault:orbit", cx);
            show_lab_workspace(
                panel,
                cx,
                &fixture,
                "select 1 where 1 = 0",
                Ok((vec!["?column?".to_owned()], Vec::new())),
            );
        });
        shoot(&mut ctx, "zero-rows");

        // The Add connection form, seeded from `.env` as the lab's "Add connection…" is.
        set(&mut ctx, Some(env_folder.path()), true, &|panel, cx| {
            panel.select_connection("vault:orbit", cx);
        });
        ctx.update_window(window, |_, window, cx| {
            panel.update(cx, |panel, cx| panel.begin_add_connection(true, window, cx));
        })
        .expect("a window");
        shoot(&mut ctx, "form");
        let at = center_of(&mut ctx, "db-form-cancel");
        hover(&mut ctx, at);
        shoot(&mut ctx, "form-hover-cancel");
        hover(&mut ctx, away);

        // No database at all, then databases but none open, then no project.
        set(&mut ctx, Some(bare_folder.path()), false, &|_, _| {});
        shoot(&mut ctx, "empty");
        set(&mut ctx, Some(env_folder.path()), true, &|panel, cx| {
            panel.disconnect(cx);
        });
        shoot(&mut ctx, "pick");
        set(&mut ctx, None, false, &|_, _| {});
        shoot(&mut ctx, "no-project");
    }
}

/// The app's card behind the panel, which paints no background of its own.
struct LabFrame {
    panel: Entity<DatabasePanel>,
    background: gpui_kit::Hsla,
}

impl gpui_kit::Render for LabFrame {
    fn render(
        &mut self,
        _: &mut gpui_kit::Window,
        _: &mut gpui_kit::Context<'_, Self>,
    ) -> impl gpui_kit::IntoElement {
        use gpui_kit::{ParentElement as _, Styled as _};
        gpui_kit::div()
            .size_full()
            .bg(self.background)
            .child(self.panel.clone())
    }
}

fn point_at(x: f32, y: f32) -> Point<Pixels> {
    gpui_kit::point(px(x), px(y))
}

fn busy(cx: &mut TestAppContext, panel: &Entity<DatabasePanel>) -> bool {
    cx.read(|cx| panel.read(cx).has_active_or_unsaved_query(cx))
}

#[gpui_kit::test]
fn an_idle_panel_blocks_no_reload(cx: &mut TestAppContext) {
    let (_window, panel, _folder) = open_panel(cx, Scenario::default(), "dark-ocean");
    assert!(!busy(cx, &panel));
}

#[gpui_kit::test]
fn a_query_waiting_for_its_thread_counts_as_busy_until_it_goes(cx: &mut TestAppContext) {
    let (_window, panel, _folder) = open_panel(cx, Scenario::default(), "dark-ocean");
    let owner = conn_state::PanelOwner::new("env-a", "thread-elsewhere");
    cx.update(|cx| {
        panel.update(cx, |panel, cx| {
            panel
                .queue_sql(&owner, "select 1".to_owned(), cx)
                .expect("queued");
        })
    });
    assert!(
        busy(cx, &panel),
        "an accepted query waits in PendingQueries"
    );
    cx.update(|cx| panel.update(cx, |panel, _| panel.forget_owner(&owner)));
    assert!(!busy(cx, &panel));
}

/// Vault answers a load and a query after the user has gone to another thread. Its own draft and
/// results stay, nothing runs, and the first thread's query waits for that thread.
#[gpui_kit::test]
fn a_late_vault_reply_leaves_another_threads_draft_alone(cx: &mut TestAppContext) {
    let scenario = Scenario {
        vault: 1,
        ..Scenario::default()
    };
    let (window, panel, folder) = open_panel(cx, scenario, "dark-ocean");
    let root = folder.path().to_string_lossy().into_owned();
    let first = conn_state::PanelOwner::new("env-a", "thread-a");
    let second = conn_state::PanelOwner::new("env-a", "thread-b");
    let draft = |cx: &mut TestAppContext, sql: &str| {
        cx.update(|cx| {
            panel.update(cx, |panel, cx| {
                panel.select_connection("vault:1", cx);
                panel.set_agent_sql(sql.to_owned(), cx);
            });
        });
        frames(cx, window);
    };
    cx.update(|cx| panel.update(cx, |panel, _| panel.set_owner(Some(first.clone()))));
    draft(cx, "select 'a'");
    click(cx, window, "db-sql-box");
    press(cx, window, "cmd-enter");
    let (run, load) = cx.update(|cx| {
        panel.update(cx, |panel, cx| {
            let run = panel.runs.last().expect("a running query").id;
            let load = panel.begin_vault_load_for_test();
            panel
                .queue_sql(&first, "select 'queued'".to_owned(), cx)
                .expect("queued");
            panel.set_owner(Some(second.clone()));
            panel.set_project(Some("project-2".to_owned()), Some(root), cx);
            (run, load)
        })
    });
    draft(cx, "select 'b'");

    cx.update(|cx| {
        panel.update(cx, |panel, cx| {
            panel.finish_vault_load_for_test(load, vec![vault_connection(1)], cx);
            panel.finish_run(run, Ok(wide_result(1, 1, false)), cx);
        });
    });
    frames(cx, window);
    cx.update(|cx| {
        let panel = panel.read(cx);
        assert_eq!(panel.sql_for_test(cx).as_deref(), Some("select 'b'"));
        assert_eq!(panel.sql_input.read(cx).value().as_ref(), "select 'b'");
        assert!(panel.query.is_none(), "the first thread's rows stay away");
        assert_eq!((panel.run_id, panel.runs.len()), (1, 0));
        assert_eq!(
            panel.pending_sql_for_test(&first).as_deref(),
            Some("select 'queued'")
        );
    });
    assert!(!shown(cx, window, "db-results-header"));

    // Back in the first thread its query lands in the editor and waits for the user.
    let root = folder.path().to_string_lossy().into_owned();
    cx.update(|cx| {
        panel.update(cx, |panel, cx| {
            panel.set_owner(Some(first.clone()));
            panel.set_project(Some(PROJECT.to_owned()), Some(root), cx);
        });
    });
    frames(cx, window);
    cx.update(|cx| {
        let panel = panel.read(cx);
        assert_eq!(panel.sql_input.read(cx).value().as_ref(), "select 'queued'");
        assert_eq!(panel.run_id, 1, "never run by itself");
    });
}

#[gpui_kit::test]
fn a_failed_save_of_the_sql_counts_as_unsaved(cx: &mut TestAppContext) {
    let (_window, panel, _folder) = open_panel(cx, Scenario::default(), "dark-ocean");
    cx.update(|cx| panel.update(cx, |panel, cx| panel.note_persisted_for_test(false, cx)));
    assert!(
        busy(cx, &panel),
        "SQL the store could not write lives only here"
    );
    cx.update(|cx| panel.update(cx, |panel, cx| panel.note_persisted_for_test(true, cx)));
    assert!(!busy(cx, &panel));
}

/// The runs `run_sql` and `run_agent_query` keep until the runner answers. A real runner call is
/// not started here: its answer comes on the shared Tokio runtime, which the deterministic test
/// scheduler refuses (and aborts on once the test has ended).
#[gpui_kit::test]
fn a_running_query_counts_as_busy(cx: &mut TestAppContext) {
    let scenario = Scenario {
        env: true,
        ..Scenario::default()
    };
    let (_window, panel, _folder) = open_panel(cx, scenario, "dark-ocean");
    let (first, second) = cx.update(|cx| {
        panel.update(cx, |panel, cx| {
            let connection = panel.selected_connection(cx).expect("a connection");
            let first = panel.begin_run(&connection, "select 1".to_owned(), cx);
            (
                first,
                panel.begin_run(&connection, "select 2".to_owned(), cx),
            )
        })
    });
    let finish = |cx: &mut TestAppContext, id: u64| {
        cx.update(|cx| {
            panel.update(cx, |panel, cx| {
                panel.finish_run(id, Ok(wide_result(1, id as usize, false)), cx);
            });
        });
    };
    assert!(busy(cx, &panel), "two runs have not answered yet");
    finish(cx, second);
    assert!(
        busy(cx, &panel),
        "a superseded run still holds its connection"
    );
    cx.update(|cx| {
        assert!(
            panel.read(cx).active_run(cx).is_none(),
            "but blocks no other"
        )
    });
    finish(cx, first);
    finish(cx, first);
    assert!(!busy(cx, &panel));
    let rows = cx.update(|cx| {
        let query = panel.read(cx).query.as_ref().expect("a query");
        query.result.as_ref().map(|result| result.row_count)
    });
    assert_eq!(rows, Some(second as usize), "the newer answer stays");
}

/// A query still runs after a visit to another project, or after a disconnect: back on its
/// connection the panel is busy until the answer, which it shows.
#[gpui_kit::test]
fn a_query_stays_busy_through_a_visit_to_another_project(cx: &mut TestAppContext) {
    let scenario = Scenario {
        env: true,
        ..Scenario::default()
    };
    let (window, panel, folder) = open_panel(cx, scenario, "dark-ocean");
    let root = folder.path().to_string_lossy().into_owned();
    let go = |cx: &mut TestAppContext, project: &str| {
        cx.update(|cx| {
            panel.update(cx, |panel, cx| {
                panel.set_project(Some(project.to_owned()), Some(root.clone()), cx);
            });
        });
        frames(cx, window);
    };
    let started = |cx: &mut TestAppContext| {
        cx.update(|cx| {
            let panel = panel.read(cx);
            (panel.run_id, panel.runs.len())
        })
    };
    // Every way to run what the editor holds.
    let try_to_run = |cx: &mut TestAppContext| {
        click(cx, window, "db-run-btn");
        click(cx, window, "db-sql-box");
        press(cx, window, "cmd-enter");
        press(cx, window, "ctrl-enter");
    };
    click(cx, window, "db-sql-box");
    cx.simulate_input(window, "select pg_sleep(60)");
    press(cx, window, "cmd-enter");
    assert_eq!(started(cx), (1, 1));

    // The other project has the same `.env` database: it is not busy with this one's query.
    go(cx, "project-2");
    cx.update(|cx| assert!(panel.read(cx).active_run(cx).is_none()));
    go(cx, PROJECT);
    assert_eq!(
        cx.update(|cx| panel.read(cx).sql_for_test(cx)).as_deref(),
        Some("select pg_sleep(60)")
    );
    assert!(labelled(cx, window, "Running…"));
    try_to_run(cx);
    assert_eq!(started(cx), (1, 1), "still the one request");

    click(cx, window, "db-disconnect-btn");
    click(cx, window, "db-pick-row-env");
    try_to_run(cx);
    assert_eq!(started(cx), (1, 1), "nor after a disconnect");

    answer(cx, &panel, Ok(wide_result(2, 3, false)));
    frames(cx, window);
    assert!(!labelled(cx, window, "Running…"));
    assert!(shown(cx, window, "db-results-header"), "its answer shows");
    press(cx, window, "cmd-enter");
    assert_eq!(started(cx), (2, 1), "a fresh run is possible");
}

/// A double click on a table browses it once. Another table is a choice of its own and takes
/// over the results.
#[gpui_kit::test]
fn a_table_clicked_twice_is_browsed_once(cx: &mut TestAppContext) {
    let scenario = Scenario {
        env: true,
        ..Scenario::default()
    };
    let (window, panel, _folder) = open_panel(cx, scenario, "dark-ocean");
    let fixture = lab_fixture();
    cx.update(|cx| {
        panel.update(cx, |panel, cx| {
            show_lab_workspace(panel, cx, &fixture, "", Ok((Vec::new(), Vec::new())));
            cx.notify();
        });
    });
    frames(cx, window);
    const USERS: &str = "panel.database.table.users";
    let submitted = |cx: &mut TestAppContext| {
        cx.update(|cx| {
            let panel = panel.read(cx);
            let statements = panel.runs.iter().map(|run| run.statement.clone());
            (panel.run_id, statements.collect::<Vec<_>>())
        })
    };
    cx.update_window(window, |_, w, cx| w.double_click(USERS, cx))
        .expect("a window");
    frames(cx, window);
    click(cx, window, USERS);
    let (count, statements) = submitted(cx);
    assert_eq!((count, statements.len()), (1, 1), "{statements:?}");
    assert!(statements[0].contains("users"));

    answer(cx, &panel, Ok(wide_result(2, 7, false)));
    frames(cx, window);
    let rows = |cx: &mut TestAppContext| {
        cx.update(|cx| {
            let query = panel.read(cx).query.as_ref().expect("a query");
            query.result.as_ref().map(|result| result.row_count)
        })
    };
    assert_eq!(rows(cx), Some(7), "the first request's answer shows");

    click(cx, window, USERS);
    assert_eq!(submitted(cx).0, 2, "it can be browsed again");
    click(cx, window, "panel.database.table.tasks");
    let (count, statements) = submitted(cx);
    assert_eq!(count, 3, "another table is not held back");
    assert!(statements[1].contains("tasks"));
    answer(cx, &panel, Ok(wide_result(2, 9, false)));
    let late = cx.update(|cx| panel.read(cx).runs[0].id);
    cx.update(|cx| {
        panel.update(cx, |panel, cx| {
            panel.finish_run(late, Ok(wide_result(2, 1, false)), cx);
        });
    });
    assert_eq!(rows(cx), Some(9), "the chosen table's rows stay");
}

#[gpui_kit::test]
fn sql_typed_with_nowhere_to_file_it_is_unsaved(cx: &mut TestAppContext) {
    let (window, panel, _folder) = open_panel(cx, Scenario::default(), "dark-ocean");
    cx.update(|cx| panel.update(cx, |panel, cx| panel.set_project(None, None, cx)));
    cx.update_window(window, |_, window, cx| {
        panel.update(cx, |panel, cx| {
            panel.sql_input.update(cx, |state, cx| {
                state.set_value("select 2", window, cx);
                // What a keystroke in the editor reports.
                cx.emit(gpui_kit::component::input::InputEvent::Change);
            });
        });
    })
    .expect("window");
    cx.run_until_parked();
    assert!(busy(cx, &panel), "no project or connection holds this SQL");
}

/// Opens a panel made by `build` in a window of its own, on the app's shared store.
fn open_another(
    cx: &mut TestAppContext,
    build: impl FnOnce(
        &mut gpui_kit::Window,
        &mut gpui_kit::Context<'_, DatabasePanel>,
    ) -> DatabasePanel
    + 'static,
) -> (AnyWindowHandle, Entity<DatabasePanel>) {
    let (window, panel) = cx.update(|cx| {
        gpui_kit::init(cx);
        gpui_kit::open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                    Point::default(),
                    size(px(PANEL_WIDTH_PX), px(PANEL_HEIGHT_PX)),
                ))),
                ..Default::default()
            },
            cx,
            |window, cx| cx.new(|cx| build(window, cx)),
        )
        .expect("a window")
    });
    frames(cx, window);
    (window, panel)
}

/// A thread's panel on `project` (a key as threads have it), without a folder.
fn open_thread(
    cx: &mut TestAppContext,
    project: Option<&str>,
) -> (AnyWindowHandle, Entity<DatabasePanel>) {
    let project = project.map(str::to_owned);
    open_another(cx, move |window, cx| {
        let mut panel = DatabasePanel::new(tokens_for("dark-ocean"), window, cx);
        panel.set_project(project, None, cx);
        panel
    })
}

fn open_general(
    cx: &mut TestAppContext,
    panel_id: &'static str,
) -> (AnyWindowHandle, Entity<DatabasePanel>) {
    open_another(cx, move |window, cx| {
        DatabasePanel::general(panel_id, tokens_for("dark-ocean"), window, cx)
    })
}

/// Fills in and saves the form of a new connection called `name`. Returns its id.
fn add_connection(
    cx: &mut TestAppContext,
    window: AnyWindowHandle,
    panel: &Entity<DatabasePanel>,
    name: &str,
) -> String {
    let id = cx
        .update_window(window, |_, window, cx| {
            panel.update(cx, |panel, cx| {
                panel.begin_add_connection(true, window, cx);
                let form = panel.editing.as_mut().expect("a form");
                form.draft.name = name.to_owned();
                form.draft.connection.driver = DatabaseDriver::Sqlite;
                form.draft.connection.database = format!("/nonexistent/{name}.sqlite");
                let id = form.draft.id.clone();
                panel.save_editing(window, cx);
                id
            })
        })
        .expect("a window");
    frames(cx, window);
    id
}

/// Types `sql` over what the editor holds.
fn type_sql(
    cx: &mut TestAppContext,
    window: AnyWindowHandle,
    panel: &Entity<DatabasePanel>,
    sql: &str,
) {
    cx.update_window(window, |_, window, cx| {
        panel.update(cx, |panel, cx| {
            panel.sql_input.update(cx, |state, cx| {
                state.set_value(sql.to_owned(), window, cx);
                cx.emit(gpui_kit::component::input::InputEvent::Change);
            });
        });
    })
    .expect("a window");
    cx.run_until_parked();
    frames(cx, window);
}

fn names(cx: &mut TestAppContext, panel: &Entity<DatabasePanel>) -> Vec<String> {
    cx.read(|cx| {
        let connections = panel.read(cx).connections(cx);
        connections.into_iter().map(|c| c.name).collect()
    })
}

fn editor(cx: &mut TestAppContext, panel: &Entity<DatabasePanel>) -> String {
    cx.read(|cx| panel.read(cx).sql_input.read(cx).value().to_string())
}

fn choose(cx: &mut TestAppContext, panel: &Entity<DatabasePanel>, id: &str) {
    cx.update(|cx| panel.update(cx, |panel, cx| panel.select_connection(id, cx)));
    cx.run_until_parked();
}

fn on_disk(path: &Path) -> DatabaseStore {
    let json = std::fs::read_to_string(path).expect("a saved file");
    DatabaseStore::from_persisted_json(&json).expect("a readable file")
}

#[gpui_kit::test]
fn two_database_panels_never_undo_each_others_saves(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().expect("a temp dir");
    let path = dir.path().join("database.json");
    cx.update(|cx| SharedStore::start_at(Some(path.clone()), cx));
    let (window_a, a) = open_thread(cx, Some(PROJECT));
    let (window_b, b) = open_thread(cx, Some(PROJECT));

    add_connection(cx, window_a, &a, "first");
    let second = add_connection(cx, window_b, &b, "second");
    type_sql(cx, window_b, &b, "select 2");
    for panel in [&a, &b] {
        assert_eq!(names(cx, panel), ["first", "second"]);
    }
    let saved = on_disk(&path);
    let saved_names: Vec<&str> = saved
        .saved_connections(&project())
        .iter()
        .map(|c| c.name.as_str())
        .collect();
    assert_eq!(saved_names, ["first", "second"]);
    assert_eq!(saved.sql(&project(), &second), "select 2");

    // The SQL is the project's: the other panel's editor follows, so typing there adds to it.
    frames(cx, window_a);
    assert_eq!(editor(cx, &a), "select 2");
    type_sql(cx, window_a, &a, "select 2, 3");
    frames(cx, window_b);
    assert_eq!(editor(cx, &b), "select 2, 3");
    // A panel on another project keeps its own, in the same file.
    let (window_c, c) = open_thread(cx, Some("project-2"));
    assert!(names(cx, &c).is_empty());
    add_connection(cx, window_c, &c, "third");
    assert_eq!(names(cx, &a), ["first", "second"]);

    // The next start of the app reads all of it.
    cx.update(|cx| SharedStore::start_at(Some(path.clone()), cx));
    let (_, again) = open_thread(cx, Some(PROJECT));
    assert_eq!(names(cx, &again), ["first", "second"]);
    assert_eq!(editor(cx, &again), "select 2, 3");

    // Removing a connection in one panel removes it in the other.
    cx.update(|cx| b.update(cx, |b, cx| b.delete_selected_connection(cx)));
    cx.run_until_parked();
    for panel in [&a, &b] {
        assert_eq!(names(cx, panel), ["first"]);
    }
    assert_eq!(selected_id(cx, &a), None);
}

#[gpui_kit::test]
fn a_stale_connection_form_overwrites_nothing(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().expect("a temp dir");
    let path = dir.path().join("database.json");
    cx.update(|cx| SharedStore::start_at(Some(path.clone()), cx));
    let (window_a, a) = open_thread(cx, Some(PROJECT));
    let (window_b, b) = open_thread(cx, Some(PROJECT));
    for (removed, reason) in [
        (true, "This connection was removed in another panel"),
        (false, "This connection was changed in another panel"),
    ] {
        let id = add_connection(cx, window_a, &a, "shop");
        let edit = |cx: &mut TestAppContext,
                    window: AnyWindowHandle,
                    panel: &Entity<DatabasePanel>,
                    host: &str| {
            cx.update_window(window, |_, window, cx| {
                panel.update(cx, |panel, cx| {
                    panel.begin_edit_selected(window, cx);
                    let form = panel.editing.as_mut().expect("a form");
                    form.draft.connection.host = host.to_owned();
                });
            })
            .expect("a window");
            frames(cx, window);
        };
        edit(cx, window_a, &a, "typed-in-a");
        if removed {
            cx.update(|cx| b.update(cx, |b, cx| b.delete_selected_connection(cx)));
        } else {
            edit(cx, window_b, &b, "saved-in-b");
            click(cx, window_b, "db-form-save");
        }
        cx.run_until_parked();
        let result_of_b = on_disk(&path);

        // Save, and Enter in a field, write nothing.
        frames(cx, window_a);
        click(cx, window_a, "db-form-save");
        cx.update_window(window_a, |_, window, cx| {
            a.update(cx, |a, cx| a.save_editing(window, cx));
        })
        .expect("a window");
        frames(cx, window_a);
        assert_eq!(on_disk(&path), result_of_b, "removed: {removed}");
        cx.read(|cx| {
            let form = a.read(cx).editing.as_ref().expect("the form stays");
            assert_eq!(form.draft.connection.host, "typed-in-a");
            assert_eq!(form.draft.name, "shop");
            let message = form.conflict.expect("a reason").message();
            assert!(message.starts_with(reason), "{message}");
        });
        assert!(shown(cx, window_a, "db-form-conflict"), "and says why");
        assert!(!shown(cx, window_a, "db-form-save"));

        // What was typed can become a connection of its own, beside what B left.
        click(cx, window_a, "db-form-save-new");
        assert!(cx.read(|cx| a.read(cx).editing.is_none()));
        let saved = on_disk(&path);
        let hosts: Vec<(bool, &str)> = saved
            .saved_connections(&project())
            .iter()
            .filter(|c| c.name == "shop")
            .map(|c| (c.id == id, c.connection.host.as_str()))
            .collect();
        if removed {
            assert_eq!(hosts, [(false, "typed-in-a")], "the removed one stays away");
            cx.update(|cx| a.update(cx, |a, cx| a.delete_selected_connection(cx)));
        } else {
            assert_eq!(hosts, [(true, "saved-in-b"), (false, "typed-in-a")]);
        }
    }
}

#[gpui_kit::test]
fn a_failed_write_keeps_the_earlier_file_and_counts_as_unsaved(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().expect("a temp dir");
    let path = dir.path().join("database.json");
    cx.update(|cx| SharedStore::start_at(Some(path.clone()), cx));
    let (window_a, a) = open_thread(cx, Some(PROJECT));
    let (_, b) = open_thread(cx, Some(PROJECT));
    let id = add_connection(cx, window_a, &a, "first");
    type_sql(cx, window_a, &a, "select 1");
    assert!(!busy(cx, &a));
    let earlier = on_disk(&path);

    // Nothing can be written where the writer puts its new file.
    let blocked = dir.path().join("database.json.tmp");
    std::fs::create_dir(&blocked).expect("a folder in the way");
    type_sql(cx, window_a, &a, "select 2");
    assert!(busy(cx, &a), "the SQL lives only in this process");
    assert!(busy(cx, &b), "whichever panel is asked");
    assert_eq!(on_disk(&path), earlier);

    std::fs::remove_dir(&blocked).expect("out of the way");
    type_sql(cx, window_a, &a, "select 3");
    assert!(!busy(cx, &a));
    assert!(!busy(cx, &b));
    assert_eq!(on_disk(&path).sql(&project(), &id), "select 3");
}

/// The new copy of an update read the file when it started. It takes what the old copy wrote since,
/// and never writes its older state over that.
#[gpui_kit::test]
fn a_panel_follows_what_another_conn_wrote_last(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().expect("a temp dir");
    let path = dir.path().join("database.json");
    cx.update(|cx| SharedStore::start_at(Some(path.clone()), cx));
    let (window, panel) = open_thread(cx, Some(PROJECT));
    let id = add_connection(cx, window, &panel, "first");
    type_sql(cx, window, &panel, "select 1");

    let mut later = on_disk(&path);
    later.set_sql(&project(), &id, "select 'later'".to_owned());
    std::fs::write(&path, later.to_persisted_json().expect("json")).expect("the other Conn");
    cx.update(DatabasePanel::reload_saved);
    frames(cx, window);
    assert_eq!(editor(cx, &panel), "select 'later'");
    type_sql(cx, window, &panel, "select 'later', 2");
    assert_eq!(on_disk(&path).sql(&project(), &id), "select 'later', 2");
}

/// `database.json` as Conn wrote it before General had a place in it.
const EARLIER_FILE: &str = r#"{
  "byProjectKey": {
    "project-1": {
      "connection": "aaaa1111",
      "connections": [
        {
          "id": "aaaa1111", "name": "Staging", "source": "manual", "driver": "pgsql",
          "host": "db.example.test", "port": 5432, "database": "app", "username": "reader",
          "password": "synthetic-password"
        }
      ],
      "sqlByConnection": { "aaaa1111": "select 1", "env": "select 'env'" }
    },
    "mini/project-1": { "connection": "", "connections": [], "sqlByConnection": {} }
  }
}"#;

#[gpui_kit::test]
fn an_earlier_database_file_loads_and_is_kept_as_it_was(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().expect("a temp dir");
    let path = dir.path().join("database.json");
    std::fs::write(&path, EARLIER_FILE).expect("an earlier file");
    cx.update(|cx| SharedStore::start_at(Some(path.clone()), cx));
    let (window, panel) = open_thread(cx, Some(PROJECT));
    assert_eq!(names(cx, &panel), ["Staging"]);
    assert_eq!(selected_id(cx, &panel).as_deref(), Some("aaaa1111"));
    assert_eq!(editor(cx, &panel), "select 1");
    let json = |text: &str| serde_json::from_str::<serde_json::Value>(text).expect("json");
    assert_eq!(
        json(&std::fs::read_to_string(&path).expect("file")),
        json(EARLIER_FILE)
    );

    // A save changes its own part and nothing else.
    type_sql(cx, window, &panel, "select 2");
    let mut wanted = json(EARLIER_FILE);
    wanted["byProjectKey"]["project-1"]["sqlByConnection"]["aaaa1111"] = "select 2".into();
    assert_eq!(json(&std::fs::read_to_string(&path).expect("file")), wanted);
}

#[gpui_kit::test]
fn general_database_panels_keep_their_own_sql(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().expect("a temp dir");
    let path = dir.path().join("database.json");
    cx.update(|cx| SharedStore::start_at(Some(path.clone()), cx));
    let (window_a, a) = open_general(cx, "window-a");
    let (window_b, b) = open_general(cx, "window-b");
    let id = add_connection(cx, window_a, &a, "shared");
    assert_eq!(names(cx, &b), ["shared"]);
    assert_eq!(selected_id(cx, &b), None, "A's choice is A's");
    choose(cx, &b, &id);
    frames(cx, window_b);
    type_sql(cx, window_a, &a, "select 'a'");
    type_sql(cx, window_b, &b, "select 'b'");
    frames(cx, window_a);
    assert_eq!(editor(cx, &a), "select 'a'");
    assert_eq!(editor(cx, &b), "select 'b'");

    // A thread sees none of it, whatever its project is called.
    for name in ["general", "General", "window-a", "default", ""] {
        let (_, thread) = open_thread(cx, Some(name));
        assert!(names(cx, &thread).is_empty(), "{name:?}");
        assert_eq!(selected_id(cx, &thread), None, "{name:?}");
    }

    // After a restart each id gets its choice and SQL back; a new id starts with neither.
    cx.update(|cx| SharedStore::start_at(Some(path.clone()), cx));
    let (_, a) = open_general(cx, "window-a");
    let (_, b) = open_general(cx, "window-b");
    let (_, new) = open_general(cx, "window-c");
    for (panel, sql) in [(&a, "select 'a'"), (&b, "select 'b'")] {
        assert_eq!(selected_id(cx, panel).as_deref(), Some(id.as_str()));
        assert_eq!(editor(cx, panel), sql);
    }
    assert_eq!(selected_id(cx, &new), None);
    assert_eq!(names(cx, &new), ["shared"]);

    // Closing A for good leaves B and the connection.
    cx.update(|cx| DatabasePanel::forget_general_panels(|id| id == "window-a", cx));
    cx.run_until_parked();
    let saved = on_disk(&path);
    let kept: Vec<&str> = saved.general.panels.keys().map(String::as_str).collect();
    assert_eq!(kept, ["window-b"]);
    assert_eq!(
        saved.sql(&PanelPlace::General("window-b".into()), &id),
        "select 'b'"
    );
    assert_eq!(names(cx, &b), ["shared"]);
    assert_eq!(selected_id(cx, &b).as_deref(), Some(id.as_str()));

    // Removing the connection removes it everywhere.
    cx.update(|cx| b.update(cx, |b, cx| b.delete_selected_connection(cx)));
    cx.run_until_parked();
    assert!(names(cx, &new).is_empty());
    assert_eq!(
        on_disk(&path).sql(&PanelPlace::General("window-b".into()), &id),
        ""
    );
}

#[gpui_kit::test]
fn a_general_panel_offers_no_env_and_speaks_of_no_project(cx: &mut TestAppContext) {
    let (window, panel) = open_general(cx, "window-a");
    // A project handed to it changes nothing: General is told once.
    let folder = project_folder(true);
    let root = folder.path().to_string_lossy().into_owned();
    cx.update(|cx| {
        panel.update(cx, |panel, cx| {
            panel.set_project(Some(PROJECT.to_owned()), Some(root), cx);
        });
    });
    let texts = |cx: &mut TestAppContext| -> Vec<String> {
        frames(cx, window);
        cx.update_window(window, |_, window, _| {
            window
                .elements()
                .iter()
                .filter_map(|element| element.label().map(str::to_owned))
                .collect()
        })
        .expect("a window")
    };
    let silent = |texts: &[String]| {
        for text in texts {
            let lower = text.to_lowercase();
            for word in ["project", "thread", ".env"] {
                assert!(!lower.contains(word), "{text:?} speaks of {word:?}");
            }
        }
    };
    let empty = texts(cx);
    assert!(
        empty.iter().any(|text| text == "No database connected"),
        "{empty:?}"
    );
    silent(&empty);
    assert!(!cx.read(|cx| panel.read(cx).offers_env_connection_for_test(cx)));
    cx.update(|cx| {
        panel.update(cx, |panel, cx| {
            let mut answer = panel.run_agent_query("select 1".to_owned(), None, cx);
            let refusal = answer
                .try_recv()
                .expect("an answer")
                .expect_err("nothing chosen");
            silent(&[refusal]);
            // Vault's databases are listed as in a project.
            let token = panel.begin_vault_load_for_test();
            panel.finish_vault_load_for_test(token, vec![vault_connection(1)], cx);
        });
    });
    add_connection(cx, window, &panel, "saved");
    let workspace = texts(cx);
    silent(&workspace);
    cx.update(|cx| panel.update(cx, |panel, cx| panel.disconnect(cx)));
    let list = texts(cx);
    assert!(list.iter().any(|text| text == "saved"), "{list:?}");
    assert!(
        list.iter().any(|text| text == "Vault database 1"),
        "{list:?}"
    );
    silent(&list);
}

#[gpui_kit::test]
fn a_thread_without_a_project_saves_nothing(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().expect("a temp dir");
    let path = dir.path().join("database.json");
    cx.update(|cx| SharedStore::start_at(Some(path.clone()), cx));
    let (window_general, general) = open_general(cx, "window-a");
    add_connection(cx, window_general, &general, "general's");
    let before = on_disk(&path);

    let (window, panel) = open_thread(cx, None);
    assert!(shown(cx, window, "db-no-project"));
    assert!(labelled(cx, window, "No project"));
    assert!(
        names(cx, &panel).is_empty(),
        "it never falls back to General"
    );
    add_connection(cx, window, &panel, "lost");
    type_sql(cx, window, &panel, "select 1");
    choose(cx, &panel, "lost");
    frames(cx, window);
    assert!(shown(cx, window, "db-no-project"));
    assert_eq!(on_disk(&path), before);
}
