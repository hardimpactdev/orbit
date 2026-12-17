//! The Conn relay's Linux adapter. Guest files are read through the host's Incus socket.

use std::{
    io,
    time::{Duration, Instant},
};

use orbit_agent::conn_relay::{Access, Instances, MAX_RECEIPT_BYTES, Session};
use orbit_incus::{FilePath, Local};
use orbit_proto::conn::ReceiptFile;

use crate::executor::{
    instance,
    roles::{self, Settings},
};

pub(crate) struct Guests(pub Settings);

impl Instances for Guests {
    async fn session(&self, id: u64, access: Access) -> Result<Session, String> {
        let s = self.0.clone();
        let name = instance::container_name(id);
        tokio::task::spawn_blocking(move || {
            let project = instance::project_of(&s, id)?;
            instance::conn::relay_session(&s, &project, &name, id, access)
        })
        .await
        .map_err(|_| "conn.session_failed: the session worker stopped")?
    }

    async fn receipt_names(&self, id: u64) -> Result<Vec<String>, String> {
        let s = self.0.clone();
        let name = instance::container_name(id);
        let folder = format!("{}/.git/orbit/receipts", roles::instances::WORKSPACE);
        tokio::task::spawn_blocking(move || {
            let project = instance::project_of(&s, id)?;
            let path =
                FilePath::new(&project, &name, &folder).map_err(|_| "conn.receipts_unreadable")?;
            let files = Local::default()
                .list_files(path, Instant::now() + Duration::from_secs(5))
                .map_err(|_| "conn.receipts_unreadable: the receipts folder could not be listed")?;
            Ok(receipt_runs(files))
        })
        .await
        .map_err(|_| "conn.receipts_unreadable: the listing worker stopped".to_owned())?
    }

    async fn receipt(&self, id: u64, run_id: &str) -> ReceiptFile {
        let s = self.0.clone();
        let name = instance::container_name(id);
        let path = format!(
            "{}/.git/orbit/receipts/{run_id}.json",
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

/// The run IDs of the receipt files among a folder's entries.
fn receipt_runs(files: Vec<String>) -> Vec<String> {
    files
        .into_iter()
        .filter_map(|file| file.strip_suffix(".json").map(str::to_owned))
        .filter(|run| orbit_agent::conn_relay::file_id(run))
        .collect()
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
