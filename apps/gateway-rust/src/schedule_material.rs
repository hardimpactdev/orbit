//! Open an immutable Schedule command snapshot only when encoding its record event.

use std::{
    io::Read as _,
    os::unix::fs::{MetadataExt as _, OpenOptionsExt as _},
    path::Path,
};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use crypto_secretbox::{
    XSalsa20Poly1305,
    aead::{Aead as _, KeyInit as _},
};
use serde::{Deserialize, Serialize, Serializer};
use sha2::{Digest as _, Sha256};
use zeroize::Zeroizing;

#[derive(Deserialize)]
#[serde(untagged)]
pub(crate) enum Command {
    Plain(String),
    Sealed(Sealed),
}

#[derive(Deserialize)]
pub(crate) struct Sealed {
    #[serde(flatten)]
    identity: Identity,
    wrapped_key: String,
    content: String,
    digest: String,
}

#[derive(Deserialize, Serialize, PartialEq, Eq)]
pub struct Identity {
    pub uuid: String,
    pub node: i64,
    pub owner: String,
    pub owner_id: i64,
    pub revision: String,
}

#[derive(Deserialize)]
struct Material {
    #[serde(flatten)]
    identity: Identity,
    command: String,
}

impl Serialize for Command {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Plain(command) => serializer.serialize_str(command),
            Self::Sealed(sealed) => {
                let key = configured_key().ok_or_else(|| {
                    serde::ser::Error::custom("Schedule material key unavailable")
                })?;
                let command = sealed
                    .open(&key)
                    .ok_or_else(|| serde::ser::Error::custom("Schedule command unavailable"))?;
                serializer.serialize_str(&command)
            }
        }
    }
}

fn configured_key() -> Option<Zeroizing<Vec<u8>>> {
    std::env::var_os("ORBIT_SCHEDULE_MATERIAL_KEY_FILE").and_then(|path| read_key(Path::new(&path)))
}

/// Write a PHP-readable Schedule command revision under the caller's transaction.
pub async fn put(
    tx: &mut laravel::db::AnyTransaction<'_>,
    identity: &Identity,
    command: &str,
) -> laravel::Result<()> {
    let unavailable = || laravel::abort_with(503, "schedule.target_unavailable");
    let master = configured_key().ok_or_else(unavailable)?;
    let (wrapped_key, content) =
        seal_material(identity, command, &master).ok_or_else(unavailable)?;
    tx.query(
        "insert into schedule_native_material (schedule_id,revision,wrapped_key,content)
         values (?,?,?,?)",
    )
    .bind(&identity.uuid)
    .bind(&identity.revision)
    .bind(wrapped_key)
    .bind(content)
    .statement()
    .await?;
    Ok(())
}

/// Open the current sealed command for a Gateway-owned cron Schedule inside the key-holding worker.
pub(crate) async fn open_stored(
    tx: &mut laravel::db::AnyTransaction<'_>,
    schedule_id: &str,
) -> laravel::Result<Option<Zeroizing<String>>> {
    #[derive(laravel::db::FromRow)]
    struct Row {
        id: String,
        host_node_id: i64,
        target_type: String,
        target_id: i64,
        material_revision: String,
        wrapped_key: String,
        content: String,
        command_sha256: String,
    }

    let Some(row) = tx
        .query(
            "select s.id, s.host_node_id, s.target_type, s.target_id,
                d.material_revision, m.wrapped_key, m.content, d.command_sha256
             from schedules s
             join schedule_native_definitions d on d.schedule_id = s.id
             join schedule_native_material m on m.schedule_id = d.schedule_id and m.revision = d.material_revision
             where s.id = ?",
        )
        .bind(schedule_id)
        .select_one_as::<Row>()
        .await?
    else {
        return Ok(None);
    };
    let Some(master) = configured_key() else {
        return Ok(None);
    };
    let sealed = Sealed {
        identity: Identity {
            uuid: row.id,
            node: row.host_node_id,
            owner: row.target_type,
            owner_id: row.target_id,
            revision: row.material_revision,
        },
        wrapped_key: row.wrapped_key,
        content: row.content,
        digest: row.command_sha256,
    };
    Ok(sealed.open(&master))
}

fn seal_material(identity: &Identity, command: &str, master: &[u8]) -> Option<(String, String)> {
    #[derive(Serialize)]
    struct Document<'a> {
        #[serde(flatten)]
        identity: &'a Identity,
        command: &'a str,
    }

    let mut record = Zeroizing::new([0_u8; 32]);
    getrandom::fill(record.as_mut()).ok()?;
    let plaintext = Zeroizing::new(serde_json::to_vec(&Document { identity, command }).ok()?);
    Some((
        seal(record.as_ref(), master)?,
        seal(&plaintext, record.as_ref())?,
    ))
}

