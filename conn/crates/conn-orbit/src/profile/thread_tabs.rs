//! Shared thread tabs: the profile's `threadTabs` section, over the same section versions, notices
//! and conflict retries as every other section.
//!
//! A device keeps a [`ThreadTabsSync`] beside its own tabs, for the profile it is bound to:
//!
//! 1. At launch, [`ThreadTabsSync::restored`] with the tabs it still has.
//! 2. After reading the settings (a `conn.profile.updated` notice, a reconnect),
//!    [`ThreadTabsSync::merge`]. After a change here, [`OrbitProfileClient::push_thread_tabs`].
//! 3. Adopt every thread of the answer (`conn_state::ThreadPanels::adopt`), then keep its `sync`.
//!
//! A failed push answers no new state, so the changes stay pending against the old one. Its answer
//! may only be lost: keep [`ThreadTabsSync::sending`] while a push runs, and the next merge knows.
//!
//! The section has room for so much. A push puts what changed first and evicts the threads that
//! changed longest ago. An evicted thread is not closed anywhere: each device keeps its tabs and
//! what it last shared, and shares the thread again only after another change to it. A thread too
//! large to share is held back the same way, without holding up the others.
//!
//! Tabs of a retired surface are translated when they are read
//! ([`conn_state::translate_retired_tabs`]), from the profile and from this device's own state
//! ([`ThreadTabsSync::translate_retired_tabs`]). A thread is written translated only once
//! something else in it changed.

use std::collections::BTreeSet;

use conn_state::thread_tabs::{
    EnvironmentId, MAX_CLOSED, SCHEMA, SECTION, TabId, ThreadId, ThreadTabs, ThreadTabsSection,
    merge_thread_tabs, random_tab_id, translate_retired_tabs,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use super::{
    OrbitProfileClient, OrbitProfileSettings, ProfileError, ProfileResult, invalid, section_version,
};

/// What this device knows about the threads it shares, saved with its own tabs.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadTabsSync {
    /// Each thread as last shared: the base of the next merge. It outlives an eviction.
    shared: Vec<ThreadTabs>,
    /// Threads the section had no room for, as they were then. They wait for another change.
    withheld: Vec<ThreadTabs>,
    /// Pushes that no answer confirmed, the oldest first. The profile may have taken one of them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    sent: Vec<Sent>,
    /// What this device's marks start with, once it has pushed ([`Sent::mark`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    device: Option<String>,
}

/// A push that no answer confirmed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Sent {
    /// A random id the push adds to the closed tabs of every thread it writes. No tab ever has it,
    /// and every device passes the closed tabs on, so a thread that names it took this push. What
    /// else the thread holds proves nothing: a file has the same tab id on every device.
    mark: TabId,
    /// The section's version the push was written over.
    version: i64,
    /// The threads changed here, as they were then.
    threads: Vec<ThreadTabs>,
}

/// How many unconfirmed pushes are kept: the first, which most likely arrived before the network
/// went, and the latest ones.
const MAX_SENT: usize = 8;

/// The tabs every device should show, and what this one still has to share.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ThreadTabsMerge {
    /// Each thread this device or the profile has, merged. The caller adopts all of them.
    pub threads: Vec<ThreadTabs>,
    /// What to keep once `threads` are adopted.
    pub sync: ThreadTabsSync,
    /// The threads with changes the profile does not have, ordered by thread.
    pending: Vec<ThreadTabs>,
    /// The mark of the push that writes them ([`Sent::mark`]), and what this device's marks start
    /// with. An older mark of its own goes.
    mark: Option<(TabId, String)>,
}

type Key<'a> = (&'a EnvironmentId, &'a ThreadId);

fn find<'a>(threads: &'a [ThreadTabs], key: Key<'_>) -> Option<&'a ThreadTabs> {
    threads.iter().find(|thread| thread.key() == key)
}

impl ThreadTabsSync {
    /// Reads the tabs of retired surfaces that an older app saved here as [`Self::merge`] reads
    /// the profile's, so one tab is the same tab on both sides of the next merge.
    pub fn translate_retired_tabs(&mut self) {
        let sent = self.sent.iter_mut().flat_map(|push| &mut push.threads);
        for thread in self.shared.iter_mut().chain(&mut self.withheld).chain(sent) {
            translate_retired_tabs(thread);
        }
    }

    /// The tab that shows in a thread on the user's devices, as last shared.
    #[must_use]
    pub fn selected(&self, environment: &str, thread: &str) -> Option<&TabId> {
        self.shared(environment, thread)?.selected.as_ref()
    }

    /// A thread's tabs as last shared; `None` when the profile never said anything of them. Known to
    /// have none is not that.
    #[must_use]
    pub fn shared(&self, environment: &str, thread: &str) -> Option<&ThreadTabs> {
        self.shared.iter().find(|shared| {
            shared.environment_id.as_str() == environment && shared.thread_id.as_str() == thread
        })
    }

    /// This state for a device that starts with only the threads of `local`. A thread it no longer
    /// has was dropped, not emptied, so it takes the shared tabs again as on a first join.
    #[must_use]
    pub fn restored(mut self, local: &[ThreadTabs]) -> Self {
        for threads in [&mut self.shared, &mut self.withheld] {
            threads.retain(|thread| find(local, thread.key()).is_some());
        }
        for push in &mut self.sent {
            push.threads
                .retain(|thread| find(local, thread.key()).is_some());
        }
        self
    }

