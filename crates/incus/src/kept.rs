//! Snapshots a refreshed volume keeps although its source no longer has them.
//!
//! Incus removes every snapshot from a refresh receiver that the source does not offer, first by name and time from
//! the control header and then by GUID from the ZFS header. A volume that serves several receivers needs seeds its
//! own source has already dropped, so the local bridge names them in both headers. The receiver then holds each as a
//! snapshot it already has: Incus asks for none of them and sends none.
use serde_json::{json, Value};

/// A snapshot the receiver already has. It must be older than the newest snapshot both volumes hold, or Incus would
/// take it for the base of a stream the source cannot send.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeptSnapshot {
    /// Its name on the receiver.
    pub name: String,
    /// Its ZFS GUID.
    pub guid: String,
    /// The time Incus recorded for it, in nanoseconds since 1970.
    pub created_at: i64,
}

fn varint(out: &mut Vec<u8>, mut value: u64) {
    while value >= 0x80 {
        out.push(value.to_le_bytes()[0] | 0x80);
        value >>= 7;
    }
    out.push(value.to_le_bytes()[0]);
}

fn field(out: &mut Vec<u8>, number: u8, bytes: &[u8]) {
    out.push(number << 3 | 2);
    varint(out, u64::try_from(bytes.len()).unwrap_or(u64::MAX));
    out.extend_from_slice(bytes);
}

/// The source's first control message with `kept` added. Protobuf joins repeated fields of appended bytes, so this
/// adds to `snapshotNames` (4) and `snapshots` (5) of Incus's `MigrationHeader` and changes nothing else.
pub(crate) fn control_header(message: &[u8], kept: &[KeptSnapshot]) -> Vec<u8> {
    let mut out = message.to_vec();
    for snapshot in kept {
        field(&mut out, 4, snapshot.name.as_bytes());
        let mut entry = Vec::new();
        field(&mut entry, 1, snapshot.name.as_bytes());
        // Required by the message and unused for a volume: ephemeral (4), architecture (6) and stateful (7).
        entry.extend_from_slice(&[4 << 3, 0, 6 << 3, 0, 7 << 3, 0, 8 << 3]);
        varint(
            &mut entry,
            u64::try_from(snapshot.created_at).unwrap_or_default(),
        );
        field(&mut out, 5, &entry);
    }
    out
}

/// The source's ZFS header with `kept` before its own snapshots, or `None` for any other message.
pub(crate) fn zfs_header(message: &[u8], kept: &[KeptSnapshot]) -> Option<Vec<u8>> {
    let mut header: Value = serde_json::from_slice(message).ok()?;
    let datasets = header.get_mut("snapshot_datasets")?.as_array_mut()?;
    let older = kept.iter().map(|s| json!({"name": s.name, "guid": s.guid}));
    datasets.splice(0..0, older);
    serde_json::to_vec(&header).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_header_gains_only_the_kept_snapshots() {
        let kept = [KeptSnapshot {
            name: "seed-a".into(),
            guid: "7".into(),
            created_at: 300,
        }];
        assert_eq!(control_header(b"\x08\x02", &[]), b"\x08\x02");
        assert_eq!(
            control_header(b"\x08\x02", &kept),
            b"\x08\x02\x22\x06seed-a\x2a\x11\x0a\x06seed-a\x20\0\x30\0\x38\0\x40\xac\x02"
        );
        let header = br#"{"snapshot_datasets":[{"name":"seed-b","guid":"8"}]}"#;
        let edited: Value = serde_json::from_slice(&zfs_header(header, &kept).unwrap()).unwrap();
        assert_eq!(
            edited,
            json!({"snapshot_datasets":[{"name":"seed-a","guid":"7"},{"name":"seed-b","guid":"8"}]})
        );
        for other in [&br#"{"config":{}}"#[..], b"\0zfs stream", b"[]", b""] {
            assert_eq!(zfs_header(other, &kept), None);
        }
    }
}
