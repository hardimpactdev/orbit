//! Thread filings, held by the Orbit Hub
//! (`/api/v1/conn/environments/{environment}/thread-filings`).
//!
//! A filing is an organizational label only: it never changes a thread's physical project,
//! working directory, history, grants or sessions. `conn_thread_organize`'s `file_project` and
//! `unfile_project` write it to the Hub, and `conn_thread_list` and `conn_thread_read` show it
//! as `orbitProject`. Both always use this server's own environment id: a call for a linked
//! environment runs there, so it files under that environment.
//!
//! Nothing here reads or writes a thread's local `orbitProject` metadata. When the Hub does not
//! answer, reads omit `orbitProject` rather than show a stale local value, and writes fail
//! without changing anything here.

use std::collections::HashMap;

use conn_contract::ThreadOrbitTask;
use conn_engine::BoxFuture;
use serde_json::{Value, json};

/// The Project a filing names, as the Hub reads it now (`{ id, slug }`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OrbitProject {
    pub id: i64,
    pub slug: String,
}

impl OrbitProject {
    /// The `orbitProject` value tools answer with.
    pub(crate) fn to_json(&self) -> Value {
        json!({"id": self.id, "slug": self.slug})
    }
}

/// One thread's filing in this environment (`ConnThreadFiling`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ThreadFiling {
    pub thread_id: String,
    pub project: OrbitProject,
}

/// Why a Hub filing call gave no answer to use. It holds no text from the Hub.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FilingError {
    /// The Hub did not answer, answered too much, or failed on its side.
    Unavailable,
    /// The Hub answered 2xx with a body this version cannot read.
    Invalid,
    /// `401` or `403`: this Node lacks access to the environment or the destination Project.
    Denied,
    /// `404`: the Hub knows no environment with this id.
    UnknownEnvironment,
    /// `422`: the Hub refused the input (an unknown Project, a thread id it cannot hold).
    Rejected,
}

/// The Conn thread that owns an Orbit task, as the Hub names it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TaskOwner {
    pub environment_id: String,
    pub thread_id: String,
}

/// An Orbit task as the Hub answers it: its owner and what the owner's `orbitTasks` shows.
#[derive(Clone, Debug, PartialEq)]
pub struct OwnedTask {
    pub owner: Option<TaskOwner>,
    pub task: ThreadOrbitTask,
}

/// Why a Hub task call gave no answer to use. It holds no text from the Hub.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TaskOwnerError {
    /// The Hub did not answer, answered too much, or failed on its side.
    Unavailable,
    /// The Hub answered 2xx with a body this version cannot read.
    Invalid,
    /// `401` or `403`: this Node lacks access to the task's Project.
    Denied,
    /// `404`: the Hub knows no such task.
    UnknownTask,
    /// `409 tasks.owner_locked`: the task ended and keeps its owner.
    Ended,
    /// `409 tasks.owner_busy`: the new owner already runs another task.
    OwnerBusy,
    /// Another `409`, or `422`: the Hub refused the change.
    Rejected,
}

/// The Hub's records about this environment's threads: their filings and the Orbit tasks they
/// own. `conn-server` sends them over HTTP; tests use a fake.
pub trait ThreadFilings: Send + Sync {
    /// `GET .../thread-filings`: every filing in `environment_id`, in one call.
    fn list(&self, environment_id: String)
    -> BoxFuture<'_, Result<Vec<ThreadFiling>, FilingError>>;
    /// `PUT .../thread-filings/{thread}`: files or moves the thread; the Hub's filing after it.
    fn put(
        &self,
        environment_id: String,
        thread_id: String,
        project_id: i64,
    ) -> BoxFuture<'_, Result<ThreadFiling, FilingError>>;
    /// `DELETE .../thread-filings/{thread}`: unfiles the thread; whether a filing was removed.
    fn delete(
        &self,
        environment_id: String,
        thread_id: String,
    ) -> BoxFuture<'_, Result<bool, FilingError>>;
    /// `PATCH /api/v1/tasks/{task}` with `owner`.
    fn set_task_owner(
        &self,
        task_id: i64,
        owner: TaskOwner,
    ) -> BoxFuture<'_, Result<OwnedTask, TaskOwnerError>>;
}

/// The filings of one environment, by thread id, read once per tool call.
#[derive(Debug, Default)]
pub(crate) struct FilingIndex(HashMap<String, Value>);

impl FilingIndex {
    pub(crate) fn new(filings: Vec<ThreadFiling>) -> Self {
        Self(
            filings
                .into_iter()
                .map(|filing| (filing.thread_id, filing.project.to_json()))
                .collect(),
        )
    }

    /// The `orbitProject` of `thread_id`, if it is filed.
    pub(crate) fn project(&self, thread_id: &str) -> Option<&Value> {
        self.0.get(thread_id)
    }
}