    /// This state while a push of `local` over `latest` runs. Keep it, saved with the tabs, until
    /// the push answers. When the answer is lost, the next merge finds the push's mark in the
    /// threads the profile took: what changed here since is then a change to those tabs. Without
    /// the mark they never arrived, and a tab like one of them is another device's.
    #[must_use]
    pub fn sending(&self, local: &[ThreadTabs], latest: &OrbitProfileSettings) -> Self {
        let device = self
            .device
            .clone()
            .unwrap_or_else(|| format!("push:{}:", &random_tab_id().as_str()[..8]));
        let changed = |thread: &&ThreadTabs| {
            find(&self.shared, thread.key())
                .is_none_or(|base| base.tabs != thread.tabs || base.selected != thread.selected)
        };
        let mark = format!("{device}{}", random_tab_id().as_str());
        let mut sent = self.sent.clone();
        if sent.len() == MAX_SENT {
            sent.remove(1);
        }
        sent.push(Sent {
            mark: TabId::new(&mark).unwrap_or_else(random_tab_id),
            version: section_version(latest, SECTION),
            threads: local.iter().filter(changed).cloned().collect(),
        });
        Self {
            sent,
            device: Some(device),
            ..self.clone()
        }
    }

    /// `key`'s thread as the latest push that `theirs` took sent it.
    fn taken(&self, key: Key<'_>, theirs: Option<&ThreadTabs>) -> Option<&ThreadTabs> {
        let closed = &theirs?.closed;
        let mut taken = self
            .sent
            .iter()
            .rev()
            .filter(|push| closed.contains(&push.mark));
        taken.find_map(|push| find(&push.threads, key))
    }

    /// Merges this device's tabs with the profile's. A thread missing from either side changes
    /// nothing on the other.
    ///
    /// # Errors
    ///
    /// [`ProfileError::Unsupported`] for a section of a newer schema and
    /// [`ProfileError::InvalidResponse`] for a malformed one. Neither may be merged or replaced.
    pub fn merge(
        &self,
        local: &[ThreadTabs],
        settings: &OrbitProfileSettings,
    ) -> ProfileResult<ThreadTabsMerge> {
        let mut remote = read_section(settings)?;
        for thread in &mut remote {
            translate_retired_tabs(thread);
        }
        // Once the section changed, a push is in it or never will be: its version is taken.
        let version = section_version(settings, SECTION);
        let waiting = self.sent.iter().filter(|push| push.version >= version);
        let keys: BTreeSet<Key<'_>> = local.iter().chain(&remote).map(ThreadTabs::key).collect();
        let mut merge = ThreadTabsMerge {
            threads: Vec::with_capacity(keys.len()),
            sync: Self {
                sent: waiting.cloned().collect(),
                device: self.device.clone(),
                ..Self::default()
            },
            pending: Vec::new(),
            mark: self
                .sent
                .last()
                .map(|push| push.mark.clone())
                .zip(self.device.clone()),
        };
        for key in keys {
            let theirs = find(&remote, key);
            let Some(mine) = find(local, key) else {
                merge.threads.extend(theirs.cloned());
                merge.sync.shared.extend(theirs.cloned());
                continue;
            };
            // A push the profile took is what this device last shared, its closes included.
            let base = self.taken(key, theirs).or(find(&self.shared, key));
            let merged = merge_thread_tabs(base, mine, theirs);
            let changed = match theirs.or(base) {
                Some(known) => merged != *known,
                None => !merged.tabs.is_empty(),
            };
            if changed {
                let waits = find(&self.withheld, key) == Some(&merged);
                let list = if waits {
                    &mut merge.sync.withheld
                } else {
                    &mut merge.pending
                };
                list.push(merged.clone());
            }
            merge.sync.shared.extend(next_base(base, theirs));
            merge.threads.push(merged);
        }
        Ok(merge)
    }
}

/// The base after a merge: what the profile has now, or had before it evicted the thread. A tab
/// shared earlier that the profile does not know now stays in the base, so closing it here, before
/// or after this merge, is still a close other devices hear of.
fn next_base(base: Option<&ThreadTabs>, theirs: Option<&ThreadTabs>) -> Option<ThreadTabs> {
    match (base, theirs) {
        // As if nothing had changed here.
        (Some(base), Some(theirs)) => Some(merge_thread_tabs(Some(base), base, Some(theirs))),
        (base, theirs) => theirs.or(base).cloned(),
    }
}

impl ThreadTabsMerge {
    /// Whether this device has changes to push.
    #[must_use]
    pub fn needs_push(&self) -> bool {
        !self.pending.is_empty()
    }

    /// The section to write over the one in `settings`, or `None` when nothing can be shared.
    fn section(
        &self,
        settings: &OrbitProfileSettings,
    ) -> ProfileResult<Option<Map<String, Value>>> {
        let mut threads: Vec<ThreadTabs> = self
            .pending
            .iter()
            .map(|thread| self.marked(thread))
            .filter(|thread| thread.check().is_ok())
            .collect();
        if threads.is_empty() {
            return Ok(None);
        }
        let unchanged = read_section(settings)?
            .into_iter()
            .filter(|thread| find(&threads, thread.key()).is_none())
            .collect::<Vec<_>>();
        threads.extend(unchanged);
        let mut section = ThreadTabsSection::new(threads);
        section.evict_to_fit();
        match serde_json::to_value(section) {
            Ok(Value::Object(section)) => Ok(Some(section)),
            _ => Err(invalid(SECTION)),
        }
    }

