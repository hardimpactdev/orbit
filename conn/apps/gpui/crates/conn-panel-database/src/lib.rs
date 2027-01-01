//! The Database surface (Conn `apps/web/src/database/DatabasePanel.tsx`): the project's
//! database from `.env` and saved manual connections, their tables, a table's columns, and
//! read-only SQL executed natively via [`conn_database::DatabaseRunner`].

#![forbid(unsafe_code)]

mod empty;
mod form;
mod pending;
mod picker;
mod results;
mod shared;
mod store;
#[cfg(test)]
mod tests;
mod vault_bridge;
mod views;

use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;

use conn_database::api::{
    CallOptions, ConnectionSource, DatabaseQueryResult, PanelConnection, browse_table_sql,
    connection_key, connection_target, describe_database_table, list_database_tables,
    new_connection, run_read_only_query,
};
use conn_database::{DatabaseColumn, DatabaseHelperClient};
use conn_desktop::vault::{VaultClient, VaultErrorKind};
use conn_theme::Tokens;
use gpui_kit::Focusable as _;
use gpui_kit::TestSupportExt as _;
use gpui_kit::component::Sizable as _;
use gpui_kit::component::input::{
    Editor, EditorState, Enter, Input, InputEvent, InputState, TabSize,
};
use gpui_kit::component::{h_flex, v_flex};
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, App, Bounds, ClickEvent, Context, Entity, FontWeight, IntoElement, KeyDownEvent,
    MouseButton, ParentElement, Pixels, Render, Role, ScrollHandle, SharedString, Stateful, Styled,
    Subscription, Window, canvas, div, px, relative,
};

use self::form::{ConnectionFormState, FormConflict};
use self::pending::PendingQueries;
pub use self::pending::TOO_MANY_PENDING as TOO_MANY_PENDING_QUERIES;
use self::picker::{PickerRows, menu_placement, step_row};
use self::results::ResultsGrid;
use self::shared::{SharedStore, StoreChanged};
use self::store::{
    DatabaseStore, PanelPlace, active_connection, filter_tables, finalize_draft,
    load_env_connection, project_connections,
};
use self::vault_bridge::{VaultCredentialResolver, panel_connection_from_vault};
use self::views::{
    ConnectionMenuView, RESULT_TEXT_X_PX, ResultTab, menu_wanted_height, render_connection_alert,
    render_connection_menu, render_notice, render_result_figures, render_result_tabs,
    render_structure_list,
};
use conn_ui::a11y::{ConnA11yExt as _, ListRowIds};
use conn_ui::chrome::{
    self, BarButtonState, BarPlayState, ConnTooltipExt as _, UI_LINE_HEIGHT_PX, UI_TEXT_PX,
    XS_TEXT_PX,
};
use conn_ui::color::to_hsla;
use conn_ui::empty_state::{self, EmptyState};
use conn_ui::icons::{self, superhero_icon};
use conn_ui::theme::MONO_FONT;

/// The table list: 29% of the panel, between these widths.
const TABLE_LIST_SHARE: f32 = 0.29;
const TABLE_LIST_MIN_WIDTH_PX: f32 = 100.0;
const TABLE_LIST_MAX_WIDTH_PX: f32 = 208.0;
/// From the search over the tables to the first of them, and from one to the next.
const TABLE_LIST_TOP_PX: f32 = 8.0;
const TABLE_ROW_GAP_PX: f32 = 2.0;
/// `.code-field`: 12px text on 18px rows, 3 to 12 of them, 5px above and below. With the box's
/// line the first row shares its baseline with the tables' search beside it.
const SQL_ROW_PX: f32 = 18.0;
const SQL_MIN_ROWS: usize = 3;
const SQL_MAX_ROWS: usize = 12;
const SQL_PAD_Y_PX: f32 = 5.0;
const SQL_BOX_LINE_PX: f32 = 1.0;
/// The query's box never takes the larger part of a low panel.
const SQL_MAX_SHARE: f32 = 0.45;
/// The extra-small editor starts its text 10px in; the box has it 10px from its edge, line
/// included.
const SQL_TEXT_SHIFT_PX: f32 = -1.0;
/// Placeholder shown in the SQL editor (`DatabasePanel.tsx`).
const SQL_PLACEHOLDER: &str = "select * from users limit 100";
/// The remembered connection of a project the user disconnected. It is kept in `database.json`
/// so the empty state also shows after a restart (`select("")` in the desktop lab).
const DISCONNECTED: &str = "";
/// An agent on a linked thread asked for SQL with no connection chosen for that environment.
pub const NO_LINKED_CONNECTION: &str =
    "No database connection for this environment; pick one in the Database panel.";

#[derive(Debug, Clone)]
struct KeyedLoad<T> {
    key: String,
    loading: bool,
    data: Option<T>,
    error: Option<String>,
}

#[derive(Debug, Clone)]
struct QueryState {
    key: String,
    result: Option<Rc<DatabaseQueryResult>>,
    error: Option<String>,
}

/// What a Database panel holds that closing it would lose or cut off.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DatabaseWork {
    RunningQuery,
    OpenForm,
    UnsavedSql,
}

/// A query the runner has not answered yet, and where its answer belongs. It outlives what the
/// panel shows: a visit to another project neither ends it nor lets it start twice.
#[derive(Debug)]
struct QueryRun {
    id: u64,
    /// The thread that showed when it started; `None` in General.
    owner: Option<conn_state::PanelOwner>,
    place: Option<PanelPlace>,
    key: String,
    statement: String,
    /// A newer query on the same project and connection took over its results.
    superseded: bool,
}

#[derive(Debug, Clone)]
struct PickedTable {
    key: String,
    table: String,
}

/// The SQL the editor was given or typed, and where it is saved.
#[derive(Debug)]
struct SyncedSql {
    place: PanelPlace,
    connection_id: String,
    sql: String,
}

/// The Database panel entity.
pub struct DatabasePanel {
    tokens: Tokens,
    /// Whose saved state the panel shows; `None` for a thread without a project.
    place: Option<PanelPlace>,
    /// The linked environment the shown thread runs on; `None` for the primary. A linked
    /// thread's project is on another machine: this Mac's `.env` at the same path is not its
    /// database, so it gets no `.env` default, only a connection chosen for it.
    linked_environment: Option<String>,
    workspace_root: Option<String>,
    /// The shown thread's panel: a query handed to it waits in `pending` until it can land.
    owner: Option<conn_state::PanelOwner>,
    pending: PendingQueries,
    /// The app's saved state, shared by every Database panel.
    shared: Entity<SharedStore>,
    runner: DatabaseHelperClient,
    vault: VaultClient,
    env_connection: Option<PanelConnection>,
    vault_connections: Vec<PanelConnection>,
    vault_status: Option<VaultErrorKind>,
    vault_error: Option<String>,
    allow_unlock_next: bool,
    pub(crate) editing: Option<ConnectionFormState>,
    menu_open: bool,
    /// The connection menu's search field, its text, the highlighted row and its list's scroll.
    menu_input: Entity<InputState>,
    menu_query: String,
    menu_highlight: usize,
    menu_scroll: ScrollHandle,
    /// Where the menu's trigger was painted: the menu fits itself into the room around it.
    trigger_bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
    filter: String,
    clear_filter_pending: bool,
    filter_input: Entity<InputState>,
    sql_input: Entity<EditorState>,
    /// What `sql_input` holds. Another panel's change to the same SQL loads it again.
    synced_sql: Option<SyncedSql>,
    tab: &'static str,
    refresh_nonce: u64,
    reconnect_next: bool,
    tables_load: Option<KeyedLoad<Vec<String>>>,
    columns_load: Option<KeyedLoad<Vec<DatabaseColumn>>>,
    picked: Option<PickedTable>,
    query: Option<QueryState>,
    /// The rows of `query`, drawn again only when they change.
    grid: Entity<ResultsGrid>,
    run_id: u64,
    /// Queries started (by the user or an agent) whose runner has not answered yet, superseded
    /// ones included: each still holds a connection.
    runs: Vec<QueryRun>,
    /// The editor holds SQL the store has not taken (no project or connection to file it under).
    sql_dirty: bool,
    _subscriptions: Vec<Subscription>,
}

impl std::fmt::Debug for DatabasePanel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DatabasePanel")
            .field("place", &self.place)
            .field("workspace_root", &self.workspace_root)
            .field("tab", &self.tab)
            .field("editing", &self.editing.is_some())
            .finish_non_exhaustive()
    }
}

impl DatabasePanel {
    /// A thread's panel. It shows a project's databases once [`Self::set_project`] names one.
    pub fn new(tokens: Tokens, window: &mut Window, cx: &mut Context<'_, Self>) -> Self {
        let filter_input = cx.new(|cx| InputState::new(window, cx).placeholder("Tables"));
        let menu_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("Search connections…"));
        let sql_input = cx.new(|cx| {
            EditorState::new(window, cx)
                .placeholder(SQL_PLACEHOLDER)
                .language("sql")
                .line_number(false)
                .folding(false)
                .auto_close(false)
                .smart_indent(false)
                .searchable(false)
                .tab_size(TabSize {
                    tab_size: 4,
                    hard_tabs: false,
                })
                .scroll_beyond_last_line(Some(0))
                .cursor_surrounding_lines(Some(0))
        });

