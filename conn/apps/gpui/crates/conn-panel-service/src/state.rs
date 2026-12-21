//! The service's session table and shell fencing, free of I/O so its rules are tested with
//! made-up instants.
//!
//! - **Generations.** Every shell connection gets the next [`ShellGeneration`]. Only the active
//!   generation's commands, writer failures and disconnects count; anything tagged with an older
//!   one is dropped, so a superseded shell's late messages cannot touch the sessions.
//! - **Non-extending expiry.** When the active shell disconnects or is superseded, every session
//!   gets `detached_since = now` unless it already has one: repeated supersession never moves the
//!   time forward. Only `AttachSession` clears it. A session detached for the disconnect grace
//!   is evicted, whether or not a shell is connected now.
//! - **Idle exit.** With no session at all for the idle timeout, the service exits.

use conn_panel_service_proto::{BridgeSessionId, SessionSnapshot};
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

/// One shell connection's place in the order of connections.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ShellGeneration(pub u64);

/// A session and whatever serves it.
#[derive(Debug)]
pub struct SessionEntry<S> {
    /// What the shell sees.
    pub snapshot: SessionSnapshot,
    /// Since when no shell holds it; `None` while the active shell does.
    pub detached_since: Option<Instant>,
    /// What serves it (the HTTP bridge).
    pub server: S,
}

/// The session table and the shell fence.
#[derive(Debug)]
pub struct ServiceState<S> {
    active: Option<ShellGeneration>,
    last_generation: u64,
    next_session: u64,
    sessions: BTreeMap<BridgeSessionId, SessionEntry<S>>,
    idle_since: Option<Instant>,
    disconnect_grace: Option<Duration>,
    idle_exit: Option<Duration>,
}

impl<S> ServiceState<S> {
    /// An empty table at `now`; `None` turns a timer off.
    #[must_use]
    pub fn new(
        disconnect_grace: Option<Duration>,
        idle_exit: Option<Duration>,
        now: Instant,
    ) -> Self {
        Self {
            active: None,
            last_generation: 0,
            next_session: 1,
            sessions: BTreeMap::new(),
            idle_since: Some(now),
            disconnect_grace,
            idle_exit,
        }
    }

    /// The active shell, if one is connected.
    #[must_use]
    pub fn active(&self) -> Option<ShellGeneration> {
        self.active
    }

    /// Whether `generation` is the active shell's.
    #[must_use]
    pub fn is_active(&self, generation: ShellGeneration) -> bool {
        self.active == Some(generation)
    }

    /// A new shell connected: it gets the next generation and supersedes the active one, whose
    /// sessions become detached. Returns the new generation and the superseded one.
    pub fn connect_shell(&mut self, now: Instant) -> (ShellGeneration, Option<ShellGeneration>) {
        let superseded = self.active.take();
        if superseded.is_some() {
            self.detach_all(now);
        }
        self.last_generation += 1;
        let generation = ShellGeneration(self.last_generation);
        self.active = Some(generation);
        (generation, superseded)
    }

    /// The shell of `generation` is gone (its reader ended, its writer failed or stalled).
    /// Returns `false`, changing nothing, when it is not the active one.
    pub fn shell_lost(&mut self, generation: ShellGeneration, now: Instant) -> bool {
        if !self.is_active(generation) {
            return false;
        }
        self.active = None;
        self.detach_all(now);
        true
    }

    fn detach_all(&mut self, now: Instant) {
        for entry in self.sessions.values_mut() {
            entry.detached_since.get_or_insert(now);
        }
    }

    /// The id the next session gets.
    pub fn next_session_id(&mut self) -> BridgeSessionId {
        let id = BridgeSessionId(self.next_session);
        self.next_session += 1;
        id
    }

    /// Adds a session the active shell created; it starts attached.
    pub fn insert(&mut self, snapshot: SessionSnapshot, server: S) {
        self.idle_since = None;
        self.sessions.insert(
            snapshot.session_id,
            SessionEntry {
                snapshot,
                detached_since: None,
                server,
            },
        );
    }

