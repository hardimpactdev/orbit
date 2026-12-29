//! Converges Orbit's labelled containers without losing the previous writable layer.

use std::collections::BTreeMap;
use std::time::Duration;

use crate::{Client, ContainerMeta, Failure, Previous, Spec};

/// Runs an operation on the Docker socket from a blocking thread.
///
/// # Errors
/// Returns a Docker client, runtime or operation failure.
pub fn run<T>(
    timeout: Duration,
    action: impl AsyncFnOnce(Client) -> Result<T, Failure>,
) -> Result<T, Failure> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| Failure::new("docker.runtime_failed"))?;
    let client = Client::new(crate::SOCKET, timeout)?;
    runtime.block_on(action(client))
}

/// Runs a blocking Docker operation with a deadline for the whole operation.
///
/// # Errors
/// Returns the operation failure, or `docker.timeout` if it exceeds the deadline.
pub fn within<T>(
    timeout: Duration,
    action: impl AsyncFnOnce(Client) -> Result<T, Failure>,
) -> Result<T, Failure> {
    run(timeout, async |client| {
        tokio::time::timeout(timeout, action(client))
            .await
            .map_err(|_| Failure::new("docker.timeout"))?
    })
}

/// Whether the container has every expected owner label.
pub fn owns(found: &ContainerMeta, labels: &BTreeMap<String, String>) -> bool {
    labels
        .iter()
        .all(|(key, value)| found.labels.get(key) == Some(value))
}

/// The requested state of a managed container.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum State {
    /// The container should run.
    Running,
    /// The container should be created or stopped.
    Stopped,
}

impl State {
    /// Maps the engine status to the corresponding managed state.
    pub fn from_status(status: &str) -> Self {
        match status {
            "running" | "restarting" => Self::Running,
            _ => Self::Stopped,
        }
    }

    fn matches(self, status: &str) -> bool {
        match self {
            Self::Running => status == "running",
            Self::Stopped => matches!(status, "created" | "exited"),
        }
    }

    async fn apply(self, client: &Client, id: &str) -> Result<(), Failure> {
        match self {
            Self::Running => client.start(id).await?,
            Self::Stopped => client.stop(id).await?,
        };
        Ok(())
    }
}

/// A replaced container retained until its replacement has been verified.
#[derive(Debug)]
pub struct Held {
    /// The name the replacement currently uses.
    pub name: String,
    old: ContainerMeta,
    candidate: String,
    verify: fn(&ContainerMeta) -> Result<(), Failure>,
}

impl Held {
    /// Removes the previous container.
    ///
    /// # Errors
    /// Returns the engine failure if removal fails.
    pub async fn commit(self, client: &Client) -> Result<(), Failure> {
        client.remove(&self.old).await?;
        Ok(())
    }

    /// Removes the candidate and restores the previous container and state.
    ///
    /// # Errors
    /// Returns an engine or readback failure if restoration does not complete.
    pub async fn restore(self, client: &Client) -> Result<(), Failure> {
        client.remove_id(&self.candidate).await?;
        client.rename(&self.old.id, &self.name).await?;
        let state = State::from_status(&self.old.status);
        if state == State::Running {
            state.apply(client, &self.old.id).await?;
        }
        let meta = client
            .inspect(&self.name)
            .await?
            .filter(|meta| {
                meta.id == self.old.id && restored_as_before(&self.old.status, &meta.status)
            })
            .ok_or(Failure::new("docker.readback_mismatch"))?;
        (self.verify)(&meta)
    }
}

/// Whether the current status matches the state restored during rollback.
pub fn restored_as_before(before: &str, now: &str) -> bool {
    match before {
        "running" => now == "running",
        "restarting" => matches!(now, "running" | "restarting"),
        _ => State::from_status(now) == State::Stopped,
    }
}

async fn confirm(
    client: &Client,
    name: &str,
    id: &str,
    state: State,
    verify: fn(&ContainerMeta) -> Result<(), Failure>,
) -> Result<(), Failure> {
    let found = client
        .inspect(name)
        .await?
        .filter(|found| found.id == id && state.matches(&found.status))
        .ok_or(Failure::new("docker.readback_mismatch"))?;
    verify(&found)
}

/// Applies a container spec, keeping a replaced container available for rollback.
///
/// # Errors
/// Returns a failure if the container belongs to another owner or a Docker step fails.
pub async fn converge(
    client: &Client,
    name: &str,
    spec: Spec,
    state: State,
    owner: &BTreeMap<String, String>,
) -> Result<(u32, Option<Held>), Failure> {
    converge_verified(
        client,
        name,
        spec,
        state,
        |found| {
            if owns(found, owner) {
                Ok(())
            } else {
                Err(Failure::new("docker.container_not_owned"))
            }
        },
        |_| Ok(()),
    )
    .await
}

/// Converges a container and verifies runtime-specific state before accepting it or its rollback.
///
/// # Errors
/// Returns engine and verification failures.
pub async fn converge_verified(
    client: &Client,
    name: &str,
    spec: Spec,
    state: State,
    check_current: impl FnOnce(&ContainerMeta) -> Result<(), Failure>,
    verify: fn(&ContainerMeta) -> Result<(), Failure>,
) -> Result<(u32, Option<Held>), Failure> {
    // A failure up to here, and of the candidate's create below, leaves a previous container as it was.
    let unchanged = |error| Failure {
        previous: Previous::Unchanged,
        ..error
    };
    let Some(found) = client.inspect(name).await.map_err(unchanged)? else {
        let id = client.create(name, spec).await?;
        let started = async {
            if state == State::Running {
                state.apply(client, &id).await?;
            }
            confirm(client, name, &id, state, verify).await
        }
        .await;
        if let Err(error) = started {
            client.remove_id(&id).await?;
            return Err(error);
        }
        return Ok((1, None));
    };
    check_current(&found).map_err(unchanged)?;
    if found.image == spec.image && owns(&found, &spec.labels) {
        if state.matches(&found.status) {
            verify(&found)?;
            return Ok((0, None));
        }
        state.apply(client, &found.id).await?;
        confirm(client, name, &found.id, state, verify).await?;
        return Ok((1, None));
    }

    // Create first so Docker validates mounts and options before stopping the previous container.
    let suffix = uuid::Uuid::new_v4().simple();
    let candidate = client
        .create(&format!("{name}.candidate-{suffix}"), spec)
        .await
        .map_err(unchanged)?;
    if matches!(found.status.as_str(), "running" | "restarting" | "paused")
        && let Err(error) = client.stop(&found.id).await
    {
        client.remove_id(&candidate).await?;
        return Err(error);
    }
    let parked = format!("{name}.parked-{suffix}");
    if let Err(error) = client.rename(&found.id, &parked).await {
        client.remove_id(&candidate).await?;
        if State::from_status(&found.status) == State::Running {
            client.start(&found.id).await?;
        }
        return Err(error);
    }
    let held = Held {
        name: name.into(),
        old: found,
        candidate,
        verify,
    };
    let switched = async {
        client.rename(&held.candidate, name).await?;
        if state == State::Running {
            state.apply(client, &held.candidate).await?;
        }
        confirm(client, name, &held.candidate, state, verify).await
    }
    .await;
    if let Err(error) = switched {
        held.restore(client)
            .await
            .map_err(|_| Failure::new("docker.rollback_failed"))?;
        return Err(Failure {
            previous: Previous::Restored,
            ..error
        });
    }
    Ok((1, Some(held)))
}
