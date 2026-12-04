//! Submit one authenticated transient service, passing private input through a sealed anonymous file.

use std::{
    collections::BTreeMap,
    fs::File,
    io::{Seek as _, Write as _},
    os::fd::AsFd as _,
    os::unix::fs::MetadataExt as _,
    time::{Duration, Instant},
};

use base64::{engine::general_purpose::STANDARD, Engine as _};
use crypto_box::SecretKey;
use orbit_executor_core::{order::VerifiedOrder, seal};
use rustix::fs::{fcntl_add_seals, memfd_create, MemfdFlags, SealFlags};
use serde::Deserialize;
use serde_json::{json, Value};
use zbus::zvariant::{Fd, Value as Variant};
use zeroize::Zeroizing;

use crate::{
    account, bounded, invalid, parse,
    private_file::private_contents,
    sha256,
    unit_transient::{boot_id, identity, transient_exec_read, transient_exec_read_with_budget},
    BlobRef, Failure, System, DIGEST, NAME,
};

const MAX_INPUT_BYTES: usize = 4096;
const MAX_ENVELOPE_BYTES: usize = 32768;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StartInput {
    unit: String,
    boot_id: String,
    launch_id: String,
    profile: String,
    profile_sha256: String,
    account: Account,
    working_directory: String,
    journal_identifier: String,
    runtime_seconds: u64,
    budget_ms: u64,
    stdin: PrivateInput,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Account {
    user: String,
    uid: u32,
    gid: u32,
    shell: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PrivateInput {
    recipient: String,
    command_sha256: String,
    ciphertext: BlobRef,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Profile {
    executable: String,
    arguments: Vec<String>,
}

type Catalogue = BTreeMap<String, Profile>;

/// The SHA-256 digests of the local profile catalogue and the installed recipient public key.
#[must_use]
pub fn transient_exec_identity(
    system: &impl System,
    catalogue_path: &str,
    recipient_path: &str,
) -> Option<(String, String)> {
    let (catalogue, _) = catalogue(system, catalogue_path).ok()?;
    let key = recipient(system, recipient_path).ok()?;
    Some((catalogue, sha256(SecretKey::from(*key).public_key().as_bytes())))
}

/// Start one transient service. A journal note written before submitting the job fences ambiguous outcomes and prevents
/// any duplicate submission. The fixed executable and arguments come from the host's protected profile catalogue.
///
/// # Errors
///
/// Invalid input, a changed host/account or profile, invalid protected input, an unwritable journal note, or a manager
/// submission whose outcome could not be confirmed.
#[expect(
    clippy::too_many_lines,
    reason = "Keep validation, execution, and settlement of this primitive together"
)]
pub fn transient_exec_start(
    system: &impl System,
    order: &VerifiedOrder,
    catalogue_path: &str,
    recipient_path: &str,
    note: &dyn Fn(&Value) -> Result<(), String>,
) -> Result<Value, Failure> {
    let input: StartInput = parse(order.input()).map_err(|_| invalid("transient service order"))?;
    if !crate::unit_once::plain(&input.unit)
        || !input.unit.ends_with(".service")
        || !identity(&input.boot_id)
        || !identity(&input.launch_id)
        || !NAME.is_match(&input.profile)
        || !DIGEST.is_match(&input.profile_sha256)
        || !NAME.is_match(&input.account.user)
        || input.account.uid == 0
        || !bounded(&input.account.shell)
        || (input.working_directory != "/" && !bounded(&input.working_directory))
        || !valid_identifier(&input.journal_identifier)
        || !(1..=86400).contains(&input.runtime_seconds)
        || !(1000..=300_000).contains(&input.budget_ms)
    {
        return Err(invalid("transient service order"));
    }
    let evidence = json!({"unit":input.unit, "boot_id":input.boot_id, "launch_id":input.launch_id});
    if order.is_recovered() || order.note().is_some() {
        if order.note() != Some(&evidence) {
            return Err(unconfirmed());
        }
        let observed = transient_exec_read(system, &json!({
            "unit":input.unit, "boot_id":input.boot_id, "launch_id":input.launch_id, "budget_ms":input.budget_ms,
        })).map_err(|_| unconfirmed())?;
        if observed["state"] == "absent" {
            return Err(unconfirmed());
        }
        return Ok(observed);
    }

    if boot_id(system)? != input.boot_id {
        return Err(Failure::new(
            "transient.boot_changed",
            "the host boot changed before submission".to_owned(),
        ));
    }
    let matches = account::user(system, &input.account.user)
        .ok()
        .flatten()
        .is_some_and(|user| {
            (user.user, user.uid, user.gid, user.shell)
                == (
                    input.account.user.clone(),
                    input.account.uid,
                    input.account.gid,
                    input.account.shell.clone(),
                )
        });
    if !matches {
        return Err(Failure::new(
            "transient.account_changed",
            "the requested runtime account could not be verified".to_owned(),
        ));
    }

    let (digest, mut profiles) = catalogue(system, catalogue_path)?;
    let profile = profiles
        .remove(&input.profile)
        .filter(|_| digest == input.profile_sha256)
        .ok_or_else(profile_unavailable)?;
    let stdin = private_stdin(system, order, &input.stdin, recipient_path)?;
    let budget = Duration::from_millis(input.budget_ms);
    let deadline = Instant::now() + budget;
    manager(budget, async |connection| {
        if orbit_executor_core::server::now_ms() >= order.expires_ms() || note(&evidence).is_err() {
            return Err(zbus::Error::Failure("launch journal unavailable".to_owned()));
        }
        let argv: Vec<_> = std::iter::once(profile.executable.as_str()).chain(profile.arguments.iter().map(String::as_str)).collect();
        let executable = vec![(profile.executable.as_str(), argv, false)];
        let properties = vec![
            ("Description", Variant::from(format!("transient execution {}", input.launch_id))),
            ("Type", Variant::from("exec")),
            ("Restart", Variant::from("no")),
            ("RemainAfterExit", Variant::from(true)),
            ("NoNewPrivileges", Variant::from(true)),
            ("User", Variant::from(input.account.uid.to_string())),
            ("Group", Variant::from(input.account.gid.to_string())),
            ("WorkingDirectory", Variant::from(input.working_directory.as_str())),
            ("SyslogIdentifier", Variant::from(input.journal_identifier.as_str())),
            ("RuntimeMaxUSec", Variant::from(input.runtime_seconds * 1_000_000)),
            ("TimeoutStartUSec", Variant::from(input.budget_ms * 1000)),
            ("TimeoutStopUSec", Variant::from(5_000_000_u64)),
            ("StandardInputFileDescriptor", Variant::from(Fd::from(stdin.as_fd()))),
            ("StandardOutput", Variant::from("journal")),
            ("StandardError", Variant::from("journal")),
            ("ExecStart", Variant::from(executable)),
        ];
        let auxiliary: Vec<(&str, Vec<(&str, Variant<'_>)>)> = Vec::new();
        // Confirm the launch using manager state after sending the fd-bearing private request.
        let message = zbus::Message::method_call("/org/freedesktop/systemd1", "StartTransientUnit")?
            .interface("org.freedesktop.systemd1.Manager")?
            .with_flags(zbus::message::Flags::NoReplyExpected)?
            .build(&(input.unit.as_str(), "fail", properties, auxiliary))?;
        connection.send(&message).await
    })?;

    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(unconfirmed());
        }
        let observed = transient_exec_read_with_budget(system, &json!({
            "unit": input.unit,
            "boot_id": input.boot_id,
            "launch_id": input.launch_id,
            "budget_ms": input.budget_ms,
        }), remaining)
        .map_err(|_| unconfirmed())?;
        if observed["state"] != "absent" {
            return Ok(observed);
        }
        std::thread::sleep(deadline.saturating_duration_since(Instant::now()).min(Duration::from_millis(50)));
    }
}

pub(super) fn manager(
    budget: Duration,
    invoke: impl AsyncFnOnce(zbus::Connection) -> Result<(), zbus::Error>,
) -> Result<(), Failure> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| unconfirmed())?;
    runtime.block_on(async {
        tokio::time::timeout(budget, async {
            let connection = zbus::connection::Builder::address("unix:path=/run/systemd/private")?
                .p2p()
                .build()
                .await?;
            invoke(connection).await
        })
        .await
        .map_err(|_| unconfirmed())?
        .map_err(|_| unconfirmed())
    })
}

