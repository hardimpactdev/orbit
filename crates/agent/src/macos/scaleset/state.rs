//! Durable secret-free state for host-wide slots, uncertain slot quarantine, and at-most-once
//! order/run replay fencing.
//!
//! Every file is written atomically via [`orbit_atomic_file::publish_file`] with mode `0600`.
//! JIT configurations are **never** stored in any type defined here.

use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use super::types::SlotId;

/// Process-absence proof requirement for clearing a quarantined slot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "scope", rename_all = "snake_case")]
pub(crate) enum QuarantineScope {
    /// Exact PGID was recorded and no escaped-descendant or open-pipe uncertainty was observed.
    /// Clearing on the same boot requires positive absence of `pgid`; clearing after a verified
    /// reboot requires only directory absence.
    KnownPgid {
        pgid: i32,
        boot_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        leader: Option<(u32, u64)>,
    },
    /// Either startup crashed before a PGID was persisted (`Starting`) or an escaped descendant
    /// kept pipes open outside the job's PGID on `boot_id`. Clearing on the same boot is refused
    /// unless no other slot is active and host-wide inspection positively proves zero `ci-runner`
    /// UID 503 processes exist.
    UnknownProcessSameBoot { boot_id: String },
    /// Corrupt or unreadable durable slot state where neither boot nor PGID is known.
    /// Clearing requires zero active slots, positive host-wide absence of `ci-runner` UID 503
    /// processes, and an empty/absent slot directory.
    UnknownBoot,
}

/// Durable record for one host-wide slot (`slots/slot-{0,1}.json`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub(crate) enum SlotRecord {
    /// Slot was claimed and startup is in progress, but a child PGID has not yet been recorded.
    ///
    /// Finding this record on startup recovery is inherently uncertain (the crash could have
    /// occurred right after `fork`/`exec` and before recording the PGID), so startup recovery
    /// fails closed by transitioning the slot to [`SlotRecord::Quarantined`] with
    /// [`QuarantineScope::UnknownProcessSameBoot`].
    Starting {
        order_id: String,
        run_id: String,
        runner_name: String,
        boot_id: String,
        job_dir: PathBuf,
        started_at: DateTime<Utc>,
    },
    /// Child process group was spawned and recorded.
    Active {
        order_id: String,
        run_id: String,
        runner_name: String,
        boot_id: String,
        pid: u32,
        pgid: i32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        process_start_time: Option<u64>,
        job_dir: PathBuf,
        started_at: DateTime<Utc>,
    },
    /// Slot cleanup or crash recovery could not verify absence; slot stays unusable across
    /// restarts until explicit verification satisfies [`QuarantineScope`] and confirms directory
    /// absence.
    Quarantined {
        order_id: Option<String>,
        run_id: Option<String>,
        runner_name: Option<String>,
        scope: QuarantineScope,
        job_dir: Option<PathBuf>,
        reason: String,
        quarantined_at: DateTime<Utc>,
    },
}

/// Durable secret-free order/run replay ledger entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub(crate) enum LedgerRecord {
    /// Order was cancelled before execution started and must never run on later delivery.
    Fenced {
        order_id: String,
        fenced_at: DateTime<Utc>,
    },
    /// One-use assignment started execution and must never be replayed.
    Started {
        order_id: String,
        run_id: String,
        #[serde(default)]
        runner_name: String,
        slot: u8,
        started_at: DateTime<Utc>,
    },
    /// Assignment reached a terminal outcome.
    Finished {
        order_id: String,
        run_id: String,
        slot: u8,
        #[serde(default)]
        runner_name: String,
        exit_code: Option<i64>,
        cleanup_verified: bool,
        finished_at: DateTime<Utc>,
    },
}

/// Result of reading a slot record from disk.
#[derive(Debug)]
pub(crate) enum SlotLoad {
    Absent,
    Present(SlotRecord),
    Corrupt(String),
}

/// Durable filesystem store under `<state_dir>/scaleset/`.
#[derive(Debug, Clone)]
pub(crate) struct DurableStore {
    root: PathBuf,
}

impl DurableStore {
    pub(crate) fn new(state_dir: &Path) -> Self {
        Self {
            root: state_dir.join("scaleset"),
        }
    }

    fn slots_dir(&self) -> PathBuf {
        self.root.join("slots")
    }

    fn orders_dir(&self) -> PathBuf {
        self.root.join("orders")
    }

    fn runs_dir(&self) -> PathBuf {
        self.root.join("runs")
    }

    pub(crate) fn slot_path(&self, slot: SlotId) -> PathBuf {
        self.slots_dir().join(format!("{}.json", slot.label()))
    }

    fn order_path(&self, order_id: &str) -> PathBuf {
        self.orders_dir().join(format!("{order_id}.json"))
    }

    fn run_path(&self, run_id: &str) -> PathBuf {
        self.runs_dir().join(format!("{run_id}.json"))
    }