    /// `thread` with the push's mark, unless that leaves it no room.
    fn marked(&self, thread: &ThreadTabs) -> ThreadTabs {
        let Some((mark, device)) = &self.mark else {
            return thread.clone();
        };
        let mut marked = thread.clone();
        marked
            .closed
            .retain(|id| !id.as_str().starts_with(device.as_str()));
        marked.closed.insert(0, mark.clone());
        marked.closed.truncate(MAX_CLOSED);
        if marked.check().is_ok() {
            marked
        } else {
            thread.clone()
        }
    }

    /// After a push: what is still not in the profile found no room there.
    fn pushed(mut self) -> Self {
        self.sync.sent.clear();
        self.sync.withheld.append(&mut self.pending);
        self
    }
}

fn read_section(settings: &OrbitProfileSettings) -> ProfileResult<Vec<ThreadTabs>> {
    let Some(value) = settings.document.get(SECTION).filter(|v| !v.is_null()) else {
        return Ok(Vec::new());
    };
    let schema = value.get("schema").and_then(Value::as_i64);
    if schema.is_some_and(|schema| schema > SCHEMA) {
        return Err(ProfileError::Unsupported);
    }
    ThreadTabsSection::decode(value)
        .map(|section| section.threads)
        .map_err(|_| invalid(SECTION))
}

impl OrbitProfileClient {
    /// Shares this device's tab changes. Answers the settings the profile then holds, for the next
    /// push to start from, and the merge with them.
    /// `latest` is the settings document as last read. A stale one is read again and merged again,
    /// and nothing is sent when the profile already has every change it has room for.
    ///
    /// # Errors
    ///
    /// As [`ThreadTabsSync::merge`], and what the write answered, a version conflict after the last
    /// retry included. `sync` and `local` still hold every change then.
    pub async fn push_thread_tabs(
        &self,
        profile_id: i64,
        sync: &ThreadTabsSync,
        local: &[ThreadTabs],
        latest: &OrbitProfileSettings,
    ) -> ProfileResult<(OrbitProfileSettings, ThreadTabsMerge)> {
        let candidate = |latest: &OrbitProfileSettings| sync.merge(local, latest)?.section(latest);
        let saved = match candidate(latest)? {
            Some(first) => {
                let version = section_version(latest, SECTION);
                self.push_section(profile_id, SECTION, version, first, candidate)
                    .await?
            }
            None => latest.clone(),
        };
        let merge = sync.merge(local, &saved)?.pushed();
        Ok((saved, merge))
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::{Arc, Mutex};

    use conn_state::thread_tabs::{Destination, MAX_TABS, Tab, TabKind, Title};
    use serde_json::json;

    use super::*;
    use crate::hub::{BoxFuture, HubError, HubMethod, HubRequest, HubResponse, HubTransport};
    use crate::profile::SETTINGS_VERSION_CONFLICT;

    #[derive(Deserialize)]
    struct Patch {
        sections: BTreeMap<String, PatchedSection>,
    }

    #[derive(Deserialize)]
    struct PatchedSection {
        version: i64,
        value: Value,
    }

    /// A Hub that stores one profile, with the section's own checks and versions.
    #[derive(Default)]
    struct Hub {
        section: Option<Value>,
        version: i64,
        patches: usize,
        /// How many more patches to refuse as stale.
        busy: usize,
    }

    impl Hub {
        fn document(&self) -> Value {
            let mut settings = json!({"workspaces": [], "appearance": {"schema": 1}});
            if let Some(section) = &self.section {
                settings[SECTION] = section.clone();
            }
            json!({"data": {
                "profile_id": 7, "version": self.version + 1, "updated_at": "now",
                "settings": settings,
                "sections": {
                    "appearance": {"version": 1},
                    SECTION: {"version": self.version},
                },
            }})
        }

        fn answer(&mut self, request: &HubRequest) -> (u16, Value) {
            if request.method == HubMethod::Get {
                return (200, self.document());
            }
            let body = request.body.as_deref().unwrap_or_default();
            let mut patch: Patch = serde_json::from_str(body).expect("a patch");
            let sent = patch.sections.remove(SECTION).expect("the section");
            assert!(patch.sections.is_empty(), "no other section changes");
            self.patches += 1;
            if self.busy > 0 || sent.version != self.version {
                self.busy = self.busy.saturating_sub(1);
                let error = json!({"code": SETTINGS_VERSION_CONFLICT, "message": "stale"});
                return (409, json!({"error": error}));
            }
            ThreadTabsSection::decode(&sent.value).expect("the Hub would refuse this");
            self.section = Some(sent.value);
            self.version += 1;
            (200, self.document())
        }
    }

    struct Wire(Mutex<Hub>);

    impl HubTransport for Wire {
        fn send(&self, request: HubRequest) -> BoxFuture<'_, Result<HubResponse, HubError>> {
            let (status, body) = self.0.lock().expect("hub").answer(&request);
            let body = body.to_string();
            Box::pin(async move { Ok(HubResponse { status, body }) })
        }
    }

    /// One Mac: its tabs, its sync state and the settings it read last.
    struct Mac {
        client: OrbitProfileClient,
        local: Vec<ThreadTabs>,
        sync: ThreadTabsSync,
        read: OrbitProfileSettings,
    }

    impl Mac {
        async fn new(wire: &Arc<Wire>, local: Vec<ThreadTabs>) -> Self {
            let client = OrbitProfileClient::new(wire.clone());
            let read = client.settings(7).await.expect("settings");
            Self {
                client,
                local,
                sync: ThreadTabsSync::default(),
                read,
            }
        }

        fn adopt(&mut self, merge: ThreadTabsMerge) {
            self.sync = merge.sync;
            self.local = merge.threads;
            for thread in &mut self.local {
                thread.closed.clear(); // as `RightPanelTabs::share` answers it
            }
        }