/// One `GET` of this environment's filings. `None` when the Hub is not configured or did not
/// answer: callers then omit `orbitProject`, and never fall back to local metadata.
pub(crate) async fn index(config: &crate::McpConfig) -> Option<FilingIndex> {
    let hub = config.thread_filings.as_ref()?;
    match hub.list(config.environment_id.clone()).await {
        Ok(filings) => Some(FilingIndex::new(filings)),
        Err(error) => {
            eprintln!("mcp: thread filings unavailable: {error:?}");
            None
        }
    }
}

#[cfg(test)]
pub(crate) mod fake {
    //! An in-memory Hub for tests: it records every call, and can be set to fail.

    use std::sync::{Arc, Mutex};

    use super::*;

    /// One recorded call: `(method, environment, thread)`.
    pub(crate) type Call = (&'static str, String, Option<String>);

    #[derive(Clone, Default)]
    pub(crate) struct FakeFilings {
        pub(crate) state: Arc<Mutex<FakeState>>,
    }

    #[derive(Default)]
    pub(crate) struct FakeState {
        /// `(environment, thread) -> project`.
        pub(crate) filings: HashMap<(String, String), OrbitProject>,
        /// Projects the Hub knows: id to current slug.
        pub(crate) projects: HashMap<i64, String>,
        pub(crate) calls: Vec<Call>,
        /// Tasks the Hub knows, by id.
        pub(crate) tasks: HashMap<i64, OwnedTask>,
        /// When set, every owner change fails with it.
        pub(crate) owner_failure: Option<TaskOwnerError>,
        /// When set, every call fails with it.
        pub(crate) failure: Option<FilingError>,
    }

    impl FakeFilings {
        pub(crate) fn with_projects(projects: &[(i64, &str)]) -> Self {
            let fake = Self::default();
            fake.state.lock().unwrap().projects = projects
                .iter()
                .map(|(id, slug)| (*id, (*slug).to_owned()))
                .collect();
            fake
        }

        pub(crate) fn fail(&self, failure: Option<FilingError>) {
            self.state.lock().unwrap().failure = failure;
        }

        pub(crate) fn calls(&self) -> Vec<Call> {
            self.state.lock().unwrap().calls.clone()
        }

        pub(crate) fn rename(&self, id: i64, slug: &str) {
            let mut state = self.state.lock().unwrap();
            state.projects.insert(id, slug.to_owned());
            for project in state.filings.values_mut() {
                if project.id == id {
                    project.slug = slug.to_owned();
                }
            }
        }
    }

    impl ThreadFilings for FakeFilings {
        fn list(
            &self,
            environment_id: String,
        ) -> BoxFuture<'_, Result<Vec<ThreadFiling>, FilingError>> {
            Box::pin(async move {
                let mut state = self.state.lock().unwrap();
                state.calls.push(("GET", environment_id.clone(), None));
                if let Some(failure) = state.failure {
                    return Err(failure);
                }
                Ok(state
                    .filings
                    .iter()
                    .filter(|((env, _), _)| *env == environment_id)
                    .map(|((_, thread), project)| ThreadFiling {
                        thread_id: thread.clone(),
                        project: project.clone(),
                    })
                    .collect())
            })
        }

        fn put(
            &self,
            environment_id: String,
            thread_id: String,
            project_id: i64,
        ) -> BoxFuture<'_, Result<ThreadFiling, FilingError>> {
            Box::pin(async move {
                let mut state = self.state.lock().unwrap();
                state
                    .calls
                    .push(("PUT", environment_id.clone(), Some(thread_id.clone())));
                if let Some(failure) = state.failure {
                    return Err(failure);
                }
                let Some(slug) = state.projects.get(&project_id).cloned() else {
                    return Err(FilingError::Rejected);
                };
                let project = OrbitProject {
                    id: project_id,
                    slug,
                };
                state
                    .filings
                    .insert((environment_id, thread_id.clone()), project.clone());
                Ok(ThreadFiling { thread_id, project })
            })
        }

        fn delete(
            &self,
            environment_id: String,
            thread_id: String,
        ) -> BoxFuture<'_, Result<bool, FilingError>> {
            Box::pin(async move {
                let mut state = self.state.lock().unwrap();
                state
                    .calls
                    .push(("DELETE", environment_id.clone(), Some(thread_id.clone())));
                if let Some(failure) = state.failure {
                    return Err(failure);
                }
                Ok(state.filings.remove(&(environment_id, thread_id)).is_some())
            })
        }

        fn set_task_owner(
            &self,
            task_id: i64,
            owner: TaskOwner,
        ) -> BoxFuture<'_, Result<OwnedTask, TaskOwnerError>> {
            let mut state = self.state.lock().unwrap();
            let answer = match (state.owner_failure, state.tasks.get_mut(&task_id)) {
                (Some(failure), _) => Err(failure),
                (None, None) => Err(TaskOwnerError::UnknownTask),
                (None, Some(task)) => {
                    task.owner = Some(owner);
                    Ok(task.clone())
                }
            };
            Box::pin(std::future::ready(answer))
        }
    }
}