    /// Loads `slot`'s durable record, explicitly surfacing corrupt or unreadable files so callers
    /// fail closed into quarantine instead of silently treating the slot as free.
    pub(crate) fn load_slot(&self, slot: SlotId) -> SlotLoad {
        let path = self.slot_path(slot);
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return SlotLoad::Absent,
            Err(err) => return SlotLoad::Corrupt(format!("read {}: {err}", path.display())),
        };
        match serde_json::from_slice::<SlotRecord>(&bytes) {
            Ok(record) => SlotLoad::Present(record),
            Err(err) => SlotLoad::Corrupt(format!("decode {}: {err}", path.display())),
        }
    }

    /// Atomically persists `record` for `slot` with mode `0600`.
    pub(crate) fn save_slot(&self, slot: SlotId, record: &SlotRecord) -> Result<(), String> {
        let path = self.slot_path(slot);
        let bytes =
            serde_json::to_vec_pretty(record).map_err(|err| format!("encode slot state: {err}"))?;
        orbit_atomic_file::publish_file(&path, &bytes, 0o600)
            .map_err(|err| format!("persist {}: {err}", path.display()))
    }

    /// Removes `slot`'s durable record and fsyncs the slots directory.
    pub(crate) fn clear_slot(&self, slot: SlotId) -> Result<(), String> {
        let path = self.slot_path(slot);
        match fs::remove_file(&path) {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(err) => return Err(format!("remove {}: {err}", path.display())),
        }
        if let Some(parent) = path.parent()
            && let Ok(dir) = File::open(parent)
        {
            let _ = dir.sync_all();
        }
        Ok(())
    }

    /// Loads a durable order ledger entry, if present.
    pub(crate) fn load_order(&self, order_id: &str) -> Result<Option<LedgerRecord>, String> {
        if !orbit_proto::is_order_id(order_id) {
            return Err("invalid order ledger id".into());
        }
        Self::read_ledger(&self.order_path(order_id))
    }

    fn read_ledger(path: &Path) -> Result<Option<LedgerRecord>, String> {
        let bytes = match fs::read(path) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(format!("read {}: {err}", path.display())),
        };
        let record = serde_json::from_slice::<LedgerRecord>(&bytes)
            .map_err(|err| format!("decode {}: {err}", path.display()))?;
        Ok(Some(record))
    }

    /// The no-replace run fence independently binds the order to this particular use of a slot.
    pub(crate) fn matches_run(
        &self,
        order: &str,
        run: &str,
        runner: &str,
        index: u8,
    ) -> Result<bool, String> {
        Ok(usize::from(index) < SlotId::ALL.len()
            && super::types::valid_run_id(run)
            && matches!(Self::read_ledger(&self.run_path(run))?,
                Some(LedgerRecord::Started { order_id, run_id, runner_name, slot, .. })
                    if order_id == order && run_id == run && runner_name == runner && slot == index))
    }

    /// Commit proof before unlinking the slot, so a crash can only leave more cleanup to verify.
    /// A slot alone (including one recovered from corrupt state) cannot certify a Hub order.
    pub(crate) fn record_recovery(
        &self,
        slot: SlotId,
        order: &str,
        run: &str,
        runner: &str,
    ) -> Result<(), String> {
        let index = u8::try_from(slot.index()).map_err(|err| err.to_string())?;
        let exit_code = match self.load_order(order)? {
            Some(LedgerRecord::Started {
                order_id,
                run_id,
                runner_name,
                slot,
                ..
            }) if order_id == order && run_id == run && runner_name == runner && slot == index => {
                None
            }
            Some(LedgerRecord::Finished {
                order_id,
                run_id,
                slot,
                runner_name,
                exit_code,
                ..
            }) if order_id == order && run_id == run && slot == index && runner_name == runner => {
                exit_code
            }
            _ => return Err("slot does not match the order ledger".into()),
        };
        if !self.matches_run(order, run, runner, index)? {
            return Err("slot does not match the run ledger".into());
        }
        self.save_order(
            order,
            &LedgerRecord::Finished {
                order_id: order.to_owned(),
                run_id: run.to_owned(),
                slot: index,
                runner_name: runner.to_owned(),
                exit_code,
                cleanup_verified: true,
                finished_at: Utc::now(),
            },
        )
    }

    /// Persists an order ledger entry atomically.
    pub(crate) fn save_order(&self, order_id: &str, record: &LedgerRecord) -> Result<(), String> {
        let path = self.order_path(order_id);
        let bytes = serde_json::to_vec_pretty(record)
            .map_err(|err| format!("encode order ledger: {err}"))?;
        orbit_atomic_file::publish_file(&path, &bytes, 0o600)
            .map_err(|err| format!("persist {}: {err}", path.display()))
    }

    /// Checks whether `run_id` has already been started on this host.
    pub(crate) fn has_run(&self, run_id: &str) -> Result<bool, String> {
        let path = self.run_path(run_id);
        match fs::symlink_metadata(&path) {
            Ok(_) => Ok(true),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(err) => Err(format!("stat {}: {err}", path.display())),
        }
    }

    /// Create the immutable run fence first, then persist the same identity under the order.
    pub(crate) fn record_run_started(
        &self,
        run_id: &str,
        order_id: &str,
        runner_name: &str,
        slot: SlotId,
        started_at: DateTime<Utc>,
    ) -> Result<(), RunRecordError> {
        let path = self.run_path(run_id);
        let record = LedgerRecord::Started {
            order_id: order_id.to_owned(),
            run_id: run_id.to_owned(),
            runner_name: runner_name.to_owned(),
            slot: u8::try_from(slot.index()).unwrap_or(0),
            started_at,
        };
        let bytes = serde_json::to_vec_pretty(&record)
            .map_err(|err| RunRecordError::Io(format!("encode run ledger: {err}")))?;
        match orbit_atomic_file::Publish::new(0o600)
            .create_parent(0o700)
            .no_replace()
            .write(&path, &bytes)
        {
            Ok(()) => self
                .save_order(order_id, &record)
                .map_err(RunRecordError::Io),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
                Err(RunRecordError::AlreadyRecorded)
            }
            Err(err) => Err(RunRecordError::Io(format!(
                "persist {}: {err}",
                path.display()
            ))),
        }
    }
}

#[derive(Debug)]
pub(crate) enum RunRecordError {
    AlreadyRecorded,
    Io(String),
}