        async fn pull(&mut self) -> bool {
            self.read = self.client.settings(7).await.expect("settings");
            let merge = self.sync.merge(&self.local, &self.read).expect("merges");
            let needs_push = merge.needs_push();
            self.adopt(merge);
            needs_push
        }

        /// Pushes from the settings read last, stale or not.
        async fn push(&mut self) -> ProfileResult<()> {
            let push = self
                .client
                .push_thread_tabs(7, &self.sync, &self.local, &self.read);
            let (read, merge) = push.await?;
            self.read = read;
            self.adopt(merge);
            Ok(())
        }

        fn thread(&mut self, id: &str) -> &mut ThreadTabs {
            let found = self.local.iter_mut().find(|t| t.thread_id.as_str() == id);
            found.expect("the thread")
        }

        fn close(&mut self, thread: &str, tab: &str) {
            let thread = self.thread(thread);
            thread.tabs.retain(|t| t.id.as_str() != tab);
            if thread.selected.as_ref().is_some_and(|s| s.as_str() == tab) {
                thread.selected = thread.tabs.first().map(|t| t.id.clone());
            }
        }

        fn rename(&mut self, thread: &str, tab: &str, title: &str) {
            let mut tabs = self.thread(thread).tabs.iter_mut();
            let tab = tabs.find(|t| t.id.as_str() == tab).expect("the tab");
            tab.title = Title::new(title);
        }

        fn ids(&mut self, thread: &str) -> Vec<String> {
            let tabs = &self.thread(thread).tabs;
            tabs.iter().map(|t| t.id.clone().into()).collect()
        }
    }

    fn tab(id: &str) -> Tab {
        Tab {
            id: TabId::new(id).expect("an id"),
            kind: TabKind::Browser,
            title: Title::new(id),
            destination: Destination::url("https://example.test/?page=1"),
        }
    }

    fn thread(id: &str, tabs: &[&str]) -> ThreadTabs {
        ThreadTabs {
            environment_id: EnvironmentId::new("env").expect("an id"),
            thread_id: ThreadId::new(id).expect("an id"),
            tabs: tabs.iter().map(|id| tab(id)).collect(),
            selected: tabs.first().and_then(|id| TabId::new(id)),
            closed: Vec::new(),
        }
    }

    fn wire() -> Arc<Wire> {
        Arc::new(Wire(Mutex::new(Hub::default())))
    }

    fn patches(wire: &Wire) -> usize {
        wire.0.lock().expect("hub").patches
    }

    #[tokio::test]
    async fn thread_tabs_merge_after_conflict() {
        let wire = wire();
        let start = vec![thread("t1", &["a", "b", "c", "d"]), thread("t2", &["x"])];
        let mut nick = Mac::new(&wire, start).await;
        nick.push().await.expect("shares");
        let mut studio = Mac::new(&wire, Vec::new()).await;
        assert!(!studio.pull().await);
        assert_eq!(studio.ids("t1"), ["a", "b", "c", "d"]);

        // From one base: a close, an edit of another thread and of `c` on one Mac ...
        nick.close("t1", "a");
        nick.rename("t2", "x", "Renamed there");
        nick.rename("t1", "c", "First writer");
        nick.push().await.expect("shares");
        // ... and on the other a reorder, a new tab, and edits of the closed tab and of `c`.
        let tabs = &mut studio.thread("t1").tabs;
        tabs.swap(1, 3);
        tabs.push(tab("e"));
        studio.rename("t1", "a", "Edited while closed there");
        studio.rename("t1", "b", "Renamed here");
        studio.rename("t1", "c", "Later writer");
        let (sync, local) = (studio.sync.clone(), studio.local.clone());
        studio.push().await.expect("merges and retries");
        assert_eq!(patches(&wire), 4, "one stale patch and its retry");
        assert!(!nick.pull().await);
        assert_eq!(nick.local, studio.local);
        assert_eq!(nick.ids("t1"), ["d", "c", "b", "e"]);
        let titles = |mac: &mut Mac| -> Vec<Option<String>> {
            let tabs = mac.thread("t1").tabs.clone();
            tabs.into_iter().map(|t| t.title.map(Into::into)).collect()
        };
        let expected = ["d", "Later writer", "Renamed here", "e"].map(|t| Some(t.to_owned()));
        assert_eq!(titles(&mut nick), expected);
        let renamed = nick.thread("t2").tabs[0].title.clone();
        assert_eq!(renamed, Title::new("Renamed there"));

        // The answer was lost: the same push from the same old state sends nothing new.
        let mut replayed = Mac::new(&wire, local).await;
        replayed.sync = sync;
        replayed.push().await.expect("already shared");
        assert_eq!(patches(&wire), 4);
        assert_eq!(replayed.local, studio.local);

        // Every attempt is stale: the change stays pending and the next push shares it.
        nick.close("t1", "d");
        let before = (nick.sync.clone(), nick.local.clone());
        wire.0.lock().expect("hub").busy = 3;
        assert_eq!(nick.push().await, Err(ProfileError::VersionConflict));
        assert_eq!(before, (nick.sync.clone(), nick.local.clone()));
        nick.push().await.expect("shares");
        assert!(!studio.pull().await);
        assert_eq!(studio.ids("t1"), ["c", "b", "e"]);

        // Closing every tab is shared too, and a deleted section closes nothing.
        for id in ["c", "b", "e"] {
            studio.close("t1", id);
        }
        studio.push().await.expect("shares");
        assert!(!nick.pull().await);
        assert!(nick.ids("t1").is_empty());
        wire.0.lock().expect("hub").section = None;
        assert!(!nick.pull().await);
        assert_eq!(nick.ids("t2"), ["x"]);
    }

