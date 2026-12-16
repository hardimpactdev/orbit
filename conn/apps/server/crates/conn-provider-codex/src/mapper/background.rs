//! Background commands the agent waits on (`awaitBackgroundTasks`, `conn_background_wait`).
//!
//! Codex publishes no background roster. A command that outlives its root turn is a running
//! `command_execution` row, and its end wakes the agent ([`Mapper::settled_command_completed`]).
//! Only the commands the agent marked awaited go on the provider thread's
//! `pendingBackgroundTasks`, as `{kind: "command", awaited: true}`, so the thread's settled work
//! waits for them as it waits for Claude's. An unmarked command (a dev server) holds nothing.
//!
//! The list is published after every change, from the root thread row the mapper keeps
//! ([`Mapper::remember_root_thread`]). A command leaves it only after the frame that ended it
//! asked for its wake (`continuation.requested` comes first in the same batch), so the engine
//! queues the wake run before it sees the command gone.

use serde_json::{Value, json};

use super::{DRIVER, Env, Mapper, Out, RunningCommand, Turn, push_event};
use conn_provider_support::ids;

/// The pending task an awaited command shows as. The agent knows a Codex background command
/// by its process id (`session ID` in Codex's tool output); a command without one by its item.
fn awaited_task(turn: &Turn, command: &RunningCommand) -> Value {
    let task_id = command.process_id.as_deref().unwrap_or(&command.id);
    let mut task = json!({
        "taskId": task_id,
        "kind": "command",
        "nativeItemId": command.id,
        "itemId": ids::turn_item_from_item(DRIVER, &command.id),
        "sourceThreadId": turn.thread_id,
        "awaited": true,
    });
    if !command.command.trim().is_empty() {
        task["description"] = json!(command.command);
        task["command"] = json!(command.command);
    }
    task
}

impl<E: Env> Mapper<E> {
    /// The running commands of the root turns on `native`: completed turns kept for them
    /// (oldest first), then the turn that runs.
    fn root_commands<'a>(
        &'a self,
        native: &'a str,
    ) -> impl Iterator<Item = (&'a Turn, &'a RunningCommand)> + 'a {
        self.settled
            .iter()
            .map(|settled| &settled.turn)
            .chain(self.turns.values())
            .filter(move |turn| turn.subagent.is_none() && turn.native_thread_id == native)
            .flat_map(|turn| turn.running_commands.iter().map(move |c| (turn, c)))
    }

    /// `awaitBackgroundTasks` on the native thread `native`: marks (or unmarks) the running
    /// commands the ids name, by process id or item id, while their turn runs or after it
    /// completed. Returns the given ids that matched, once each, in the order given. Publish
    /// the change with [`Self::publish_background`].
    pub fn await_background_tasks(
        &mut self,
        native: &str,
        task_ids: &[String],
        awaited: bool,
    ) -> Vec<String> {
        let mut matched: Vec<String> = Vec::new();
        let mut items: Vec<String> = Vec::new();
        for id in task_ids {
            if matched.contains(id) {
                continue;
            }
            let found: Vec<String> = self
                .root_commands(native)
                .filter(|(_, c)| c.id == *id || c.process_id.as_deref() == Some(id.as_str()))
                .map(|(_, c)| c.id.clone())
                .collect();
            if !found.is_empty() {
                matched.push(id.clone());
                items.extend(found);
            }
        }
        for item in items {
            if awaited {
                self.awaited.insert(item);
            } else {
                self.awaited.remove(&item);
            }
        }
        matched
    }

    /// Shows each root thread's awaited running commands on its provider thread
    /// (`provider_thread.updated`) when they differ from the list it shows. Marks of commands
    /// that no longer run are dropped.
    pub fn publish_background(&mut self, out: &mut Vec<Out>) {
        // Every frame comes here: with nothing marked and nothing shown, nothing changes.
        if self.awaited.is_empty()
            && self.root_threads_mut().all(|(_, thread)| {
                thread["pendingBackgroundTasks"]
                    .as_array()
                    .is_none_or(Vec::is_empty)
            })
        {
            return;
        }
        let running: Vec<String> = self
            .settled
            .iter()
            .map(|settled| &settled.turn)
            .chain(self.turns.values())
            .flat_map(|turn| turn.running_commands.iter().map(|c| c.id.clone()))
            .collect();
        self.awaited.retain(|id| running.contains(id));
        let lists: Vec<(String, Vec<Value>)> = self
            .root_threads_mut()
            .map(|(native, _)| native.clone())
            .collect::<Vec<_>>()
            .into_iter()
            .map(|native| {
                let tasks = self
                    .root_commands(&native)
                    .filter(|(_, c)| self.awaited.contains(&c.id))
                    .map(|(turn, c)| awaited_task(turn, c))
                    .collect();
                (native, tasks)
            })
            .collect();
        let now = self.env.now();
        for (native, tasks) in lists {
            let Some((_, thread)) = self.root_threads_mut().find(|(n, _)| **n == native) else {
                continue;
            };
            let shown = thread["pendingBackgroundTasks"]
                .as_array()
                .map(Vec::as_slice)
                .unwrap_or_default();
            if shown == tasks.as_slice() {
                continue;
            }
            thread["pendingBackgroundTasks"] = json!(tasks);
            thread["updatedAt"] = json!(now);
            let thread = thread.clone();
            push_event(
                out,
                json!({"type": "provider_thread.updated", "providerThread": thread}),
            );
        }
    }
}