        let filter_sub = cx.subscribe(&filter_input, |this, input, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                this.filter = input.read(cx).value().to_string();
                cx.notify();
            }
        });
        let menu_sub = cx.subscribe(&menu_input, |this, input, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                let query = input.read(cx).value().to_string();
                if query != this.menu_query {
                    this.menu_query = query;
                    this.menu_highlight = 0;
                    this.menu_scroll.scroll_to_item(0);
                    cx.notify();
                }
            }
        });
        let sql_sub = cx.subscribe(&sql_input, |this, input, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                let next_sql = input.read(cx).value().to_string();
                let (Some(place), Some(connection)) =
                    (this.place.clone(), this.selected_connection(cx))
                else {
                    this.sql_dirty = !next_sql.trim().is_empty();
                    return;
                };
                this.sql_dirty = false;
                if this.current_sql(&connection.id, cx) == next_sql {
                    return;
                }
                this.synced_sql = Some(SyncedSql {
                    place,
                    connection_id: connection.id.clone(),
                    sql: next_sql.clone(),
                });
                this.change_store(cx, |store, place| {
                    store.set_sql(place, &connection.id, next_sql);
                });
                cx.notify();
            }
        });

        // Before the frame that shows it: a view drawn from its cache does not see a change made
        // while its parent renders.
        let grid_sub = cx.observe_self(Self::sync_grid);
        let grid = cx.new(|_| ResultsGrid::new(tokens.clone()));

        let shared = SharedStore::of_app(cx);
        let own_id = cx.entity_id();
        let shared_sub = cx.subscribe(&shared, move |this, _, event: &StoreChanged, cx| {
            if event.by != Some(own_id) {
                this.follow_store(cx);
            }
        });

        let vault = VaultClient::new();
        let runner = DatabaseHelperClient::with_resolver(Arc::new(VaultCredentialResolver::new(
            vault.clone(),
        )));
        Self {
            tokens,
            place: None,
            linked_environment: None,
            workspace_root: None,
            owner: None,
            pending: PendingQueries::default(),
            shared,
            runner,
            vault,
            env_connection: None,
            vault_connections: Vec::new(),
            vault_status: None,
            vault_error: None,
            allow_unlock_next: false,
            editing: None,
            menu_open: false,
            menu_input,
            menu_query: String::new(),
            menu_highlight: 0,
            menu_scroll: ScrollHandle::new(),
            trigger_bounds: Rc::new(Cell::new(None)),
            filter: String::new(),
            clear_filter_pending: false,
            filter_input,
            sql_input,
            synced_sql: None,
            tab: "rows",
            refresh_nonce: 0,
            reconnect_next: false,
            tables_load: None,
            columns_load: None,
            picked: None,
            query: None,
            grid,
            run_id: 0,
            runs: Vec::new(),
            sql_dirty: false,
            _subscriptions: vec![filter_sub, menu_sub, sql_sub, grid_sub, shared_sub],
        }
    }

    /// A panel of General, which belongs to no thread. It lists General's connections, shared
    /// with its other panels, and keeps its own choice and SQL under `panel_id`: a panel made
    /// with the same id later, after a restart too, gets them back.
    pub fn general(
        panel_id: impl Into<String>,
        tokens: Tokens,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Self {
        let mut panel = Self::new(tokens, window, cx);
        panel.place = Some(PanelPlace::General(panel_id.into()));
        panel.load_vault_databases(false, cx);
        panel.ensure_tables_loaded(cx);
        panel
    }

    /// Removes the choice and SQL of the General panels `closed` names by their id, once they are
    /// closed for good. General's connections and its other panels stay as they are.
    pub fn forget_general_panels(closed: impl Fn(&str) -> bool, cx: &mut App) {
        SharedStore::of_app(cx).update(cx, |shared, cx| {
            if shared.store().general.panels.keys().any(|id| closed(id)) {
                let forget = |store: &mut DatabaseStore| {
                    store.general.panels.retain(|id, _| !closed(id));
                };
                shared.change(None, forget, cx);
            }
        });
    }

    /// Writes what the last write of the saved state could not, for a restart that would lose it.
    /// Whether everything is on disk. A query that runs is not saved, so it does not count.
    pub fn save_now(cx: &mut App) -> bool {
        SharedStore::save_now(cx)
    }

    /// Reads the saved state again, which another Conn wrote last: this one read it when its first
    /// panel asked, and takes over only now. Its panels follow.
    pub fn reload_saved(cx: &mut App) {
        SharedStore::reload(cx);
    }

    /// Whether a menu or the connection form is open.
    #[must_use]
    pub fn overlay_open(&self) -> bool {
        self.menu_open || self.editing.is_some()
    }

    fn is_general(&self) -> bool {
        matches!(self.place, Some(PanelPlace::General(_)))
    }

    /// Changes this panel's saved state and writes it. A thread without a project saves nothing.
    fn change_store(
        &self,
        cx: &mut Context<'_, Self>,
        change: impl FnOnce(&mut DatabaseStore, &PanelPlace),
    ) {
        let Some(place) = &self.place else {
            return;
        };
        let by = cx.entity_id();
        self.shared.update(cx, |shared, cx| {
            shared.change(Some(by), |store| change(store, place), cx);
        });
    }

    /// Another panel changed the saved state: its connections, choice or SQL may be this one's
    /// too. The editor takes new SQL on the next frame ([`Self::sync_inputs`]).
    fn follow_store(&mut self, cx: &mut Context<'_, Self>) {
        self.ensure_tables_loaded(cx);
        self.deliver_pending(cx);
        cx.notify();
    }

    pub fn set_tokens(&mut self, tokens: Tokens, cx: &mut Context<'_, Self>) {
        self.grid
            .update(cx, |grid, cx| grid.set_tokens(tokens.clone(), cx));
        self.tokens = tokens;
        cx.notify();
    }

    /// The query of the open connection, whose answer the panel shows.
    fn shown_query(&self, cx: &App) -> Option<&QueryState> {
        let query = self.query.as_ref()?;
        let connection = self.selected_connection(cx)?;
        (query.key == connection_key(&connection)).then_some(query)
    }

    /// The unanswered query of the open connection in this project: while there is one, the
    /// panel is busy.
    fn active_run(&self, cx: &App) -> Option<&QueryRun> {
        if self.runs.is_empty() {
            return None;
        }
        let key = connection_key(&self.selected_connection(cx)?);
        self.runs
            .iter()
            .find(|run| !run.superseded && run.key == key && run.place == self.place)
    }

    /// Hands the rows to show to their view.
    fn sync_grid(&mut self, cx: &mut Context<'_, Self>) {
        let result = self.shown_query(cx).and_then(|query| query.result.clone());
        self.grid
            .update(cx, |grid, cx| grid.show(result.as_ref(), cx));
    }

    /// The selected thread's project (Conn keys panel state by project) and its folder.
    pub fn set_project(
        &mut self,
        project_key: Option<String>,
        workspace_root: Option<String>,
        cx: &mut Context<'_, Self>,
    ) {
        if self.is_general() {
            // General is told once, when the panel is made.
            return;
        }
        // A linked project keeps its connections apart from a primary one with the same id.
        let project_key = project_key.map(|key| match &self.linked_environment {
            Some(environment) => format!("{environment}/{key}"),
            None => key,
        });
        let place = project_key.map(PanelPlace::Project);
        if self.place == place && self.workspace_root == workspace_root {
            return;
        }
        self.place = place;
        self.workspace_root = workspace_root;
        self.env_connection = self.local_env_connection();
        self.editing = None;
        self.menu_open = false;
        self.filter.clear();
        self.clear_filter_pending = true;
        self.synced_sql = None;
        self.picked = None;
        self.query = None;
        self.tables_load = None;
        self.columns_load = None;
        self.load_vault_databases(false, cx);
        self.ensure_tables_loaded(cx);
        self.deliver_pending(cx);
        cx.notify();
    }

    /// The shown thread's panel. Its waiting query lands on the next [`Self::deliver_pending`],
    /// once the caller has also set that thread's project.
    pub fn set_owner(&mut self, owner: Option<conn_state::PanelOwner>) {
        self.owner = owner;
    }

    /// Queues `sql` for `owner`'s editor (`openDatabaseQuery`). It lands when that thread shows
    /// with its project's connections loaded and one chosen, on whichever path gets there first.
    /// Refused, with the reason, when too many threads already have one waiting.
    pub fn queue_sql(
        &mut self,
        owner: &conn_state::PanelOwner,
        sql: String,
        cx: &mut Context<'_, Self>,
    ) -> Result<(), String> {
        self.pending.queue(owner, sql).map_err(str::to_owned)?;
        self.deliver_pending(cx);
        Ok(())
    }

    /// Whether this panel has work an app restart would lose or cut off: a query still running,
    /// SQL in the editor the store has not taken, a store whose last write failed, or an
    /// accepted query still waiting for its thread. Conn's idle-gated auto-reload waits
    /// while this holds.
    #[must_use]
    pub fn has_active_or_unsaved_query(&self, cx: &App) -> bool {
        !self.runs.is_empty()
            || self.sql_dirty
            || self.shared.read(cx).unsaved()
            || !self.pending.is_empty()
    }

    /// What closing this panel of General would lose or cut off, if anything. Its SQL is
    /// [`Self::general_panels_hold_sql`]'s to tell.
    #[must_use]
    pub fn work_in_general(&self, cx: &App) -> Option<DatabaseWork> {
        self.work(
            !self.runs.is_empty(),
            self.sql_dirty || self.shared.read(cx).unsaved(),
            true,
        )
    }

    /// What thread `owner` has open in this panel, which every thread shares.
    #[must_use]
    pub fn work_of_thread(&self, owner: &conn_state::PanelOwner) -> Option<DatabaseWork> {
        let shown = self.owner.as_ref() == Some(owner);
        self.work(
            self.runs
                .iter()
                .any(|run| run.owner.as_ref() == Some(owner)),
            self.pending.waiting(owner).is_some() || (shown && self.sql_dirty),
            shown,
        )
    }

    fn work(&self, running: bool, unsaved: bool, shown: bool) -> Option<DatabaseWork> {
        if running {
            Some(DatabaseWork::RunningQuery)
        } else if shown && self.editing.is_some() {
            Some(DatabaseWork::OpenForm)
        } else {
            unsaved.then_some(DatabaseWork::UnsavedSql)
        }
    }

    /// Whether a General panel that `is_panel` names by its id has SQL, which goes when that panel
    /// closes ([`Self::forget_general_panels`]). It need not have been shown since Conn started.
    pub fn general_panels_hold_sql(is_panel: impl Fn(&str) -> bool, cx: &mut App) -> bool {
        let shared = SharedStore::of_app(cx);
        let mut panels = shared.read(cx).store().general.panels.iter();
        panels.any(|(id, panel)| {
            is_panel(id)
                && panel
                    .sql_by_connection
                    .values()
                    .any(|sql| !sql.trim().is_empty())
        })
    }

    /// Test helper: the connection form is open.
    #[doc(hidden)]
    pub fn open_form_for_test(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        let draft = new_connection(None);
        self.editing = Some(ConnectionFormState::new(draft, None, window, cx));
    }

    /// Test helper: the last write of the store failed (`false`) or succeeded.
    #[doc(hidden)]
    pub fn note_persisted_for_test(&self, saved: bool, cx: &mut Context<'_, Self>) {
        self.shared
            .update(cx, |shared, _| shared.set_unsaved(!saved));
    }

    /// Drops a deleted thread's waiting query.
    pub fn forget_owner(&mut self, owner: &conn_state::PanelOwner) {
        self.pending.forget(owner);
    }

    /// Puts the shown thread's waiting query in the editor of the chosen connection, if the
    /// connections have loaded and one is chosen (`takePending`).
    pub fn deliver_pending(&mut self, cx: &mut Context<'_, Self>) {
        let has_connection = self.place.is_some() && self.selected_connection(cx).is_some();
        if let Some(sql) = self.pending.take(self.owner.as_ref(), has_connection) {
            self.set_agent_sql(sql, cx);
        }
    }

    /// Test helper: keeps the app's store in the file at `path` instead of in memory.
    #[doc(hidden)]
    pub fn keep_store_at_for_test(path: std::path::PathBuf, cx: &mut App) {
        SharedStore::start_at(Some(path), cx);
    }

    /// Test helper: saves a connection called `name` and chooses it.
    #[doc(hidden)]
    pub fn add_connection_for_test(&mut self, name: &str, cx: &mut Context<'_, Self>) {
        let mut connection = new_connection(None);
        name.clone_into(&mut connection.name);
        self.change_store(cx, |store, place| store.save_connection(place, connection));
        cx.notify();
    }

    /// Test helper: the names of the connections the panel lists.
    #[doc(hidden)]
    pub fn connection_names_for_test(&self, cx: &App) -> Vec<String> {
        self.connections(cx).into_iter().map(|c| c.name).collect()
    }

    /// Test helper: the editor's SQL for the chosen connection is `sql` now.
    #[doc(hidden)]
    pub fn edit_sql_for_test(&mut self, sql: &str, cx: &mut Context<'_, Self>) {
        if let Some(connection) = self.selected_connection(cx) {
            self.change_store(cx, |store, place| {
                store.set_sql(place, &connection.id, sql.to_owned());
            });
        }
    }

    /// Test helper: a query runs, and no answer comes.
    #[doc(hidden)]
    pub fn hold_query_for_test(&mut self) {
        self.run_id = self.run_id.wrapping_add(1);
        self.runs.push(QueryRun {
            id: self.run_id,
            owner: self.owner.clone(),
            place: self.place.clone(),
            key: "synthetic".to_owned(),
            statement: "select 1".to_owned(),
            superseded: false,
        });
    }

    /// Test helper: the connection form closes.
    #[doc(hidden)]
    pub fn close_form_for_test(&mut self, cx: &mut Context<'_, Self>) {
        self.editing = None;
        cx.notify();
    }

    /// Test helper: every query that [`Self::hold_query_for_test`] started has its answer.
    #[doc(hidden)]
    pub fn end_queries_for_test(&mut self) {
        self.runs.clear();
    }

    /// Test helper: gives the SQL editor the keyboard.
    #[doc(hidden)]
    pub fn focus_sql_for_test(&self, window: &mut Window, cx: &mut Context<'_, Self>) {
        self.sql_input
            .update(cx, |input, cx| input.focus(window, cx));
    }

    /// The editor's SQL for the chosen connection, if one is chosen.
    #[doc(hidden)]
    pub fn sql_for_test(&self, cx: &App) -> Option<String> {
        self.selected_connection(cx)
            .map(|connection| self.current_sql(&connection.id, cx))
    }

    #[doc(hidden)]
    pub fn pending_sql_for_test(&self, owner: &conn_state::PanelOwner) -> Option<String> {
        self.pending.waiting(owner).map(str::to_owned)
    }

    /// Picks the first listed connection, as the user does from the picker.
    #[doc(hidden)]
    pub fn choose_first_connection_for_test(&mut self, cx: &mut Context<'_, Self>) {
        if let Some(id) = self.connections(cx).first().map(|c| c.id.clone()) {
            self.select_connection(&id, cx);
        }
    }

    /// Shows `tables` of the chosen connection with the first one picked, and `result` as the
    /// answer to a query, as finished loads leave them.
    #[doc(hidden)]
    pub fn show_result_for_test(
        &mut self,
        tables: Vec<String>,
        result: DatabaseQueryResult,
        cx: &mut Context<'_, Self>,
    ) {
        let Some(connection) = self.selected_connection(cx) else {
            return;
        };
        let key = connection_key(&connection);
        self.picked = tables.first().map(|table| PickedTable {
            key: key.clone(),
            table: table.clone(),
        });
        self.tables_load = Some(KeyedLoad {
            key: format!("{key}:{}", self.refresh_nonce),
            loading: false,
            data: Some(tables),
            error: None,
        });
        self.tab = "rows";
        self.query = Some(QueryState {
            key,
            result: Some(Rc::new(result)),
            error: None,
        });
        cx.notify();
    }

    /// A Vault load that tests answer with [`Self::finish_vault_load_for_test`].
    #[doc(hidden)]
    pub fn begin_vault_load_for_test(&mut self) -> u64 {
        self.pending.begin_vault_load()
    }

    #[doc(hidden)]
    pub fn finish_vault_load_for_test(
        &mut self,
        token: u64,
        connections: Vec<PanelConnection>,
        cx: &mut Context<'_, Self>,
    ) {
        self.apply_vault_outcome(token, Ok(connections), cx);
    }

    /// Answers Vault load `token` with a failure, as [`VaultClient::list_databases`] reports it.
    #[doc(hidden)]
    pub fn fail_vault_load_for_test(
        &mut self,
        token: u64,
        kind: VaultErrorKind,
        message: &str,
        cx: &mut Context<'_, Self>,
    ) {
        self.apply_vault_outcome(token, Err((kind, message.to_owned())), cx);
    }

    #[doc(hidden)]
    pub fn vault_status_for_test(&self) -> (Option<VaultErrorKind>, Option<String>, bool) {
        (
            self.vault_status,
            self.vault_error.clone(),
            self.pending.vault_loading(),
        )
    }

    /// The answer of Vault load `token`; an older load's answer is dropped.
    fn apply_vault_outcome(
        &mut self,
        token: u64,
        outcome: Result<Vec<PanelConnection>, (VaultErrorKind, String)>,
        cx: &mut Context<'_, Self>,
    ) {
        if !self.pending.finish_vault_load(token) {
            return;
        }
        match outcome {
            Ok(connections) => {
                self.vault_connections = connections;
                self.vault_status = None;
                self.vault_error = None;
            }
            Err((kind, message)) => {
                self.vault_connections.clear();
                self.vault_status = Some(kind);
                // An unreachable Vault holds nothing to show: the picker leaves its section out.
                self.vault_error = (kind != VaultErrorKind::Unavailable).then_some(message);
            }
        }
        self.ensure_tables_loaded(cx);
        self.deliver_pending(cx);
        cx.notify();
    }

    pub(crate) fn load_vault_databases(&mut self, allow_unlock: bool, cx: &mut Context<'_, Self>) {
        if cfg!(test) || conn_ui::in_test() {
            return;
        }
        let vault = self.vault.clone();
        let token = self.pending.begin_vault_load();
        let task = conn_ui::RT.spawn(async move { vault.list_databases(allow_unlock).await });
        cx.spawn(async move |this, cx| {
            let outcome = match task.await {
                Ok(Ok(dbs)) => Ok(dbs.iter().map(panel_connection_from_vault).collect()),
                Ok(Err(err)) => Err((err.kind, err.message)),
                Err(join_err) => Err((VaultErrorKind::Error, join_err.to_string())),
            };
            let _ = this.update(cx, |panel, cx| {
                panel.apply_vault_outcome(token, outcome, cx)
            });
        })
        .detach();
    }

    fn connections(&self, cx: &App) -> Vec<PanelConnection> {
        let saved = self.saved_connections(cx);
        let mut all = project_connections(self.env_connection.as_ref(), saved);
        all.extend(self.vault_connections.iter().cloned());
        all
    }

    /// The connections saved for this panel's project, or for General.
    fn saved_connections<'a>(&self, cx: &'a App) -> &'a [PanelConnection] {
        self.place.as_ref().map_or(&[], |place| {
            self.shared.read(cx).store().saved_connections(place)
        })
    }

    fn selected_connection(&self, cx: &App) -> Option<PanelConnection> {
        let connections = self.connections(cx);
        let remembered = self
            .place
            .as_ref()
            .and_then(|place| self.shared.read(cx).store().remembered_connection(place));
        // An empty id is a disconnect: it never falls back to the `.env` or the first one.
        if remembered == Some(DISCONNECTED) {
            return None;
        }
        if self.linked_environment.is_some() {
            // No default for a linked thread: only the connection picked for it.
            return remembered.and_then(|id| connections.iter().find(|c| c.id == id).cloned());
        }
        active_connection(&connections, remembered)
    }

    /// The project's `.env` connection, read from this Mac's checkout: only for the primary.
    pub fn local_env_connection(&self) -> Option<PanelConnection> {
        if self.linked_environment.is_some() {
            return None;
        }
        load_env_connection(self.workspace_root.as_deref())
    }

    /// The shown thread's linked environment (`None`: the primary). Set before the project.
    pub fn set_linked_environment(&mut self, environment: Option<String>) {
        self.linked_environment = environment;
    }

    /// Whether the panel offers a connection from this Mac's `.env`.
    #[doc(hidden)]
    pub fn offers_env_connection_for_test(&self, cx: &App) -> bool {
        self.connections(cx)
            .iter()
            .any(|c| c.source == ConnectionSource::Env)
    }

    fn current_sql(&self, connection_id: &str, cx: &App) -> String {
        self.place.as_ref().map_or_else(String::new, |place| {
            self.shared
                .read(cx)
                .store()
                .sql(place, connection_id)
                .to_owned()
        })
    }

    fn take_call_options(&mut self) -> CallOptions {
        let reconnect = self.reconnect_next;
        let allow_unlock = self.allow_unlock_next;
        self.reconnect_next = false;
        self.allow_unlock_next = false;
        CallOptions {
            reconnect,
            allow_unlock,
        }
    }

    fn sync_inputs(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        if self.clear_filter_pending {
            self.clear_filter_pending = false;
            self.filter_input
                .update(cx, |state, cx| state.set_value(String::new(), window, cx));
        }
        let (Some(place), Some(connection)) = (self.place.clone(), self.selected_connection(cx))
        else {
            return;
        };
        let sql = self.current_sql(&connection.id, cx);
        if self.synced_sql.as_ref().is_some_and(|synced| {
            synced.place == place && synced.connection_id == connection.id && synced.sql == sql
        }) {
            return;
        }
        self.synced_sql = Some(SyncedSql {
            place,
            connection_id: connection.id,
            sql: sql.clone(),
        });
        self.sql_input
            .update(cx, |state, cx| state.set_value(sql, window, cx));
    }

    fn ensure_tables_loaded(&mut self, cx: &mut Context<'_, Self>) {
        let Some(connection) = self.selected_connection(cx) else {
            self.tables_load = None;
            return;
        };
        let key = format!("{}:{}", connection_key(&connection), self.refresh_nonce);
        if self
            .tables_load
            .as_ref()
            .is_some_and(|state| state.key == key)
        {
            return;
        }
        let options = self.take_call_options();
        self.tables_load = Some(KeyedLoad {
            key: key.clone(),
            loading: true,
            data: None,
            error: None,
        });
        // A test never reaches a database: its runtime thread would finish the load while the
        // test scheduler runs something else. The load stays pending, as the Vault load does.
        if cfg!(test) || conn_ui::in_test() {
            return;
        }
        let runner = self.runner.clone();
        let db_conn = connection.connection;
        let task = conn_ui::RT
            .spawn(async move { list_database_tables(&runner, &db_conn, options).await });
        cx.spawn(async move |this, cx| {
            let outcome = task.await;
            let _ = this.update(cx, |panel, cx| {
                if panel
                    .tables_load
                    .as_ref()
                    .is_none_or(|state| state.key != key)
                {
                    return;
                }
                match outcome {
                    Ok(Ok(tables)) => {
                        panel.tables_load = Some(KeyedLoad {
                            key,
                            loading: false,
                            data: Some(tables),
                            error: None,
                        });
                    }
                    Ok(Err(error)) => {
                        panel.tables_load = Some(KeyedLoad {
                            key,
                            loading: false,
                            data: None,
                            error: Some(error.to_string()),
                        });
                    }
                    Err(join_error) => {
                        panel.tables_load = Some(KeyedLoad {
                            key,
                            loading: false,
                            data: None,
                            error: Some(join_error.to_string()),
                        });
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn ensure_columns_loaded(
        &mut self,
        connection: &PanelConnection,
        table: &str,
        cx: &mut Context<'_, Self>,
    ) {
        let conn_key = connection_key(connection);
        let key = format!("{conn_key}:{table}:{}", self.refresh_nonce);
        if self
            .columns_load
            .as_ref()
            .is_some_and(|state| state.key == key)
        {
            return;
        }
        let options = self.take_call_options();
        self.columns_load = Some(KeyedLoad {
            key: key.clone(),
            loading: true,
            data: None,
            error: None,
        });
        // As for the tables: a test's load stays pending.
        if cfg!(test) || conn_ui::in_test() {
            return;
        }
        let runner = self.runner.clone();
        let db_conn = connection.connection.clone();
        let table_name = table.to_owned();
        let task = conn_ui::RT.spawn(async move {
            describe_database_table(&runner, &db_conn, &table_name, options).await
        });
        cx.spawn(async move |this, cx| {
            let outcome = task.await;
            let _ = this.update(cx, |panel, cx| {
                if panel
                    .columns_load
                    .as_ref()
                    .is_none_or(|state| state.key != key)
                {
                    return;
                }
                match outcome {
                    Ok(Ok(columns)) => {
                        panel.columns_load = Some(KeyedLoad {
                            key,
                            loading: false,
                            data: Some(columns),
                            error: None,
                        });
                    }
                    Ok(Err(error)) => {
                        panel.columns_load = Some(KeyedLoad {
                            key,
                            loading: false,
                            data: None,
                            error: Some(error.to_string()),
                        });
                    }
                    Err(join_error) => {
                        panel.columns_load = Some(KeyedLoad {
                            key,
                            loading: false,
                            data: None,
                            error: Some(join_error.to_string()),
                        });
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Places an agent-provided SQL query in the editor without running it.
    pub fn set_agent_sql(&mut self, sql: String, cx: &mut Context<'_, Self>) {
        if let (Some(_), Some(connection)) = (&self.place, self.selected_connection(cx)) {
            self.change_store(cx, |store, place| store.set_sql(place, &connection.id, sql));
            self.synced_sql = None;
            self.tab = "rows";
            cx.notify();
        }
    }

    /// Executes an agent's read-only SQL query in the Database panel so the user sees the live
    /// rows, and returns the truncated [`conn_contract::AgentPanelDatabaseResult`].
    pub fn run_agent_query(
        &mut self,
        sql: String,
        connection_name: Option<String>,
        cx: &mut Context<'_, Self>,
    ) -> tokio::sync::oneshot::Receiver<Result<conn_contract::AgentPanelDatabaseResult, String>>
    {
        let (tx, rx) = tokio::sync::oneshot::channel();
        if sql.trim().is_empty() {
            let _ = tx.send(Err("SQL query is empty.".to_owned()));
            return rx;
        }
        let connections = self.connections(cx);
        let wanted = connection_name
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty());
        let picked = match wanted {
            Some(name) => connections
                .iter()
                .find(|c| c.name.trim().eq_ignore_ascii_case(name))
                .cloned(),
            None => self.selected_connection(cx),
        };
        let Some(connection) = picked else {
            let names = if connections.is_empty() {
                "none".to_owned()
            } else {
                connections
                    .iter()
                    .map(|c| c.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            };
            let msg = match wanted {
                Some(name) => {
                    format!("No database connection named \"{name}\". Connections: {names}.")
                }
                None if self.linked_environment.is_some() => NO_LINKED_CONNECTION.to_owned(),
                None if self.is_general() => {
                    format!("No database connection is chosen. Connections: {names}.")
                }
                None => format!(
                    "No database connection configured for this project. Connections: {names}."
                ),
            };
            let _ = tx.send(Err(msg));
            return rx;
        };

        self.change_store(cx, |store, place| {
            store.set_connection(place, &connection.id);
            store.set_sql(place, &connection.id, sql.clone());
        });
        self.synced_sql = None;
        self.tab = "rows";

        let run = self.begin_run(&connection, sql.clone(), cx);
        let options = self.take_call_options();
        let runner = self.runner.clone();
        let db_conn = connection.connection.clone();
        let task = conn_ui::RT
            .spawn(async move { run_read_only_query(&runner, &db_conn, &sql, options).await });
        cx.spawn(async move |this, cx| {
            let outcome = match task.await {
                Ok(Ok(result)) => Ok(result),
                Ok(Err(error)) => Err(error.to_string()),
                Err(join_error) => Err(join_error.to_string()),
            };
            let reply = match &outcome {
                Ok(result) => {
                    let agent_res = conn_database::api::agent_query_result(&connection, result);
                    Ok(conn_contract::AgentPanelDatabaseResult {
                        connection: agent_res.connection,
                        columns: agent_res.columns,
                        row_count: conn_contract::support::JsNumber(agent_res.row_count as f64),
                        rows: agent_res
                            .rows
                            .into_iter()
                            .map(|row| row.into_iter().collect())
                            .collect(),
                        truncated: agent_res.truncated,
                    })
                }
                Err(error) => Err(error.clone()),
            };
            let _ = this.update(cx, |panel, cx| panel.finish_run(run, outcome, cx));
            let _ = tx.send(reply);
        })
        .detach();
        rx
    }

    /// A query on `connection` starts: it takes over the results, which keep the rows they show
    /// until the answer. Returns the id its answer comes back under.
    fn begin_run(
        &mut self,
        connection: &PanelConnection,
        statement: String,
        cx: &mut Context<'_, Self>,
    ) -> u64 {
        let key = connection_key(connection);
        for run in &mut self.runs {
            if run.key == key && run.place == self.place {
                run.superseded = true;
            }
        }
        self.run_id = self.run_id.wrapping_add(1);
        self.runs.push(QueryRun {
            id: self.run_id,
            owner: self.owner.clone(),
            place: self.place.clone(),
            key: key.clone(),
            statement,
            superseded: false,
        });
        let previous_result = self
            .query
            .as_ref()
            .filter(|q| q.key == key)
            .and_then(|q| q.result.clone());
        self.query = Some(QueryState {
            key,
            result: previous_result,
            error: None,
        });
        cx.notify();
        self.run_id
    }

    /// The runner answered the run `id`. The answer shows only in the project it was asked in,
    /// and not once a newer query or another connection has taken the results: a late one, such
    /// as after a Vault unlock, never shows in another thread's panel.
    fn finish_run(
        &mut self,
        id: u64,
        outcome: Result<DatabaseQueryResult, String>,
        cx: &mut Context<'_, Self>,
    ) {
        let Some(index) = self.runs.iter().position(|run| run.id == id) else {
            return;
        };
        let run = self.runs.remove(index);
        cx.notify();
        if run.superseded || run.place != self.place {
            return;
        }
        let holds_results = self.query.as_ref().is_some_and(|q| q.key == run.key);
        let is_open = self
            .selected_connection(cx)
            .is_some_and(|connection| connection_key(&connection) == run.key);
        if holds_results || is_open {
            let (result, error) = match outcome {
                Ok(result) => (Some(Rc::new(result)), None),
                Err(error) => (None, Some(error)),
            };
            self.query = Some(QueryState {
                key: run.key,
                result,
                error,
            });
        }
    }

    fn run_sql(&mut self, statement: String, cx: &mut Context<'_, Self>) {
        if statement.trim().is_empty() {
            return;
        }
        let Some(connection) = self.selected_connection(cx) else {
            return;
        };
        self.tab = "rows";
        // A second click on a table asks for what is already on its way.
        if self
            .active_run(cx)
            .is_some_and(|run| run.statement == statement)
        {
            cx.notify();
            return;
        }
        let run = self.begin_run(&connection, statement.clone(), cx);
        let options = self.take_call_options();
        // A test never reaches a database: it answers the run itself.
        if cfg!(test) || conn_ui::in_test() {
            return;
        }
        let runner = self.runner.clone();
        let db_conn = connection.connection;
        let task = conn_ui::RT.spawn(async move {
            run_read_only_query(&runner, &db_conn, &statement, options).await
        });
        cx.spawn(async move |this, cx| {
            let outcome = match task.await {
                Ok(Ok(result)) => Ok(result),
                Ok(Err(error)) => Err(error.to_string()),
                Err(join_error) => Err(join_error.to_string()),
            };
            let _ = this.update(cx, |panel, cx| panel.finish_run(run, outcome, cx));
        })
        .detach();
    }

    /// Runs the open connection's SQL, from the play button or ⌘↵. While its query runs, neither
    /// starts another.
    fn run_current_sql(&mut self, cx: &mut Context<'_, Self>) {
        if self.active_run(cx).is_some() {
            return;
        }
        let Some(connection) = self.selected_connection(cx) else {
            return;
        };
        let sql = self.current_sql(&connection.id, cx);
        self.run_sql(sql, cx);
    }

    fn open_table(&mut self, name: String, window: &mut Window, cx: &mut Context<'_, Self>) {
        let Some(connection) = self.selected_connection(cx) else {
            return;
        };
        let key = connection_key(&connection);
        let statement = browse_table_sql(connection.connection.driver, &name);
        self.picked = Some(PickedTable {
            key,
            table: name.clone(),
        });
        if let Some(place) = self.place.clone() {
            self.change_store(cx, |store, place| {
                store.set_sql(place, &connection.id, statement.clone());
            });
            self.synced_sql = Some(SyncedSql {
                place,
                connection_id: connection.id.clone(),
                sql: statement.clone(),
            });
        }
        self.sql_input.update(cx, |state, cx| {
            state.set_value(statement.clone(), window, cx)
        });
        self.ensure_columns_loaded(&connection, &name, cx);
        self.run_sql(statement, cx);
    }

    /// Opens the connection menu with an empty search that has the keyboard, or closes it.
    fn toggle_menu(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        self.menu_open = !self.menu_open;
        if self.menu_open {
            self.reset_menu_search(window, cx);
            self.menu_input
                .update(cx, |input, cx| input.focus(window, cx));
            if self.vault_connections.is_empty() || self.vault_status.is_some() {
                self.load_vault_databases(false, cx);
            }
        }
        cx.notify();
    }

    fn reset_menu_search(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        self.menu_query.clear();
        self.menu_highlight = 0;
        self.menu_scroll.scroll_to_item(0);
        self.menu_input
            .update(cx, |input, cx| input.set_value("", window, cx));
    }

    /// The connections the menu shows for the current search.
    fn menu_rows(&self, cx: &App) -> PickerRows {
        PickerRows::new(&self.connections(cx), &self.menu_query)
    }

    /// Moves the highlight over the rows the search keeps and scrolls it into view.
    pub(crate) fn move_menu_highlight(&mut self, delta: isize, cx: &mut Context<'_, Self>) {
        let rows = self.menu_rows(cx);
        if rows.is_empty() {
            return;
        }
        self.menu_highlight = step_row(self.menu_highlight, delta, rows.len());
        self.menu_scroll
            .scroll_to_item(rows.child_index(self.menu_highlight));
        cx.notify();
    }

    /// Enter in the search: picks the highlighted row.
    pub(crate) fn confirm_menu_highlight(&mut self, cx: &mut Context<'_, Self>) {
        let rows = self.menu_rows(cx);
        let Some(id) = rows.get(self.menu_highlight).map(|c| c.id.clone()) else {
            return;
        };
        self.select_connection(&id, cx);
    }

    /// Escape in the open menu: it clears the search first, then closes the menu.
    fn escape_menu(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        if self.menu_query.is_empty() {
            self.menu_open = false;
        } else {
            self.reset_menu_search(window, cx);
        }
        cx.notify();
    }

    pub(crate) fn select_connection(&mut self, id: &str, cx: &mut Context<'_, Self>) {
        self.change_store(cx, |store, place| store.set_connection(place, id));
        self.menu_open = false;
        self.allow_unlock_next = id.starts_with("vault:");
        self.synced_sql = None;
        self.ensure_tables_loaded(cx);
        self.deliver_pending(cx);
        cx.notify();
    }

    /// Closes the open connection and shows the empty state. The choice is saved, so neither a
    /// reload nor a refresh brings the `.env` database back.
    pub(crate) fn disconnect(&mut self, cx: &mut Context<'_, Self>) {
        self.change_store(cx, |store, place| store.set_connection(place, DISCONNECTED));
        self.menu_open = false;
        self.editing = None;
        self.picked = None;
        self.query = None;
        self.tables_load = None;
        self.columns_load = None;
        self.synced_sql = None;
        cx.notify();
    }

    /// "Unlock Vault…": lists the Vault databases again and lets Vault ask for its unlock.
    pub(crate) fn unlock_vault(&mut self, cx: &mut Context<'_, Self>) {
        self.menu_open = false;
        self.allow_unlock_next = true;
        self.load_vault_databases(true, cx);
        cx.notify();
    }

    /// "Retry Vault" after a Vault error.
    pub(crate) fn retry_vault(&mut self, cx: &mut Context<'_, Self>) {
        self.menu_open = false;
        self.load_vault_databases(true, cx);
        cx.notify();
    }

    pub(crate) fn begin_add_connection(
        &mut self,
        seed_from_env: bool,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let seed = if seed_from_env {
            self.env_connection.as_ref()
        } else {
            None
        };
        let draft = new_connection(seed);
        self.menu_open = false;
        self.editing = Some(ConnectionFormState::new(draft, None, window, cx));
        cx.notify();
    }

    pub(crate) fn begin_edit_selected(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        let Some(selected) = self.selected_connection(cx) else {
            return;
        };
        let (draft, origin) = if selected.source == ConnectionSource::Env {
            (new_connection(Some(&selected)), None)
        } else {
            (selected.clone(), Some(selected))
        };
        self.menu_open = false;
        self.editing = Some(ConnectionFormState::new(draft, origin, window, cx));
        cx.notify();
    }

    pub(crate) fn delete_selected_connection(&mut self, cx: &mut Context<'_, Self>) {
        let Some(selected) = self.selected_connection(cx) else {
            return;
        };
        if selected.source != ConnectionSource::Manual {
            return;
        }
        self.change_store(cx, |store, place| {
            store.remove_connection(place, &selected.id);
        });
        self.menu_open = false;
        self.synced_sql = None;
        self.ensure_tables_loaded(cx);
        cx.notify();
    }

    pub(crate) fn cancel_editing(&mut self, cx: &mut Context<'_, Self>) {
        self.editing = None;
        cx.notify();
    }

    /// Saves the form. When another panel changed or removed the connection it started from,
    /// nothing is written: the form stays as typed, says why and offers a new connection.
    pub(crate) fn save_editing(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        let Some(mut form) = self.editing.take() else {
            return;
        };
        if !form.can_save() {
            self.editing = Some(form);
            return;
        }
        form.conflict = form
            .origin
            .as_ref()
            .and_then(|origin| FormConflict::with(origin, self.saved_connections(cx)));
        if form.conflict.is_some() {
            self.editing = Some(form);
            cx.notify();
            return;
        }
        let saved = finalize_draft(form.draft);
        self.change_store(cx, |store, place| store.save_connection(place, saved));
        self.synced_sql = None;
        self.deliver_pending(cx);
        self.sync_inputs(window, cx);
        self.ensure_tables_loaded(cx);
        cx.notify();
    }

    /// "Save as new connection": what was typed becomes a connection of its own.
    pub(crate) fn save_editing_as_new(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        if let Some(form) = self.editing.as_mut() {
            form.draft.id = new_connection(None).id;
            form.origin = None;
        }
        self.save_editing(window, cx);
    }

    fn refresh(&mut self, cx: &mut Context<'_, Self>) {
        self.reconnect_next = true;
        self.env_connection = self.local_env_connection();
        self.load_vault_databases(false, cx);
        self.refresh_nonce = self.refresh_nonce.wrapping_add(1);
        self.tables_load = None;
        self.columns_load = None;
        self.ensure_tables_loaded(cx);
        if let Some(connection) = self.selected_connection(cx) {
            let conn_key = connection_key(&connection);
            if let Some(table) = self
                .picked
                .as_ref()
                .filter(|p| p.key == conn_key)
                .map(|p| p.table.clone())
            {
                self.ensure_columns_loaded(&connection, &table, cx);
            }
        }
        self.deliver_pending(cx);
        cx.notify();
    }

    /// The selector: its icon, name and muted address at the start, the chevron at the end. All
    /// of the container opens the menu, which hangs from its left edge.
    fn render_connection_selector(
        &self,
        selected: Option<&PanelConnection>,
        window: &Window,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        let tokens = &self.tokens;
        let fg = to_hsla(tokens.foreground);
        let muted = to_hsla(tokens.muted_foreground);
        // Vault's mark for a Vault database, else the database glyph.
        let leading: AnyElement = match selected
            .filter(|conn| conn.source == ConnectionSource::Vault)
            .and_then(|_| icons::vault_mark(chrome::BAR_ICON_PX))
        {
            Some(mark) => mark,
            None => {
                superhero_icon("superhero/database.svg", chrome::BAR_ICON_PX, fg).into_any_element()
            }
        };
        let name = selected.map_or_else(
            || "Choose a connection".to_owned(),
            |conn| conn.name.clone(),
        );
        let target = selected
            .filter(|conn| conn.source != ConnectionSource::Vault)
            .map(|conn| connection_target(&conn.connection, conn.ssh_host.as_deref()));
        let state = if self.menu_open {
            BarButtonState::Open
        } else {
            BarButtonState::Idle
        };
        // The address shortens before the name.
        let text = h_flex()
            .flex_1()
            .min_w_0()
            .gap(px(6.0))
            .overflow_hidden()
            .child(
                div()
                    .id("db-connection-name")
                    .test_support()
                    .flex_none()
                    .max_w_full()
                    .truncate()
                    .child(name),
            )
            .children(target.map(|target| {
                div()
                    .min_w_0()
                    .truncate()
                    .font_weight(FontWeight::NORMAL)
                    .text_color(muted)
                    .child(target)
            }));
        let trigger = chrome::bar_group(tokens)
            .id("db-connection-trigger")
            .test_support()
            .a11y_button(
                "database.connection.trigger",
                selected.map_or_else(
                    || "Choose a connection".to_owned(),
                    |conn| format!("Database connection: {}", conn.name),
                ),
            )
            .aria_expanded(self.menu_open)
            .w_full()
            .min_w_0()
            .cursor_pointer()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(|panel, _, window, cx| panel.toggle_menu(window, cx)))
            .child(
                chrome::bar_button("db-connection-control", tokens, state)
                    .flex_1()
                    .justify_start()
                    .gap(px(6.0))
                    .px(px(8.0))
                    .text_color(fg)
                    .child(leading)
                    .child(text)
                    .child(
                        div()
                            .id("db-connection-chevron")
                            .test_support()
                            .flex_none()
                            .child(superhero_icon(
                                "superhero/chevron-down.svg",
                                chrome::BAR_ICON_PX,
                                fg,
                            )),
                    ),
            );

        // Records where the trigger is, so the menu can fit the room above or below it.
        let trigger_bounds = Rc::clone(&self.trigger_bounds);
        let mut anchor = div()
            .relative()
            .flex_1()
            .min_w_0()
            .child(
                canvas(
                    move |bounds, _, _| trigger_bounds.set(Some(bounds)),
                    |_, _, _, _| {},
                )
                .absolute()
                .size_full(),
            )
            .child(trigger);
        if self.menu_open {
            let total = self.connections(cx).len();
            let rows = self.menu_rows(cx);
            let wanted = menu_wanted_height(&rows, total, selected, self.vault_status);
            let placement = menu_placement(
                self.trigger_bounds.get(),
                window.viewport_size().height.as_f32(),
                wanted,
            );
            anchor = anchor.child(render_connection_menu(
                &ConnectionMenuView {
                    tokens,
                    total,
                    rows: &rows,
                    highlight: self.menu_highlight,
                    selected,
                    vault_status: self.vault_status,
                    vault_error: self.vault_error.as_deref(),
                    input: &self.menu_input,
                    scroll: &self.menu_scroll,
                    placement,
                },
                cx,
            ));
        }
        anchor.into_any_element()
    }

    /// The panel's bar. It has a line only over the workspace: a list, a form or the empty state
    /// under it is one part with it.
    fn render_toolbar(
        &self,
        selected: Option<&PanelConnection>,
        tables_loading: bool,
        window: &Window,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        let tokens = &self.tokens;
        let bar = chrome::bar(tokens, chrome::BarEdge::Top)
            .id("db-toolbar")
            .test_support()
            .a11y(Role::Toolbar, "panel.database.toolbar", "Database toolbar")
            .child(self.render_connection_selector(selected, window, cx));

        // With nothing open there is nothing to reload: the same slot adds a connection.
        let Some(connection) = selected else {
            return bar
                .border_b_0()
                .child(
                    bar_tool(
                        chrome::bar_loose_button("db-add-btn", tokens, BarButtonState::Idle),
                        "db-add-btn",
                        "superhero/add.svg",
                        "Add connection",
                        tokens,
                    )
                    .on_click(cx.listener(|panel, _, window, cx| {
                        panel.begin_add_connection(true, window, cx);
                    })),
                )
                .into_any_element();
        };

        // Refresh also reloads the `.env` and Vault's databases.
        let refresh_icon = if tables_loading {
            "superhero/spinner.svg"
        } else {
            "superhero/refresh.svg"
        };
        let refresh = |button: Stateful<gpui_kit::Div>, cx: &mut Context<'_, Self>| {
            bar_tool(button, "db-refresh-btn", refresh_icon, "Refresh", tokens)
                .on_click(cx.listener(|panel, _, _, cx| panel.refresh(cx)))
        };
        if self.editing.is_some() {
            let button = chrome::bar_loose_button("db-refresh-btn", tokens, BarButtonState::Idle);
            return bar
                .border_b_0()
                .child(refresh(button, cx))
                .into_any_element();
        }
        let button = chrome::bar_button("db-refresh-btn", tokens, BarButtonState::Idle);
        let tools = chrome::bar_group(tokens)
            .id("db-connection-tools")
            .test_support()
            .a11y_group("panel.database.connection-tools", "Connection actions")
            .child(refresh(button, cx))
            .child(
                bar_tool(
                    chrome::bar_button("db-disconnect-btn", tokens, BarButtonState::Idle),
                    "db-disconnect-btn",
                    "superhero/unplug.svg",
                    "Disconnect",
                    tokens,
                )
                .on_click(cx.listener(|panel, _, _, cx| panel.disconnect(cx))),
            );

        let play = if self.active_run(cx).is_some() {
            BarPlayState::Running
        } else if self.current_sql(&connection.id, cx).trim().is_empty() {
            BarPlayState::Off
        } else {
            BarPlayState::Ready
        };
        let run = chrome::bar_play_button("db-run-btn", tokens, play)
            .test_support()
            .a11y_button("panel.db-run-btn", "Run")
            .conn_tooltip(
                if play == BarPlayState::Running {
                    "Running…"
                } else {
                    "Run query (⌘↵)"
                },
                tokens,
            )
            .when(play == BarPlayState::Ready, |el| {
                el.on_click(cx.listener(|panel, _: &ClickEvent, _, cx| panel.run_current_sql(cx)))
            });
        bar.child(tools).child(run).into_any_element()
    }

    /// The tables of the open connection: a search in a bar of its own, then a list with the
    /// search's shape and edges.
    fn render_tables(
        &self,
        tables: Option<&[String]>,
        loading: bool,
        selected_table: Option<&str>,
        window: &Window,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        let tokens = &self.tokens;
        let fg = to_hsla(tokens.foreground);
        let muted = to_hsla(tokens.muted_foreground);
        let selected_bg = chrome::selected_fill(tokens);
        let row_hover = chrome::hover_fill(tokens);

        let focused = self.filter_input.focus_handle(cx).is_focused(window);
        let filter_field = chrome::bar_field(
            tokens,
            focused,
            "superhero/search.svg",
            Input::new(&self.filter_input)
                .aria_label("Filter tables")
                .appearance(false)
                .h(px(chrome::BAR_BUTTON_PX))
                .px_0()
                .text_size(px(UI_TEXT_PX)),
            None,
        )
        .id("db-table-filter")
        .test_support()
        .a11y_group("panel.database.filter", "Filter tables");

        // Half of the gap belongs to the row on either side of it, so the pointer is always on one.
        let half_gap = TABLE_ROW_GAP_PX / 2.0;
        let mut rows = v_flex()
            .id("db-tables-scroll")
            .a11y_group("panel.database.tables", "Tables")
            .flex_1()
            .min_h_0()
            .w_full()
            .overflow_y_scroll()
            .px(px(chrome::BAR_INSET_PX))
            .pt(px(TABLE_LIST_TOP_PX - chrome::BAR_INSET_PX - half_gap))
            .mb(px(chrome::CARD_LIST_CLEAR_PX - half_gap));

        if loading {
            rows = rows.child(
                h_flex()
                    .w_full()
                    .justify_center()
                    .py(px(12.0))
                    .child(superhero_icon("superhero/spinner.svg", 16.0, muted)),
            );
        }
        if let Some(tables) = tables {
            let visible = filter_tables(tables, &self.filter);
            if visible.is_empty() {
                rows = rows.child(
                    div()
                        .id("db-no-tables")
                        .test_support()
                        .a11y_group("panel.database.no-tables", "No tables")
                        .px(px(12.0))
                        .py(px(4.0))
                        .text_size(px(UI_TEXT_PX))
                        .line_height(px(UI_LINE_HEIGHT_PX))
                        .text_color(muted)
                        .child("No tables"),
                );
            }
            let mut ids = ListRowIds::new("panel.database.table");
            for name in visible {
                let row_id = ids.id_for(&name);
                let is_selected = selected_table == Some(name.as_str());
                let click_name = name.clone();
                rows = rows.child(
                    div()
                        .id(row_id.clone())
                        .test_support()
                        .a11y_button(row_id.clone(), name.clone())
                        .aria_selected(is_selected)
                        .group(row_id.clone())
                        .flex_shrink_0()
                        .w_full()
                        .py(px(half_gap))
                        .cursor_pointer()
                        .on_click(cx.listener(move |panel, _, window, cx| {
                            panel.open_table(click_name.clone(), window, cx);
                        }))
                        .child(
                            h_flex()
                                .h(px(chrome::BAR_CONTROL_PX))
                                .w_full()
                                .rounded(px(chrome::BAR_CONTROL_RADIUS_PX))
                                // The name starts under the search's icon, optically centred.
                                .px(px(10.0))
                                .pt(px(3.0))
                                .pb(px(5.0))
                                .text_size(px(UI_TEXT_PX))
                                .line_height(px(UI_LINE_HEIGHT_PX))
                                .text_color(if is_selected { fg } else { muted })
                                .when(is_selected, |el| el.bg(selected_bg))
                                .when(!is_selected, |el| {
                                    el.group_hover(row_id, move |s| s.bg(row_hover))
                                })
                                .child(div().min_w_0().flex_1().truncate().child(name)),
                        ),
                );
            }
        }

        v_flex()
            .id("db-tables")
            .test_support()
            .w(relative(TABLE_LIST_SHARE))
            .min_w(px(TABLE_LIST_MIN_WIDTH_PX))
            .max_w(px(TABLE_LIST_MAX_WIDTH_PX))
            .flex_shrink_0()
            .min_h_0()
            .border_r_1()
            .border_color(chrome::bar_line(tokens))
            .child(
                h_flex()
                    .flex_shrink_0()
                    .p(px(chrome::BAR_INSET_PX))
                    .child(filter_field),
            )
            .child(rows)
            .into_any_element()
    }

    /// How many rows the query's box shows: as many as its text wraps to, within its limits.
    fn sql_rows(&self, cx: &App) -> usize {
        self.sql_input
            .read(cx)
            .display_map()
            .wrap_row_count()
            .clamp(SQL_MIN_ROWS, SQL_MAX_ROWS)
    }

    /// The query in a box that grows with its text, level with the tables' search.
    fn render_sql_box(&self, window: &Window, cx: &mut Context<'_, Self>) -> AnyElement {
        let focused = self.sql_input.focus_handle(cx).is_focused(window);
        let rows = self.sql_rows(cx);
        let height =
            |rows: usize| px(rows as f32 * SQL_ROW_PX + 2.0 * (SQL_PAD_Y_PX + SQL_BOX_LINE_PX));
        // Another width or the first layout can wrap the text to another number of rows, which
        // is known only once it is laid out.
        let panel = cx.entity().downgrade();
        let regrow = canvas(
            move |_, window, cx| {
                let wrapped = panel.read_with(cx, |panel, cx| panel.sql_rows(cx));
                if wrapped.is_ok_and(|wrapped| wrapped != rows) {
                    window.on_next_frame(move |_, cx| {
                        let _ = panel.update(cx, |_, cx| cx.notify());
                    });
                }
            },
            |_, _, _, _| {},
        );
        chrome::bar_text_box(&self.tokens, focused)
            .id("db-sql-box")
            .test_support()
            .a11y_group("panel.database.sql", "SQL editor")
            .flex_shrink_0()
            .m(px(chrome::BAR_INSET_PX))
            .h(height(rows))
            .min_h(height(SQL_MIN_ROWS))
            .max_h(relative(SQL_MAX_SHARE))
            .py(px(SQL_PAD_Y_PX))
            .overflow_hidden()
            .child(
                div().flex_1().min_h_0().ml(px(SQL_TEXT_SHIFT_PX)).child(
                    Editor::new(&self.sql_input)
                        .xsmall()
                        .h(relative(1.0))
                        .aria_label("SQL query")
                        .font_family(SharedString::from(MONO_FONT))
                        .appearance(false)
                        .text_size(px(XS_TEXT_PX))
                        .line_height(px(SQL_ROW_PX)),
                ),
            )
            .child(regrow.absolute().size_0())
            .into_any_element()
    }

    fn render_workspace(
        &self,
        connection: &PanelConnection,
        window: &Window,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        let tokens = &self.tokens;
        let entity = cx.entity();
        let conn_key = connection_key(connection);
        let expected_tables_key = format!("{conn_key}:{}", self.refresh_nonce);
        let tables_load = self
            .tables_load
            .as_ref()
            .filter(|load| load.key == expected_tables_key);
        let tables_loading = tables_load.is_some_and(|load| load.loading);
        let tables_error = tables_load.and_then(|load| load.error.as_deref());
        let tables = tables_load.and_then(|load| load.data.as_deref());

        let selected_table = self
            .picked
            .as_ref()
            .filter(|p| p.key == conn_key)
            .map(|p| p.table.as_str());

        let expected_columns_key =
            selected_table.map(|table| format!("{conn_key}:{table}:{}", self.refresh_nonce));
        let columns_load = expected_columns_key.as_deref().and_then(|expected| {
            self.columns_load
                .as_ref()
                .filter(|load| load.key == expected)
        });
        let columns = columns_load.and_then(|load| load.data.as_deref());
        let columns_error = columns_load.and_then(|load| load.error.as_deref());

        let current_query = self.shown_query(cx);
        let result = current_query.and_then(|q| q.result.as_ref());
        let running = self.active_run(cx).is_some();
        let query_error = current_query.and_then(|q| q.error.as_deref());
        let muted = to_hsla(tokens.muted_foreground);

        // A query that returned nothing still counts: `0`, as `result?.rows.length` does. One that
        // was cut off says so at the end of the row instead.
        let tabs = [
            ResultTab {
                id: "rows",
                label: "Rows",
                count: result.filter(|res| !res.truncated).map(|res| res.row_count),
            },
            ResultTab {
                id: "structure",
                label: "Structure",
                count: columns.map(<[DatabaseColumn]>::len),
            },
        ];
        let figures = result.map(|result| render_result_figures(tokens, result));
        let tabs_bar =
            render_result_tabs(tokens, &tabs, self.tab, figures, move |next_tab, _, cx| {
                entity.update(cx, |panel, cx| {
                    panel.tab = next_tab;
                    cx.notify();
                });
            });

        let hint = |id: &'static str, text: &'static str| {
            div()
                .id(id)
                .test_support()
                .a11y_group(format!("panel.database.{id}"), text)
                .p(px(RESULT_TEXT_X_PX))
                .text_size(px(UI_TEXT_PX))
                .line_height(px(UI_LINE_HEIGHT_PX))
                .text_color(muted)
                .child(text)
                .into_any_element()
        };
        let result_body: AnyElement = if self.tab == "rows" {
            if let Some(err) = query_error {
                render_notice(tokens, "db-query-error", err.to_owned())
            } else if result.is_some() {
                self.grid
                    .clone()
                    .cached(ResultsGrid::style())
                    .into_any_element()
            } else {
                hint(
                    "db-rows-hint",
                    if running {
                        "Running…"
                    } else {
                        "Pick a table, or write a query and press ⌘↵."
                    },
                )
            }
        } else if selected_table.is_none() {
            hint("db-structure-hint", "Pick a table to see its columns.")
        } else if let Some(err) = columns_error {
            render_notice(tokens, "db-columns-error", err.to_owned())
        } else if let Some(cols) = columns {
            render_structure_list(tokens, cols)
        } else {
            h_flex()
                .w_full()
                .justify_center()
                .py(px(12.0))
                .child(superhero_icon("superhero/spinner.svg", 16.0, muted))
                .into_any_element()
        };

        let right_column = v_flex()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .child(self.render_sql_box(window, cx))
            .child(tabs_bar)
            .child(
                div()
                    .id("db-result-scroll")
                    .a11y_group("panel.database.results", "Query results")
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    // The rows' lines and hover fill reach the card's side.
                    .mb(px(chrome::CARD_BOTTOM_CLEAR_PX))
                    // The rows scroll in their own view.
                    .when(self.tab != "rows" || result.is_none(), |el| {
                        el.overflow_y_scroll()
                    })
                    .child(result_body),
            );

        let mut container = v_flex().flex_1().min_h_0().w_full();
        if let Some(err) = tables_error {
            container = container.child(render_connection_alert(tokens, err));
        }
        container
            .child(
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .items_stretch()
                    .child(self.render_tables(tables, tables_loading, selected_table, window, cx))
                    .child(right_column),
            )
            .into_any_element()
    }
}

/// An icon button of the panel's bar: its name for screen readers and its tooltip.
fn bar_tool(
    button: Stateful<gpui_kit::Div>,
    id: &'static str,
    icon_path: &'static str,
    label: &'static str,
    tokens: &Tokens,
) -> impl StatefulInteractiveElement + IntoElement + use<> {
    button
        .test_support()
        .a11y_button(format!("panel.{id}"), label)
        .child(chrome::bar_icon(
            id,
            icon_path,
            tokens,
            BarButtonState::Idle,
        ))
        .conn_tooltip(label, tokens)
}

impl Render for DatabasePanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) -> impl IntoElement {
        self.sync_inputs(window, cx);
        if self.place.is_none() {
            // The shared empty state, as the panel shows with no database (`EmptyState`).
            return v_flex()
                .id("database-panel")
                .a11y_group("panel.database", "Database")
                .size_full()
                .child(empty_state::render_empty_state(
                    window,
                    &self.tokens,
                    EmptyState {
                        id: "db-no-project",
                        ax_id: "panel.database.no-project",
                        label: "Database",
                        icon: "superhero/database.svg",
                        title: SharedString::from("No project"),
                        description:
                            "Database connections are only available from a project thread."
                                .split(' ')
                                .map(empty_state::word)
                                .collect(),
                        actions: Vec::new(),
                    },
                ))
                .into_any_element();
        }

        let selected = self.selected_connection(cx);
        let tables_loading = selected.as_ref().is_some_and(|conn| {
            let expected = format!("{}:{}", connection_key(conn), self.refresh_nonce);
            self.tables_load
                .as_ref()
                .is_some_and(|load| load.key == expected && load.loading)
        });

        let toolbar = self.render_toolbar(selected.as_ref(), tables_loading, window, cx);
        let body: AnyElement = if let Some(form) = &self.editing {
            form.render(&self.tokens, window, cx)
        } else if let Some(connection) = &selected {
            self.render_workspace(connection, window, cx)
        } else {
            self.render_empty_no_connection(window, cx)
        };

        v_flex()
            .id("database-panel")
            .a11y_group("panel.database", "Database")
            .size_full()
            // ⌘↵ is the editor's own Enter action, which types a newline. Actions go before key
            // listeners, so the panel takes this one on its way down.
            .capture_action(cx.listener(|panel, action: &Enter, _, cx| {
                if action.secondary && panel.editing.is_none() && !panel.menu_open {
                    panel.run_current_sql(cx);
                    cx.stop_propagation();
                }
            }))
            // No action is bound to ⌃↵, nor to ⌘↵ outside a text field.
            .capture_key_down(cx.listener(|panel, event: &KeyDownEvent, window, cx| {
                let k = &event.keystroke;
                if panel.menu_open && k.key == "escape" {
                    panel.escape_menu(window, cx);
                    cx.stop_propagation();
                    return;
                }
                // Escape in the tables' search empties it and leaves it.
                if k.key == "escape"
                    && !panel.filter.is_empty()
                    && panel.filter_input.focus_handle(cx).is_focused(window)
                {
                    panel.filter.clear();
                    panel
                        .filter_input
                        .update(cx, |input, cx| input.set_value("", window, cx));
                    window.blur(cx);
                    cx.notify();
                    cx.stop_propagation();
                    return;
                }
                if k.key == "escape"
                    && let Some(form) = panel.editing.as_mut()
                    && form.driver_menu_open
                {
                    form.driver_menu_open = false;
                    cx.notify();
                    cx.stop_propagation();
                    return;
                }
                if panel.editing.is_none()
                    && k.key == "enter"
                    && (k.modifiers.platform || k.modifiers.control)
                {
                    panel.run_current_sql(cx);
                    cx.stop_propagation();
                }
            }))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|panel, _, _, cx| {
                    if panel.menu_open {
                        panel.menu_open = false;
                        cx.notify();
                    }
                    if let Some(form) = panel.editing.as_mut()
                        && form.driver_menu_open
                    {
                        form.driver_menu_open = false;
                        cx.notify();
                    }
                }),
            )
            .when(self.menu_open, |el| el.on_mouse_down_out(cx.listener(|panel, _, _, cx| { panel.menu_open = false; cx.notify(); })))
            .child(toolbar)
            .child(body)
            .into_any_element()
    }
}
