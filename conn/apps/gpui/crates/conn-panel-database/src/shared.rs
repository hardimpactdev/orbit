//! The one owner of the saved Database state in the app. Every panel shares it, and nothing else
//! reads or writes `database.json`, so no panel can write back an older copy over another's save.

use std::path::PathBuf;

use conn_ui::prefs::write_private_file;
use gpui_kit::{App, AppContext as _, Context, Entity, EntityId, EventEmitter, Global};

use super::store::DatabaseStore;

/// The saved state changed, by the panel `by` or by no panel.
#[derive(Debug, Clone, Copy)]
pub(crate) struct StoreChanged {
    pub(crate) by: Option<EntityId>,
}

/// The saved state of every Database panel, and the file it is kept in.
#[derive(Debug)]
pub(crate) struct SharedStore {
    /// `None` in tests: they never read or write the user's saved connections.
    path: Option<PathBuf>,
    store: DatabaseStore,
    /// The last write failed: what is on screen lives only in this process.
    unsaved: bool,
}

struct AppStore(Entity<SharedStore>);

impl Global for AppStore {}

impl EventEmitter<StoreChanged> for SharedStore {}

impl SharedStore {
    /// The app's store, read from disk when the first panel asks for it.
    pub(crate) fn of_app(cx: &mut App) -> Entity<Self> {
        if let Some(shared) = cx.try_global::<AppStore>() {
            return shared.0.clone();
        }
        Self::install(store_path(), cx)
    }

    fn install(path: Option<PathBuf>, cx: &mut App) -> Entity<Self> {
        let store = path.as_ref().and_then(Self::read).unwrap_or_default();
        let shared = cx.new(|_| Self {
            path,
            store,
            unsaved: false,
        });
        cx.set_global(AppStore(shared.clone()));
        shared
    }

    fn read(path: &PathBuf) -> Option<DatabaseStore> {
        let json = std::fs::read_to_string(path).ok()?;
        DatabaseStore::from_persisted_json(&json).ok()
    }

    /// Takes what the file holds now. Nothing to do while no panel asked for the store: it is read
    /// then.
    pub(crate) fn reload(cx: &mut App) {
        let Some(shared) = cx.try_global::<AppStore>().map(|store| store.0.clone()) else {
            return;
        };
        shared.update(cx, |shared, cx| {
            if let Some(store) = shared.path.as_ref().and_then(Self::read) {
                shared.store = store;
                shared.unsaved = false;
                cx.emit(StoreChanged { by: None });
                cx.notify();
            }
        });
    }

    /// Makes the file at `path` the app's store, as a start of the app does; without one the
    /// store starts empty and is kept in memory. For tests.
    pub(crate) fn start_at(path: Option<PathBuf>, cx: &mut App) {
        Self::install(path, cx);
    }

    pub(crate) fn store(&self) -> &DatabaseStore {
        &self.store
    }

    /// Whether the last write failed.
    pub(crate) fn unsaved(&self) -> bool {
        self.unsaved
    }

    pub(crate) fn set_unsaved(&mut self, unsaved: bool) {
        self.unsaved = unsaved;
    }

    /// Applies one change of `by`, writes the file and tells the panels.
    pub(crate) fn change(
        &mut self,
        by: Option<EntityId>,
        change: impl FnOnce(&mut DatabaseStore),
        cx: &mut Context<'_, Self>,
    ) {
        change(&mut self.store);
        self.unsaved = !self.write();
        cx.emit(StoreChanged { by });
        cx.notify();
    }

    /// Tries a failed write again. Whether the state is on disk; no panel asked for it yet when
    /// there is no store.
    pub(crate) fn save_now(cx: &mut App) -> bool {
        let Some(shared) = cx.try_global::<AppStore>().map(|store| store.0.clone()) else {
            return true;
        };
        shared.update(cx, |shared, _| {
            if shared.unsaved {
                shared.unsaved = !shared.write();
            }
            !shared.unsaved
        })
    }

    /// Replaces the file. Returns whether the state is saved; a failed write leaves the earlier
    /// file as it was.
    fn write(&self) -> bool {
        let Some(path) = &self.path else {
            return true;
        };
        let written = self
            .store
            .to_persisted_json()
            .map_err(std::io::Error::other)
            .and_then(|json| write_private_file(path, &json));
        if let Err(error) = &written {
            eprintln!("database panel: could not save state: {error}");
        }
        written.is_ok()
    }
}

/// Where saved connections and SQL live (`database.json`).
fn store_path() -> Option<PathBuf> {
    if cfg!(test) || conn_ui::in_test() {
        return None;
    }
    let home = std::env::var_os("HOME")?;
    Some(PathBuf::from(home).join("Library/Application Support/conn-gpui/database.json"))
}
