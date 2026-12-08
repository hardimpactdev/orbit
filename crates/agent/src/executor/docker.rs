//! Converges Orbit's labelled containers without losing the previous writable layer.

use std::collections::BTreeMap;
use std::time::Duration;

use orbit_docker::{Client, ContainerMeta, Failure, Spec};

pub fn run<T>(
    timeout: Duration,
    action: impl AsyncFnOnce(Client) -> Result<T, Failure>,
) -> Result<T, Failure> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| Failure::new("docker.runtime_failed"))?;
    let client = Client::new(orbit_docker::SOCKET, timeout)?;
    runtime.block_on(action(client))
}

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

pub fn owns(found: &ContainerMeta, labels: &BTreeMap<String, String>) -> bool {
    labels
        .iter()
        .all(|(key, value)| found.labels.get(key) == Some(value))
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum State {
    Running,
    Stopped,
}

impl State {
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

pub struct Held {
    pub name: String,
    old: ContainerMeta,
    candidate: String,
}

impl Held {
    pub async fn commit(self, client: &Client) -> Result<(), Failure> {
        client.remove(&self.old).await?;
        Ok(())
    }

    pub async fn restore(self, client: &Client) -> Result<(), Failure> {
        client.remove_id(&self.candidate).await?;
        client.rename(&self.old.id, &self.name).await?;
        let state = State::from_status(&self.old.status);
        if state == State::Running {
            state.apply(client, &self.old.id).await?;
        }
        if client.inspect(&self.name).await?.is_some_and(|meta| {
            meta.id == self.old.id && restored_as_before(&self.old.status, &meta.status)
        }) {
            Ok(())
        } else {
            Err(Failure::new("docker.readback_mismatch"))
        }
    }
}

pub fn restored_as_before(before: &str, now: &str) -> bool {
    match before {
        "running" => now == "running",
        "restarting" => matches!(now, "running" | "restarting"),
        _ => State::from_status(now) == State::Stopped,
    }
}

async fn confirm(client: &Client, name: &str, id: &str, state: State) -> Result<(), Failure> {
    if client
        .inspect(name)
        .await?
        .is_some_and(|found| found.id == id && state.matches(&found.status))
    {
        Ok(())
    } else {
        Err(Failure::new("docker.readback_mismatch"))
    }
}

pub async fn converge(
    client: &Client,
    name: &str,
    spec: Spec,
    state: State,
    owner: &BTreeMap<String, String>,
) -> Result<(u32, Option<Held>), Failure> {
    let Some(found) = client.inspect(name).await? else {
        let id = client.create(name, spec).await?;
        let started = async {
            if state == State::Running {
                state.apply(client, &id).await?;
            }
            confirm(client, name, &id, state).await
        }
        .await;
        if let Err(error) = started {
            client.remove_id(&id).await?;
            return Err(error);
        }
        return Ok((1, None));
    };
    if !owns(&found, owner) {
        return Err(Failure::new("docker.container_not_owned"));
    }
    if found.image == spec.image && owns(&found, &spec.labels) {
        if state.matches(&found.status) {
            return Ok((0, None));
        }
        state.apply(client, &found.id).await?;
        confirm(client, name, &found.id, state).await?;
        return Ok((1, None));
    }

    // Create first so Docker validates mounts and options before stopping the previous container.
    let suffix = uuid::Uuid::new_v4().simple();
    let candidate = client
        .create(&format!("{name}.candidate-{suffix}"), spec)
        .await?;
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
    };
    let switched = async {
        client.rename(&held.candidate, name).await?;
        if state == State::Running {
            state.apply(client, &held.candidate).await?;
        }
        confirm(client, name, &held.candidate, state).await
    }
    .await;
    if let Err(error) = switched {
        held.restore(client)
            .await
            .map_err(|_| Failure::new("docker.rollback_failed"))?;
        return Err(error);
    }
    Ok((1, Some(held)))
}