pub(super) async fn manager_proxy(connection: &zbus::Connection) -> Result<zbus::Proxy<'_>, zbus::Error> {
    zbus::Proxy::new(
        connection,
        "org.freedesktop.systemd1",
        "/org/freedesktop/systemd1",
        "org.freedesktop.systemd1.Manager",
    )
    .await
}

fn valid_identifier(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 64
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
}

fn catalogue(system: &impl System, path: &str) -> Result<(String, Catalogue), Failure> {
    let bytes = private_contents(system, path, 8192)
        .ok()
        .flatten()
        .ok_or_else(profile_unavailable)?;
    let profiles: Catalogue = serde_json::from_slice(&bytes).map_err(|_| profile_unavailable())?;
    if profiles.is_empty()
        || profiles.iter().any(|(name, profile)| {
            !NAME.is_match(name)
                || !bounded(&profile.executable)
                || !system
                    .path(&profile.executable)
                    .metadata()
                    .is_ok_and(|meta| {
                        meta.is_file()
                            && meta.uid() == system.root_ids().0
                            && meta.mode() & 0o111 != 0
                            && meta.mode() & 0o022 == 0
                    })
                || profile.arguments.len() > 8
                || profile
                    .arguments
                    .iter()
                    .any(|argument| argument.len() > 1024 || argument.contains(['\n', '\0']))
        })
    {
        return Err(profile_unavailable());
    }
    Ok((sha256(&bytes), profiles))
}