fn seal(plaintext: &[u8], key: &[u8]) -> Option<String> {
    let mut nonce = [0_u8; 24];
    getrandom::fill(&mut nonce).ok()?;
    let ciphertext = XSalsa20Poly1305::new_from_slice(key)
        .ok()?
        .encrypt((&nonce).into(), plaintext)
        .ok()?;
    Some(STANDARD.encode([nonce.as_slice(), &ciphertext].concat()))
}

fn read_key(path: &Path) -> Option<Zeroizing<Vec<u8>>> {
    if !path.is_absolute() {
        return None;
    }
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .ok()?;
    let metadata = file.metadata().ok()?;
    // SAFETY: geteuid has no arguments or memory preconditions.
    let uid = unsafe { libc::geteuid() };
    if metadata.mode() & 0o177777 != 0o100600 || metadata.nlink() != 1 || metadata.uid() != uid {
        return None;
    }
    let mut encoded = Zeroizing::new(Vec::new());
    file.take(46).read_to_end(&mut encoded).ok()?;
    let bytes = encoded.strip_suffix(b"\n").unwrap_or(&encoded);
    let key = Zeroizing::new(STANDARD.decode(bytes).ok()?);
    (key.len() == 32 && Zeroizing::new(STANDARD.encode(&*key)).as_bytes() == bytes).then_some(key)
}

impl Sealed {
    fn open(&self, key: &[u8]) -> Option<Zeroizing<String>> {
        let data_key = open(&self.wrapped_key, key)?;
        let body = open(&self.content, &data_key)?;
        let Material { identity, command } = serde_json::from_slice(&body).ok()?;
        let command = Zeroizing::new(command);
        (identity == self.identity
            && hex::encode(Sha256::digest(command.as_bytes())) == self.digest)
            .then_some(command)
    }
}

fn open(ciphertext: &str, key: &[u8]) -> Option<Zeroizing<Vec<u8>>> {
    let bytes = STANDARD.decode(ciphertext).ok()?;
    let (nonce, payload) = bytes.split_at_checked(24)?;
    let cipher = XSalsa20Poly1305::new_from_slice(key).ok()?;
    cipher
        .decrypt(nonce.into(), payload)
        .ok()
        .map(Zeroizing::new)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn seal_material_round_trips_the_bound_record() {
        let master = [1_u8; 32];
        let identity = Identity {
            uuid: "test-schedule".into(),
            node: 5,
            owner: r"App\Models\Node".into(),
            owner_id: 5,
            revision: "test-revision".into(),
        };
        let command = "echo '$ORBIT_TEST'";
        let (wrapped_key, content) = seal_material(&identity, command, &master).unwrap();
        let sealed = Sealed {
            identity,
            wrapped_key,
            content,
            digest: hex::encode(Sha256::digest(command.as_bytes())),
        };
        assert_eq!(sealed.open(&master).unwrap().as_str(), command);
        assert!(sealed.open(&[2_u8; 32]).is_none());
    }

    #[test]
    fn checks_the_sealed_command_digest_and_schedule_identity() {
        let master = [1_u8; 32];
        let record = [2_u8; 32];
        let seal = |key: &[u8], plaintext: &[u8]| {
            let nonce = [3_u8; 24];
            let ciphertext = XSalsa20Poly1305::new_from_slice(key)
                .unwrap()
                .encrypt((&nonce).into(), plaintext)
                .unwrap();
            STANDARD.encode([nonce.as_slice(), &ciphertext].concat())
        };
        let command = "printf fixture";
        let document = json!({"uuid":"fixture", "node":1, "owner":r"App\Models\Node",
            "owner_id":1, "revision":"one", "command":command});
        let mut snapshot = document.clone();
        snapshot.as_object_mut().unwrap().remove("command");
        snapshot["wrapped_key"] = seal(&master, &record).into();
        snapshot["content"] = seal(&record, &serde_json::to_vec(&document).unwrap()).into();
        snapshot["digest"] = hex::encode(Sha256::digest(command)).into();
        let mut sealed: Sealed = serde_json::from_value(snapshot).unwrap();
        assert_eq!(
            sealed.open(&master).as_deref().map(String::as_str),
            Some(command)
        );
        assert!(sealed.open(&[0_u8; 32]).is_none());
        sealed.identity.revision = "another".into();
        assert!(sealed.open(&master).is_none());
        sealed.identity.revision = "one".into();
        sealed.digest = "invalid".into();
        assert!(sealed.open(&master).is_none());
    }
}