    /// The session `id`, if it exists.
    #[must_use]
    pub fn get(&self, id: BridgeSessionId) -> Option<&SessionEntry<S>> {
        self.sessions.get(&id)
    }

    /// The session `id`, for an update.
    pub fn get_mut(&mut self, id: BridgeSessionId) -> Option<&mut SessionEntry<S>> {
        self.sessions.get_mut(&id)
    }

    /// The active shell takes `id` over: its disconnect grace stops.
    pub fn attach(&mut self, id: BridgeSessionId) -> Option<&SessionSnapshot> {
        let entry = self.sessions.get_mut(&id)?;
        entry.detached_since = None;
        Some(&entry.snapshot)
    }

    /// Removes the session `id`.
    pub fn remove(&mut self, id: BridgeSessionId, now: Instant) -> Option<SessionEntry<S>> {
        let entry = self.sessions.remove(&id);
        if self.sessions.is_empty() {
            self.idle_since.get_or_insert(now);
        }
        entry
    }

    /// Removes and returns every session detached for the disconnect grace by `now`.
    pub fn expire(&mut self, now: Instant) -> Vec<SessionEntry<S>> {
        let Some(grace) = self.disconnect_grace else {
            return Vec::new();
        };
        let due: Vec<BridgeSessionId> = self
            .sessions
            .iter()
            .filter(|(_, entry)| {
                entry
                    .detached_since
                    .is_some_and(|since| now.saturating_duration_since(since) >= grace)
            })
            .map(|(id, _)| *id)
            .collect();
        due.into_iter()
            .filter_map(|id| self.remove(id, now))
            .collect()
    }

    /// Whether the service has had no session for the idle timeout by `now`.
    pub fn idle_exit_due(&mut self, now: Instant) -> bool {
        if !self.sessions.is_empty() {
            self.idle_since = None;
            return false;
        }
        let since = *self.idle_since.get_or_insert(now);
        self.idle_exit
            .is_some_and(|idle| now.saturating_duration_since(since) >= idle)
    }

    /// Every session, for an update of each.
    pub fn iter_mut(&mut self) -> impl Iterator<Item = &mut SessionEntry<S>> {
        self.sessions.values_mut()
    }

    /// How many sessions there are.
    #[must_use]
    pub fn len(&self) -> usize {
        self.sessions.len()
    }