fn recipient(system: &impl System, path: &str) -> Result<Zeroizing<[u8; 32]>, Failure> {
    let bytes = private_contents(system, path, 128)
        .ok()
        .flatten()
        .ok_or_else(input_invalid)?;
    let encoded = std::str::from_utf8(&bytes).map_err(|_| input_invalid())?;
    let key = Zeroizing::new(
        STANDARD
            .decode(encoded.trim_end_matches('\n'))
            .map_err(|_| input_invalid())?,
    );
    Ok(Zeroizing::new(
        <[u8; 32]>::try_from(key.as_slice()).map_err(|_| input_invalid())?,
    ))
}

fn private_stdin(
    system: &impl System,
    order: &VerifiedOrder,
    input: &PrivateInput,
    recipient_path: &str,
) -> Result<File, Failure> {
    let key = recipient(system, recipient_path)?;
    if sha256(SecretKey::from(*key).public_key().as_bytes()) != input.recipient
        || !DIGEST.is_match(&input.command_sha256)
    {
        return Err(input_invalid());
    }
    let ciphertext = input
        .ciphertext
        .bytes(system)
        .map_err(|_| input_invalid())?;
    if ciphertext.len() > MAX_ENVELOPE_BYTES {
        return Err(input_invalid());
    }
    let mut binding = order.input().clone();
    binding["stdin"]["ciphertext"] = Value::Null;
    let context = json!({"action":order.action().name(), "step":order.operation().as_str(), "node":order.target().as_str(), "input":binding});
    let body = open_input(&key, &ciphertext, &context, &input.command_sha256)?;
    anonymous(&body)
}

fn open_input(
    key: &[u8; 32],
    ciphertext: &[u8],
    context: &Value,
    digest: &str,
) -> Result<Zeroizing<String>, Failure> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Envelope {
        context: Value,
        command: String,
    }
    let ciphertext = std::str::from_utf8(ciphertext).map_err(|_| input_invalid())?;
    let bytes = Zeroizing::new(seal::unseal(*key, ciphertext).map_err(|_| input_invalid())?);
    let envelope: Envelope = serde_json::from_slice(&bytes).map_err(|_| input_invalid())?;
    let command = Zeroizing::new(envelope.command);
    if envelope.context != *context
        || command.is_empty()
        || command.len() > MAX_INPUT_BYTES
        || command.contains('\0')
        || sha256(command.as_bytes()) != digest
    {
        return Err(input_invalid());
    }
    Ok(command)
}

fn anonymous(command: &str) -> Result<File, Failure> {
    let descriptor = memfd_create(
        "service-input",
        MemfdFlags::CLOEXEC | MemfdFlags::ALLOW_SEALING,
    )
    .map_err(|_| input_invalid())?;
    let mut file = File::from(descriptor);
    file.write_all(command.as_bytes())
        .map_err(|_| input_invalid())?;
    file.rewind().map_err(|_| input_invalid())?;
    fcntl_add_seals(
        &file,
        SealFlags::WRITE | SealFlags::GROW | SealFlags::SHRINK | SealFlags::SEAL,
    )
    .map_err(|_| input_invalid())?;
    Ok(file)
}

fn input_invalid() -> Failure {
    Failure::new(
        "transient.input_invalid",
        "the private input could not be authenticated".to_owned(),
    )
}

fn profile_unavailable() -> Failure {
    Failure::new(
        "transient.profile_unavailable",
        "the selected host profile is unavailable".to_owned(),
    )
}

fn unconfirmed() -> Failure {
    Failure::new(
        "transient.launch_unconfirmed",
        "the transient submission was not confirmed".to_owned(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read as _;

    #[test]
    fn protected_input_checks_the_recipient_step_and_digest_and_only_uses_a_sealed_fd() {
        let key = SecretKey::from([9; 32]);
        let public = STANDARD.encode(key.public_key().as_bytes());
        let context =
            json!({"action": "systemd.transient.exec.start", "step": "42:start", "node": "9"});
        let command = "true\n";
        let digest = sha256(command.as_bytes());
        let plain =
            serde_json::to_vec(&json!({"context": context, "command": command})).expect("fixture");
        let sealed = seal::seal(&public, &plain).expect("fixture can be sealed");

        let secret = open_input(&key.to_bytes(), sealed.as_bytes(), &context, &digest)
            .expect("exact binding");
        let mut file = anonymous(&secret).expect("sealed file");
        let mut observed = String::new();
        file.read_to_string(&mut observed).expect("rewound fd");
        assert_eq!(observed, command);
        assert!(
            file.write_all(b"mutation").is_err(),
            "the transferred fd forbids writes"
        );

        let mut other_step = context.clone();
        other_step["step"] = json!("43:start");
        for (recipient, binding, expected) in [
            ([8; 32], &context, digest.as_str()),
            (key.to_bytes(), &other_step, digest.as_str()),
            (key.to_bytes(), &context, "wrong"),
        ] {
            let code = open_input(&recipient, sealed.as_bytes(), binding, expected)
                .expect_err("wrong identity")
                .code;
            assert_eq!(code, "transient.input_invalid");
        }
    }
}
