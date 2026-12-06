//! The host's systemd as the fakes answer it: a bus read ([`crate::UnitBus::systemctl`]) reaches the fake's scripted
//! `systemctl` argv through the method that fake reads it from, so the fixtures serve the D-Bus path unchanged.

use std::time::Duration;

use crate::{Exit, System};

/// Which of the fake's methods holds its `systemctl` answers.
#[derive(Clone, Copy)]
pub(crate) enum Via {
    /// `run_for(limit, argv)`.
    RunFor,
    /// `run_clean(limit, argv)`, exit 0 with its standard output.
    RunClean,
    /// `exec_bounded(seconds, argv, bytes)`, `seconds` the limit rounded up.
    ExecBounded(usize),
}

pub(crate) struct SystemctlAs<'a, S: ?Sized> {
    system: &'a S,
    via: Via,
}

impl<'a, S: System + ?Sized> SystemctlAs<'a, S> {
    pub(crate) fn boxed(system: &'a S, via: Via) -> std::boxed::Box<dyn crate::UnitBus + 'a> {
        std::boxed::Box::new(Self { system, via })
    }
}

impl<S: System + ?Sized> crate::UnitBus for SystemctlAs<'_, S> {
    fn systemctl(&self, argv: &[String], limit: Duration) -> Result<Exit, String> {
        match self.via {
            Via::RunFor => self.system.run_for(limit, argv),
            Via::RunClean => self.system.run_clean(limit, argv).map(|stdout| Exit { code: Some(0), stdout: stdout.into_bytes(), stderr: Vec::new() }),
            Via::ExecBounded(bytes) => {
                let seconds = u32::try_from(limit.as_millis().div_ceil(1000)).unwrap_or(u32::MAX);
                self.system.exec_bounded(seconds, argv, bytes)
            }
        }
    }
}