    /// Whether there is none.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.sessions.is_empty()
    }

    /// Removes every session, for the exit.
    pub fn drain(&mut self) -> Vec<SessionEntry<S>> {
        std::mem::take(&mut self.sessions).into_values().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use conn_panel_service_proto::{SessionCapabilities, SessionConfig};

    const GRACE: Duration = Duration::from_secs(20);

    fn snapshot(id: BridgeSessionId) -> SessionSnapshot {
        SessionSnapshot {
            session_id: id,
            port: 1,
            bearer_token: "t".into(),
            config: SessionConfig {
                panel_id: "p".into(),
                registration_id: None,
                is_remote: false,
                mounted_origin: None,
                static_root: None,
                entry_rel_path: None,
                capabilities: SessionCapabilities::default(),
                context_key: None,
                upstream_key: None,
                upstream_connected: false,
                orbit_tasks_status: Default::default(),
                observe_api_responses: false,
                requests_store_trusted: false,
                requests_store_root: None,
                requests_origin: None,
                requests_scope: None,
                mcp_store_path: None,
                mcp_context: None,
                mcp_editor_visible: false,
                nodes_route: None,
                owner_panel_key: None,
                host_compat_fingerprint: None,
                cef_page_id: None,
                cef_document_id: None,
                cef_nav_seq: None,
                cef_host_incarnation: None,
                webmcp_console_prefix: None,
                webmcp_invocation_key: None,
            },
        }
    }

    fn add(state: &mut ServiceState<()>) -> BridgeSessionId {
        let id = state.next_session_id();
        state.insert(snapshot(id), ());
        id
    }

    #[test]
    fn only_the_active_generation_counts() {
        let t0 = Instant::now();
        let mut state = ServiceState::<()>::new(Some(GRACE), None, t0);
        let (first, none) = state.connect_shell(t0);
        assert_eq!(none, None, "nobody superseded");
        let id = add(&mut state);
        let (second, superseded) = state.connect_shell(t0 + Duration::from_secs(1));
        assert_eq!(superseded, Some(first), "the first is superseded");
        assert!(second > first, "monotonic");
        assert!(!state.is_active(first), "the first is fenced off");
        assert!(state.is_active(second), "the second acts");
        // A late disconnect of the superseded shell changes nothing.
        assert!(
            !state.shell_lost(first, t0 + Duration::from_secs(2)),
            "dropped"
        );
        assert_eq!(state.active(), Some(second), "still the second");
        assert!(
            state.shell_lost(second, t0 + Duration::from_secs(3)),
            "counted"
        );
        assert!(
            !state.shell_lost(second, t0 + Duration::from_secs(4)),
            "only once"
        );
        assert_eq!(
            state.get(id).and_then(|entry| entry.detached_since),
            Some(t0 + Duration::from_secs(1)),
            "detached at the supersession, not moved by the later loss"
        );
    }

    #[test]
    fn repeated_supersession_never_extends_the_grace() {
        let t0 = Instant::now();
        let at = |secs: u64| t0 + Duration::from_secs(secs);
        let mut state = ServiceState::<()>::new(Some(GRACE), None, t0);
        state.connect_shell(t0);
        let id = add(&mut state);
        state.connect_shell(at(5));
        state.connect_shell(at(10));
        state.connect_shell(at(15));
        let (last, _) = state.connect_shell(at(19));
        assert_eq!(
            state.get(id).and_then(|entry| entry.detached_since),
            Some(at(5)),
            "the first detach stands"
        );
        assert!(state.expire(at(24)).is_empty(), "not yet");
        let gone = state.expire(at(25));
        assert_eq!(gone.len(), 1, "expired 20 s after the first detach");
        assert!(state.is_active(last), "while a shell is connected");
        assert!(state.is_empty(), "gone");
    }

    #[test]
    fn attaching_stops_the_grace_and_unattached_sessions_expire_beside_it() {
        let t0 = Instant::now();
        let at = |secs: u64| t0 + Duration::from_secs(secs);
        let mut state = ServiceState::<()>::new(Some(GRACE), None, t0);
        state.connect_shell(t0);
        let kept = add(&mut state);
        let dropped = add(&mut state);
        state.connect_shell(at(1));
        assert!(state.attach(kept).is_some(), "attached");
        let gone = state.expire(at(21));
        assert_eq!(gone.len(), 1, "one expired");
        assert_eq!(gone[0].snapshot.session_id, dropped, "the unattached one");
        assert!(state.get(kept).is_some(), "the attached one stays");
        assert!(state.attach(dropped).is_none(), "too late to attach");
        // No grace: nothing expires.
        let mut forever = ServiceState::<()>::new(None, None, t0);
        forever.connect_shell(t0);
        add(&mut forever);
        forever.connect_shell(at(1));
        assert!(forever.expire(at(10_000)).is_empty(), "never");
    }

    #[test]
    fn the_idle_timer_runs_only_without_sessions() {
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let mut state = ServiceState::<()>::new(None, Some(Duration::from_millis(100)), t0);
        assert!(!state.idle_exit_due(at(50)), "not yet");
        state.connect_shell(at(60));
        let id = add(&mut state);
        assert!(!state.idle_exit_due(at(500)), "a session holds it");
        state.remove(id, at(600));
        assert!(
            !state.idle_exit_due(at(650)),
            "the timer restarted at the close"
        );
        assert!(state.idle_exit_due(at(700)), "idle long enough");
        let mut never = ServiceState::<()>::new(None, None, t0);
        assert!(!never.idle_exit_due(at(1_000_000)), "off");
    }
}