    /// Two Macs that shared one thread, and changed it apart before either heard of the other.
    async fn apart(
        tabs: &[&str],
        here: impl FnOnce(&mut ThreadTabs),
        there: impl FnOnce(&mut ThreadTabs),
    ) -> [ThreadTabs; 2] {
        let wire = wire();
        let mut nick = Mac::new(&wire, vec![thread("t1", tabs)]).await;
        nick.push().await.expect("shares");
        let mut studio = Mac::new(&wire, Vec::new()).await;
        studio.pull().await;
        here(nick.thread("t1"));
        there(studio.thread("t1"));
        let (sync, local) = (studio.sync.clone(), studio.local.clone());
        nick.push().await.expect("shares");
        studio.push().await.expect("merges and retries");
        assert!(!nick.pull().await && !studio.pull().await);
        let sent = patches(&wire);
        let mut replayed = Mac::new(&wire, local).await;
        replayed.sync = sync;
        for mac in [&mut nick, &mut studio, &mut replayed] {
            mac.push().await.expect("nothing to share");
        }
        assert_eq!(patches(&wire), sent, "everyone has converged");
        assert_eq!(replayed.local, studio.local);
        [nick, studio].map(|mut mac| mac.thread("t1").clone())
    }

    #[tokio::test]
    async fn thread_tabs_merge_independent_moves_and_settle_contradicting_ones() {
        let ids = |thread: &ThreadTabs| -> String {
            thread.tabs.iter().map(|tab| tab.id.as_str()).collect()
        };
        // Each Mac swaps its own pair, and one selects another tab.
        let [nick, studio] = apart(
            &["a", "b", "c", "d"],
            |here| here.tabs.swap(0, 1),
            |there| {
                there.tabs.swap(2, 3);
                there.selected = TabId::new("c");
            },
        )
        .await;
        assert_eq!(ids(&nick), "badc");
        assert_eq!(nick.selected, TabId::new("c"));
        assert_eq!(nick, studio);
        // Both move `b`, to opposite ends: the order shared first stands. `e` still moves.
        let [nick, studio] = apart(
            &["a", "b", "c", "d", "e"],
            |here| here.tabs.swap(0, 1),
            |there| {
                let b = there.tabs.remove(1);
                there.tabs.insert(2, b);
                there.tabs.swap(3, 4);
            },
        )
        .await;
        assert_eq!(ids(&nick), "baced");
        assert_eq!(nick, studio);
    }

    #[tokio::test]
    async fn thread_tabs_select_the_tab_a_last_close_leaves() {
        let [nick, studio] = apart(
            &["a"],
            |here| {
                here.tabs.clear();
                here.selected = None;
            },
            |there| there.tabs.push(tab("b")),
        )
        .await;
        assert_eq!(nick, studio);
        assert_eq!((nick.tabs.len(), nick.selected), (1, TabId::new("b")));
        let [nick, studio] = apart(
            &["a"],
            |here| {
                here.tabs.clear();
                here.selected = None;
            },
            |_| {},
        )
        .await;
        assert_eq!(nick, studio);
        assert_eq!((nick.tabs.len(), nick.selected), (0, None));
    }

    #[tokio::test]
    async fn thread_tabs_first_join_is_a_union() {
        let wire = wire();
        let mut nick = Mac::new(&wire, vec![thread("t1", &["files", "n1", "n2"])]).await;
        let mut studio = Mac::new(&wire, vec![thread("t1", &["s1", "files", "s2"])]).await;
        studio.rename("t1", "files", "Studio's title");
        nick.push().await.expect("shares");
        // Studio read the profile before nick wrote it, so its first patch is stale.
        studio.push().await.expect("merges and retries");
        assert_eq!(patches(&wire), 3);
        assert_eq!(studio.ids("t1"), ["s1", "files", "s2", "n1", "n2"]);
        assert!(!nick.pull().await);
        assert_eq!(nick.local, studio.local);
        let files = &nick.thread("t1").tabs[1];
        assert_eq!(files.title, Title::new("files"), "the shared one stands");
        assert!(!studio.pull().await && nick.push().await.is_ok());
        assert_eq!(patches(&wire), 3);

        // A Mac that dropped a thread, and one whose thread was closed before it joined.
        let kept = std::mem::take(&mut nick.sync).restored(&[]);
        assert_eq!(kept, ThreadTabsSync::default());
        nick.local = vec![thread("t1", &["n3"])];
        assert!(nick.pull().await);
        assert_eq!(nick.ids("t1").len(), 6);
    }

