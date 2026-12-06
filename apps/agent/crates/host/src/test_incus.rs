//! The Node's own Incus as the fakes answer it: a native query ([`crate::LocalIncus::query`]) reaches the fake's canned
//! `incus query` answer through the method that fake reads it from, so one table serves the native path and the argv the
//! assertions name. No exec goes through it.

use std::time::Duration;

use crate::{strings, Exit, System};

/// Which of the fake's methods holds its `incus query` answers.
#[derive(Clone, Copy)]
pub(crate) enum Via {
    /// `run(seconds, ["incus", "query", path])`.
    Run,
    /// `run_clean(limit, ["incus", "query", "local:<path>"])`.
    RunClean,
    /// `run_for(limit, ["incus", "query", "local:<path>"])`, exit 0 answering its standard output.
    RunFor,
}

pub(crate) struct QueryAs<'a, S: ?Sized> {
    system: &'a S,
    via: Via,
}

impl<'a, S: System + ?Sized> QueryAs<'a, S> {
    pub(crate) fn boxed(system: &'a S, via: Via) -> std::boxed::Box<dyn crate::LocalIncus + 'a> {
        std::boxed::Box::new(Self { system, via })
    }
}

impl<S: System + ?Sized> crate::LocalIncus for QueryAs<'_, S> {
    fn query(&self, path: &str, limit: Duration) -> Result<String, String> {
        match self.via {
            Via::Run => self.system.run(u32::try_from(limit.as_secs()).unwrap_or(u32::MAX), &strings(&["/usr/bin/incus", "query", path])),
            Via::RunClean => self.system.run_clean(limit, &strings(&["/usr/bin/incus", "query", &format!("local:{path}")])),
            Via::RunFor => {
                let exit: Exit = self.system.run_for(limit, &strings(&["/usr/bin/incus", "query", &format!("local:{path}")]))?;
                if exit.code == Some(0) {
                    Ok(String::from_utf8_lossy(&exit.stdout).into_owned())
                } else {
                    Err(String::from_utf8_lossy(&exit.stderr).trim().to_owned())
                }
            }
        }
    }

    fn exec(&self, _project: &str, _name: &str, _command: &orbit_executor_incus::LocalCommand<'_>, _limit: Duration) -> Result<Exit, String> {
        Err("this fake answers no exec through the REST API".to_owned())
    }
}
