//! The Conn relay's Linux adapter. Guest files are read through the host's Incus socket.

use std::{
    io,
    time::{Duration, Instant},
};

use orbit_agent::conn_relay::{Access, AnnotationSessions, Instances, MAX_RECEIPT_BYTES, Session};
use orbit_incus::{FilePath, Local};
use orbit_proto::{
    conn::ReceiptFile,
    instance::AgentHomeFile,
    rpc::{TaskTurn, TaskTurnTarget},
};

use crate::executor::{
    instance::{self, conn::RelayPurpose},
    roles::{self, Settings},
};

pub(crate) struct Guests(pub Settings);

impl Guests {
    async fn open(&self, id: u64, purpose: RelayPurpose) -> Result<Session, String> {
        let s = self.0.clone();
        let name = instance::container_name(id);
        tokio::task::spawn_blocking(move || {
            let project = instance::project_of(&s, id)?;
            instance::conn::relay_session(&s, &project, &name, id, purpose)
        })
        .await
        .map_err(|_| "conn.session_failed: the session worker stopped")?
    }
}

impl Guests {
    /// Holds a turn that starts or moves a thread on a provider whose approved CLI the node still lacks
    /// ([`instance::conn::require_managed_cli`]). A turn on an existing thread names no provider and passes.
    pub(crate) async fn require_managed_cli(&self, turn: &TaskTurn) -> Result<(), String> {
        let Some(provider) = turn_provider(&turn.target).map(str::to_owned) else {
            return Ok(());
        };
        let s = self.0.clone();
        let id = turn.instance_id;
        tokio::task::spawn_blocking(move || {
            let s = s.effective();
            let project = instance::project_of(&s, id)?;
            instance::conn::require_managed_cli(
                &s,
                &project,
                &instance::container_name(id),
                id,
                &provider,
            )
        })
        .await
        .map_err(|_| "conn.session_failed: the session worker stopped")?
    }
}

fn turn_provider(target: &TaskTurnTarget) -> Option<&str> {
    match target {
        TaskTurnTarget::Review { target, .. } => turn_provider(target),
        TaskTurnTarget::New { model, .. } | TaskTurnTarget::Configure { model, .. } => {
            Some(&model.instance_id)
        }
        TaskTurnTarget::Existing { .. } => None,
    }
}

impl AnnotationSessions for Guests {
    async fn annotation_session(&self, id: u64) -> Result<Session, String> {
        self.open(id, RelayPurpose::Annotation).await
    }
}

impl Instances for Guests {
    async fn session(&self, id: u64, access: Access) -> Result<Session, String> {
        self.open(id, RelayPurpose::Task(access)).await
    }

    async fn sync_home_files(
        &self,
        id: u64,
        files: Vec<AgentHomeFile>,
        deadline: Instant,
    ) -> Result<(), String> {
        let s = self.0.clone();
        let name = instance::container_name(id);
        tokio::task::spawn_blocking(move || {
            let project = instance::project_of(&s, id)?;
            instance::bootstrap::sync(&project, &name, &files, deadline)
        })
        .await
        .map_err(|_| "the file worker stopped")?
    }

    async fn receipt(&self, id: u64, handoff: &str) -> ReceiptFile {
        let s = self.0.clone();
        let name = instance::container_name(id);
        let path = format!(
            "{}/.git/orbit/receipts/{handoff}.json",
            roles::instances::WORKSPACE
        );
        tokio::task::spawn_blocking(move || match instance::project_of(&s, id) {
            Ok(project) => read_receipt(&Local::default(), &project, &name, &path),
            Err(_) => ReceiptFile::Unreadable,
        })
        .await
        .unwrap_or(ReceiptFile::Unreadable)
    }
}

fn read_receipt(client: &Local, project: &str, name: &str, path: &str) -> ReceiptFile {
    let Ok(path) = FilePath::new(project, name, path) else {
        return ReceiptFile::Invalid;
    };
    let mut buffer = ReceiptBuffer::default();
    let result = client.get_file(path, &mut buffer, Instant::now() + Duration::from_secs(5));
    match result {
        _ if buffer.oversized => ReceiptFile::Invalid,
        Ok(None) => ReceiptFile::Missing,
        Ok(Some(_)) => {
            String::from_utf8(buffer.bytes).map_or(ReceiptFile::Invalid, ReceiptFile::Present)
        }
        Err(_) => ReceiptFile::Unreadable,
    }
}

#[derive(Default)]
struct ReceiptBuffer {
    bytes: Vec<u8>,
    oversized: bool,
}

impl io::Write for ReceiptBuffer {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if data.len() > MAX_RECEIPT_BYTES - self.bytes.len() {
            self.oversized = true;
            return Err(io::Error::other("receipt exceeds the size limit"));
        }
        self.bytes.extend_from_slice(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_turn_that_selects_a_provider_waits_for_its_cli() {
        let model = || orbit_proto::rpc::TaskTurnModel {
            instance_id: "codex".into(),
            model: "synthetic".into(),
            effort: None,
        };
        let new = TaskTurnTarget::New {
            title: "work".into(),
            model: model(),
        };
        let review = TaskTurnTarget::Review {
            target: Box::new(new.clone()),
            commit: orbit_proto::instance_check::Commit::parse(&"a".repeat(40)).unwrap(),
            base: None,
            round: None,
            repair: None,
            target_branch: None,
            evidence: None,
            supersedes: None,
        };
        let configure = TaskTurnTarget::Configure {
            thread_id: "one".into(),
            model: model(),
        };
        for target in [new, review, configure] {
            assert_eq!(turn_provider(&target), Some("codex"));
        }
        let existing = TaskTurnTarget::Existing {
            thread_id: "one".into(),
        };
        assert_eq!(turn_provider(&existing), None);
    }

    #[test]
    fn reads_the_turn_receipt_from_the_task_checkout_via_incus() {
        let incus = orbit_incus::fake::Fake::new();
        let body = br#"{"candidate_commit":"test"}"#;
        let reply = format!(
            "HTTP/1.0 200 OK\r\nX-Incus-type: file\r\nX-Incus-mode: 0600\r\nX-Incus-uid: 2750\r\nX-Incus-gid: 2750\r\nContent-Length: {}\r\n\r\n{}",
            body.len(),
            std::str::from_utf8(body).unwrap()
        );
        incus.file_exchange(
            "GET /1.0/instances/instance-7/files?project=orbit-dev&path=%2Fsrv%2Fworkspace%2F.git%2Forbit%2Freceipts%2Frun%3Athread%3A3.json HTTP/1.0",
            &[],
            b"",
            reply.as_bytes(),
        );
        assert_eq!(
            read_receipt(
                &Local::at(&incus.socket()),
                "orbit-dev",
                "instance-7",
                "/srv/workspace/.git/orbit/receipts/run:thread:3.json"
            ),
            ReceiptFile::Present(String::from_utf8(body.to_vec()).unwrap())
        );
        incus.assert_file_exchanges_finished();
    }
}