    #[tokio::test]
    async fn thread_tabs_at_capacity_keeps_syncing() {
        let wire = wire();
        let ids: Vec<String> = (0..60).map(|n| format!("tab-{n}")).collect();
        let ids: Vec<&str> = ids.iter().map(String::as_str).collect();
        let many: Vec<ThreadTabs> = (100..170).map(|n| thread(&n.to_string(), &ids)).collect();
        let mut nick = Mac::new(&wire, many.clone()).await;
        nick.push().await.expect("shares what fits");
        let shared = |wire: &Wire| -> Vec<String> {
            let section = wire.0.lock().expect("hub").section.clone();
            let section = ThreadTabsSection::decode(&section.expect("a section")).expect("valid");
            let threads = section.threads.into_iter();
            threads.map(|t| t.thread_id.into()).collect()
        };
        let full = shared(&wire);
        assert!(full.len() < many.len());
        // Threads that changed together are ordered by id, so the last ones were left out.
        assert!(full.iter().zip(100..).all(|(id, n)| *id == n.to_string()));
        let mut studio = Mac::new(&wire, Vec::new()).await;
        studio.pull().await;
        assert_eq!(studio.local.len(), full.len());

        // Another thread changes: it goes first and the least recently changed one leaves.
        studio.local.push(thread("new", &ids));
        studio.push().await.expect("shares");
        let mut expected = vec!["new".to_owned()];
        expected.extend_from_slice(&full[..full.len() - 1]);
        assert_eq!(shared(&wire), expected);
        let evicted = full.last().expect("one was evicted").clone();

        // Every Mac keeps the evicted tabs, and no one shares them again on their own.
        let sent = patches(&wire);
        for _ in 0..2 {
            assert!(!nick.pull().await && !studio.pull().await);
            nick.push().await.expect("nothing to share");
            studio.push().await.expect("nothing to share");
        }
        assert_eq!(patches(&wire), sent);
        assert_eq!(nick.local.len(), many.len() + 1);
        assert_eq!(studio.ids(&evicted).len(), 60);

        // A thread too large to share waits, while the others go on.
        let extra: Vec<String> = (0..=MAX_TABS).map(|n| format!("big-{n}")).collect();
        let extra: Vec<&str> = extra.iter().map(String::as_str).collect();
        studio.local.push(thread("big", &extra));
        studio.rename("new", "tab-0", "Still syncing");
        studio.push().await.expect("shares the other thread");
        studio.push().await.expect("nothing to share");
        assert_eq!(patches(&wire), sent + 1);
        assert_eq!(studio.ids("big").len(), MAX_TABS + 1);
        assert!(!nick.pull().await);
        assert_eq!(
            nick.thread("new").tabs[0].title,
            Title::new("Still syncing")
        );

        // A change to an evicted thread shares it again, its closes included.
        studio.close(&evicted, "tab-1");
        studio.push().await.expect("shares");
        assert_eq!(shared(&wire)[0], evicted);
        assert!(!nick.pull().await);
        assert_eq!(nick.ids(&evicted).len(), 59);

        // A Mac that never saw an evicted thread shares its own tabs of it: nothing closes.
        let last = shared(&wire).last().expect("a thread").clone();
        studio.rename(&evicted, "tab-2", "Newer");
        studio.local.push(thread("another", &ids));
        studio.push().await.expect("shares");
        assert!(!shared(&wire).contains(&last));
        let mut third = Mac::new(&wire, vec![thread(&last, &["third"])]).await;
        third.push().await.expect("shares");
        assert!(nick.pull().await, "the union is news to the profile");
        assert_eq!(nick.ids(&last).len(), 61);
        // A close made before that union is shared is recorded, so no Mac that still has the tab
        // brings it back.
        assert_eq!(studio.ids(&last).len(), 60);
        nick.close(&last, "tab-5");
        assert!(nick.pull().await);
        nick.push().await.expect("shares");
        let section = wire.0.lock().expect("hub").section.clone();
        let section = ThreadTabsSection::decode(&section.expect("a section")).expect("valid");
        assert_eq!(section.threads[0].closed, TabId::new("tab-5").as_slice());
        let sent = patches(&wire);
        for mac in [&mut studio, &mut third, &mut nick] {
            assert!(!mac.pull().await);
            mac.push().await.expect("nothing to share");
        }
        assert_eq!(patches(&wire), sent);
        let expected = nick.thread(&last).clone();
        assert_eq!(expected.tabs.len(), 60);
        assert!(!nick.ids(&last).contains(&"tab-5".to_owned()));
        assert_eq!(studio.thread(&last), &expected);
        assert_eq!(third.thread(&last), &expected);
    }

    /// A file's tab, which has one id on every device, at `line`.
    fn file(line: u32) -> Tab {
        Tab {
            id: TabId::new("file:notes").expect("an id"),
            kind: TabKind::File,
            title: None,
            destination: Destination::file("notes.md", Some(line)),
        }
    }

    /// The Hub takes a push and its answer is lost. What this Mac changes before it hears again is
    /// still its own change: a close, another page. Another Mac's writes meanwhile change nothing
    /// about that, and its own tabs stay.
    #[tokio::test]
    async fn thread_tabs_survive_a_lost_answer() {
        for restart in [false, true] {
            let wire = wire();
            let mut nick = Mac::new(&wire, vec![thread("t1", &["a"])]).await;
            nick.push().await.expect("shares");
            nick.thread("t1")
                .tabs
                .extend([tab("b"), tab("c"), file(10)]);
            nick.thread("t1").selected = TabId::new("b");
            nick.sync = nick.sync.sending(&nick.local, &nick.read);
            let before = (nick.sync.clone(), nick.local.clone(), nick.read.clone());
            nick.push().await.expect("the Hub takes it");
            assert!(nick.sync.sent.is_empty(), "an answer settles it");
            // As if the answer never came.
            (nick.sync, nick.local, nick.read) = before;
            nick.close("t1", "b");
            nick.close("t1", "file:notes");
            let moved = Destination::url("https://later.test/");
            nick.thread("t1").tabs[1].destination = moved.clone();
            // It tries again meanwhile, and that never arrives.
            nick.sync = nick.sync.sending(&nick.local, &nick.read);
            if restart {
                let saved = serde_json::to_string(&nick.sync).expect("json");
                let saved: ThreadTabsSync = serde_json::from_str(&saved).expect("reads back");
                nick.sync = saved.restored(&nick.local);
            }
            let mut studio = Mac::new(&wire, Vec::new()).await;
            studio.pull().await;
            studio.thread("t1").tabs.push(tab("theirs"));
            studio.push().await.expect("shares");
            studio.thread("t1").tabs[3].destination = file(80).destination;
            studio.push().await.expect("shares");

            assert!(nick.pull().await);
            nick.sync = nick.sync.sending(&nick.local, &nick.read);
            nick.push().await.expect("shares");
            let sent = patches(&wire);
            for _ in 0..2 {
                assert!(!studio.pull().await && !nick.pull().await);
            }
            assert_eq!(patches(&wire), sent);
            assert_eq!(nick.ids("t1"), ["a", "c", "theirs"]);
            assert_eq!(nick.thread("t1").tabs[1].destination, moved);
            assert_eq!(nick.local, studio.local);
            let section = wire.0.lock().expect("hub").section.clone();
            let section = ThreadTabsSection::decode(&section.expect("a section")).expect("valid");
            let closed = &section.threads[0].closed;
            let marks = closed.iter().filter(|id| id.as_str().starts_with("push:"));
            assert_eq!(marks.count(), 1, "a device leaves one mark: {closed:?}");
        }
    }

    /// A push fails before it reaches the Hub. The tab it opened closes here again, and another Mac
    /// opens the same file at another line: that is its own tab, and stays.
    #[tokio::test]
    async fn thread_tabs_a_push_that_never_arrived_closes_nothing() {
        for restart in [false, true] {
            let wire = wire();
            let mut nick = Mac::new(&wire, vec![thread("t1", &["a"])]).await;
            nick.push().await.expect("shares");
            let mut studio = Mac::new(&wire, Vec::new()).await;
            studio.pull().await;
            nick.thread("t1").tabs.push(file(10));
            for _ in 0..3 {
                nick.sync = nick.sync.sending(&nick.local, &nick.read);
            }
            nick.close("t1", "file:notes");
            nick.sync = nick.sync.sending(&nick.local, &nick.read);
            if restart {
                nick.sync = nick.sync.clone().restored(&nick.local);
            }
            studio.thread("t1").tabs.push(file(80));
            studio.sync = studio.sync.sending(&studio.local, &studio.read);
            studio.push().await.expect("shares");
            for _ in 0..3 {
                assert!(!nick.pull().await && !studio.pull().await);
            }
            assert_eq!(nick.ids("t1"), ["a", "file:notes"]);
            assert_eq!(nick.thread("t1").tabs[1], file(80));
            assert_eq!(nick.local, studio.local);
            // It is shared now: closing it here closes it everywhere.
            nick.close("t1", "file:notes");
            nick.push().await.expect("shares");
            assert!(!studio.pull().await);
            assert_eq!(studio.ids("t1"), ["a"]);
        }
    }

    /// An older app keeps writing its Pull requests tab. This one reads it as Mission Control's, with
    /// nothing to push for that alone, also from its own state of before the upgrade. A change to that
    /// thread closes the retired tab for every app; no other thread is rewritten.
    #[tokio::test]
    async fn legacy_pr_tab_restore_from_the_profile() {
        let wire = wire();
        let pulls = || Tab {
            id: TabId::new("pull-requests").expect("an id"),
            kind: TabKind::PullRequests,
            title: None,
            destination: Destination::pull_request("github.com", "acme/app", 7),
        };
        let mut older = Vec::new();
        for id in ["t1", "t2"] {
            let mut thread = thread(id, &["a"]);
            thread.tabs.push(pulls());
            thread.selected = Some(pulls().id);
            older.push(thread);
        }
        let mut nick = Mac::new(&wire, older).await;
        nick.push().await.expect("an older app shares");
        let there = Destination::route("/#/pull-requests/github.com/acme/app/7");

        // One Mac joins, and one restarts into this version with what the older one saved.
        let mut upgraded = Mac::new(&wire, nick.local.clone()).await;
        upgraded.sync = nick.sync.clone();
        upgraded.sync.translate_retired_tabs();
        for thread in &mut upgraded.local {
            translate_retired_tabs(thread);
            thread.closed.clear();
        }
        let joined = Mac::new(&wire, Vec::new()).await;
        for mut mac in [joined, upgraded] {
            for _ in 0..2 {
                assert!(!mac.pull().await, "reading alone writes nothing");
                for id in ["t1", "t2"] {
                    assert_eq!(mac.ids(id), ["a", "addon:orbit"]);
                    let thread = mac.thread(id);
                    assert_eq!(thread.tabs[1].destination, there);
                    assert_eq!(thread.selected, TabId::new("addon:orbit"));
                }
            }
        }
        assert_eq!(patches(&wire), 1);

        let mut studio = Mac::new(&wire, Vec::new()).await;
        studio.pull().await;
        studio.rename("t1", "a", "Changed here");
        studio.push().await.expect("shares");
        let stored = |thread: usize| {
            let section = wire.0.lock().expect("hub").section.clone().expect("stored");
            let thread = section["threads"][thread].clone();
            serde_json::from_value::<ThreadTabs>(thread).expect("a thread")
        };
        assert!(stored(0).closed.contains(&pulls().id));
        assert_eq!(stored(1).tabs[1], pulls(), "nothing changed in it");

        // The older app, which merges what is stored as it is, takes the close.
        let theirs = nick.thread("t1").clone();
        let theirs = merge_thread_tabs(Some(&theirs), &theirs, Some(&stored(0)));
        let ids: Vec<_> = theirs.tabs.iter().map(|tab| tab.id.as_str()).collect();
        assert_eq!(ids, ["a", "addon:orbit"]);

        // Closing the tab here brings nothing back.
        studio.close("t1", "addon:orbit");
        studio.push().await.expect("shares");
        for _ in 0..2 {
            assert!(!studio.pull().await);
            assert_eq!(studio.ids("t1"), ["a"]);
        }
    }

    /// The opposite direction: the older app closes the tab this one reads as Mission Control's. It
    /// goes here and is not pushed back, also from the state an app restarts with. Mission Control's
    /// own tab next to it, and tabs opened here since, stay.
    #[tokio::test]
    async fn legacy_pr_tab_restore_takes_an_older_apps_close() {
        let mission_control = |route: &str| Tab {
            id: TabId::new("addon:orbit").expect("an id"),
            kind: TabKind::Addon("orbit".to_owned()),
            title: None,
            destination: Destination::route(route),
        };
        for with_task in [false, true] {
            let wire = wire();
            let mut older = thread("t1", &["a"]);
            if with_task {
                older.tabs.push(mission_control("/#/tasks/42"));
            }
            let mut with_pull = older.clone();
            with_pull.tabs.push(Tab {
                id: TabId::new("pull-requests").expect("an id"),
                kind: TabKind::PullRequests,
                title: None,
                destination: Destination::pull_request("github.com", "acme/app", 7),
            });
            Mac::new(&wire, vec![with_pull])
                .await
                .push()
                .await
                .expect("an older app shares");
            let mut studio = Mac::new(&wire, Vec::new()).await;
            assert!(!studio.pull().await);
            assert_eq!(studio.ids("t1"), ["a", "addon:orbit"]);
            let saved = serde_json::to_string(&studio.sync).expect("json");
            let mut restarted = Mac::new(&wire, studio.local.clone()).await;
            restarted.sync = serde_json::from_str(&saved).expect("json");
            restarted.sync.translate_retired_tabs();
            restarted.thread("t1").tabs.push(tab("opened-here"));

            older.closed = vec![TabId::new("pull-requests").expect("an id")];
            {
                let mut hub = wire.0.lock().expect("hub");
                let section = ThreadTabsSection::new(vec![older.clone()]);
                hub.section = Some(serde_json::to_value(section).expect("json"));
                hub.version += 1;
            }
            let stays: &[&str] = if with_task {
                &["a", "addon:orbit"]
            } else {
                &["a"]
            };
            for _ in 0..2 {
                assert!(!studio.pull().await, "nothing to push back");
                assert_eq!(studio.ids("t1"), stays);
            }
            assert!(restarted.pull().await, "only what was opened here");
            assert_eq!(
                restarted.ids("t1").last().map(String::as_str),
                Some("opened-here")
            );
            assert_eq!(restarted.ids("t1").len(), stays.len() + 1);
            restarted.push().await.expect("shares");
            studio.pull().await;
            assert_eq!(studio.ids("t1").len(), stays.len() + 1);
            if with_task {
                let tasks = Destination::route("/#/tasks/42");
                assert_eq!(studio.thread("t1").tabs[1].destination, tasks);
                continue;
            }
            // Opened again here, it is a new tab, whatever was closed before.
            let new = mission_control("/#/tasks/1");
            studio.thread("t1").tabs.push(new.clone());
            studio.push().await.expect("shares");
            for _ in 0..2 {
                assert!(!studio.pull().await);
                assert_eq!(studio.thread("t1").tabs.last(), Some(&new));
            }
        }
    }

    #[tokio::test]
    async fn a_section_this_build_cannot_read_is_left_alone() {
        let wire = wire();
        let mut nick = Mac::new(&wire, vec![thread("t1", &["a"])]).await;
        for (section, error) in [
            (
                json!({"schema": 2, "later": true}),
                ProfileError::Unsupported,
            ),
            (
                json!({"schema": 1, "threads": [{"token": "synthetic-marker"}]}),
                invalid(SECTION),
            ),
            (
                json!({"schema": 1, "threads": [
                    {"environmentId": "env", "threadId": "token=synthetic-marker", "tabs": []}
                ]}),
                invalid(SECTION),
            ),
        ] {
            wire.0.lock().expect("hub").section = Some(section.clone());
            nick.read = nick.client.settings(7).await.expect("settings");
            let refused = nick.push().await.expect_err("not merged");
            assert!(!refused.to_string().contains("synthetic-marker"));
            assert_eq!(refused, error);
            assert_eq!(wire.0.lock().expect("hub").section, Some(section));
        }
        assert_eq!((patches(&wire), nick.ids("t1").len()), (0, 1));
    }

    /// Orbit answers exactly this fixture (`conn_profile_answers_match_the_shared_contract_fixture`).
    #[test]
    fn thread_tabs_decode_and_encode_the_shared_contract() {
        let contract: Value =
            serde_json::from_str(include_str!("../../../../../contracts/conn-profiles.json"))
                .expect("the fixture");
        let case = &contract["thread_tabs_patch"];
        let answer = serde_json::value::to_raw_value(&case["answer"]["data"]).expect("json");
        let settings = crate::profile::decode_settings(&answer, "settings").expect("settings");
        let sync = ThreadTabsSync::default();
        let merge = sync.merge(&[], &settings).expect("the section");
        assert!(!merge.needs_push());

        // As the wire has them: reading translates the kind only older apps still share.
        let shared = read_section(&settings).expect("the section");
        let mut empty = settings;
        empty.document.remove(SECTION);
        let merge = sync.merge(&shared, &empty).expect("a first join");
        let section = merge.section(&empty).expect("valid").expect("changes");
        let sent = &case["request"]["sections"][SECTION]["value"];
        assert_eq!(&Value::Object(section), sent);
    }
}
