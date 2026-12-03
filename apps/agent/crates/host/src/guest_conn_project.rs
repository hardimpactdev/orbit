//! One existing guest Conn project and its provider configuration, read under a short-lived local session.

use std::os::fd::OwnedFd;

use reqwest::{Method, Url};
use rustix::fs::{fchown, fstat, mkdirat, openat, FileType, Mode, OFlags};
use serde::Deserialize;
use serde_json::{json, Value};
use zeroize::Zeroizing;

use crate::at::{self, At};
use crate::guest::{read_plain, Found};
use crate::guest_conn::{self, Server};
use crate::guest_conn_transport::{failed, in_guest, local_origin, Transport};
use crate::{bounded, invalid, sha256, Failure, System};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Target {
    binary: String,
    home: String,
    uid: u32,
    gid: u32,
    environment_id: String,
    witness_folder: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    server: Target,
    workspace: String,
    seal_to: String,
}

fn changed() -> Failure {
    Failure::new(
        "conn.launch_server_changed",
        "the Conn state incarnation changed",
    )
}

fn safe_leaf(input: &str) -> bool {
    (1..=128).contains(&input.len())
        && input
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

pub(crate) struct ProjectServer<'a, S> {
    server: Server<'a, S>,
    target: &'a Target,
    userdata: OwnedFd,
    origin: Url,
    version: String,
}

impl<'a, S: System> ProjectServer<'a, S> {
    pub(crate) fn open(system: &'a S, at: &'a At, target: &'a Target) -> Result<Self, Failure> {
        if !safe_leaf(&target.witness_folder) || !target.binary.ends_with("/conn-server") {
            return Err(invalid("Conn server"));
        }
        let server = Server::open_target(
            system,
            at,
            &target.binary,
            &target.home,
            target.uid,
            target.gid,
            &target.environment_id,
        )?;
        let userdata = server
            .guest()
            .entry_across_mounts(&format!("{}/userdata", target.home))
            .map_err(|_| changed())?
            .ok_or_else(changed)?;
        let Found::Plain(runtime) =
            read_plain(&userdata, "server-runtime.json", 4096).map_err(|_| changed())?
        else {
            return Err(changed());
        };
        let runtime: Value = serde_json::from_slice(&runtime.bytes).map_err(|_| changed())?;
        let origin = local_origin(runtime["origin"].as_str().ok_or_else(changed)?)?;
        let version = server.version()?;
        let version = version
            .strip_prefix("conn-server ")
            .and_then(|tail| tail.split_once(" (T3 server "))
            .and_then(|(_, tail)| tail.split_once(" contract"))
            .map(|(version, _)| version.to_owned())
            .ok_or_else(changed)?;
        let fields: Vec<_> = version.split('.').collect();
        if fields.len() != 3
            || fields
                .iter()
                .any(|field| field.is_empty() || !field.bytes().all(|byte| byte.is_ascii_digit()))
        {
            return Err(changed());
        }
        Ok(Self {
            server,
            target,
            userdata,
            origin,
            version,
        })
    }

    fn incarnation(&self, witness: &str) -> Result<String, Failure> {
        self.server.still().map_err(|_| changed())?;
        self.server.check_environment().map_err(|_| changed())?;
        let path = format!("{}/userdata", self.target.home);
        let current = self
            .server
            .guest()
            .entry_across_mounts(&path)
            .map_err(|_| changed())?
            .ok_or_else(changed)?;
        let old = fstat(&self.userdata).map_err(|_| changed())?;
        let current_info = fstat(&current).map_err(|_| changed())?;
        if (old.st_dev, old.st_ino) != (current_info.st_dev, current_info.st_ino) {
            return Err(changed());
        }
        let folder = self.witness_folder(false)?;
        let Found::Plain(marker) = read_plain(&folder, witness, 1).map_err(|_| changed())? else {
            return Err(changed());
        };
        if !marker.bytes.is_empty()
            || marker.mode & 0o777 != 0o600
            || self
                .server
                .guest()
                .guest_ids(marker.uid, marker.gid)
                .map_err(|_| changed())?
                != (self.target.uid, self.target.gid)
        {
            return Err(changed());
        }
        let state = openat(
            &self.userdata,
            "engine.sqlite",
            OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|_| changed())?;
        let info = fstat(&state).map_err(|_| changed())?;
        if FileType::from_raw_mode(info.st_mode) != FileType::RegularFile {
            return Err(changed());
        }
        let digest = sha256(
            format!(
                "{}\0{}\0{}\0{witness}",
                self.target.environment_id, info.st_dev, info.st_ino
            )
            .as_bytes(),
        );
        Ok(format!("{witness}.{digest}"))
    }

    #[expect(
        clippy::fn_params_excessive_bools,
        reason = "The flags represent independent properties of the request"
    )]
    fn witness_folder(&self, create: bool) -> Result<OwnedFd, Failure> {
        let name = self.target.witness_folder.as_str();
        let ids = self
            .server
            .guest()
            .host_ids(crate::Ids {
                uid: self.target.uid,
                gid: self.target.gid,
                mode: 0o700,
            })
            .map_err(|_| changed())?;
        let created = if create {
            match mkdirat(&self.userdata, name, Mode::from_bits_truncate(0o700)) {
                Ok(()) => true,
                Err(rustix::io::Errno::EXIST) => false,
                Err(_) => return Err(changed()),
            }
        } else {
            false
        };
        let folder = openat(
            &self.userdata,
            name,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|_| changed())?;
        if created {
            fchown(
                &folder,
                Some(rustix::process::Uid::from_raw(ids.uid)),
                Some(rustix::process::Gid::from_raw(ids.gid)),
            )
            .map_err(|_| changed())?;
        }
        let info = fstat(&folder).map_err(|_| changed())?;
        if (info.st_uid, info.st_gid, info.st_mode & 0o777) != (ids.uid, ids.gid, ids.mode) {
            return Err(changed());
        }
        Ok(folder)
    }

    fn mark(&self, witness: &str) -> Result<String, Failure> {
        let folder = self.witness_folder(true)?;
        let marker = openat(
            &folder,
            witness,
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::from_bits_truncate(0o600),
        )
        .map_err(|_| changed())?;
        let ids = self
            .server
            .guest()
            .host_ids(crate::Ids {
                uid: self.target.uid,
                gid: self.target.gid,
                mode: 0o600,
            })
            .map_err(|_| changed())?;
        fchown(
            &marker,
            Some(rustix::process::Uid::from_raw(ids.uid)),
            Some(rustix::process::Gid::from_raw(ids.gid)),
        )
        .map_err(|_| changed())?;
        self.incarnation(witness)
    }

    #[expect(
        clippy::fn_params_excessive_bools,
        reason = "The flags represent independent properties of the request"
    )]
    pub(crate) fn with_session<T: Send>(
        &self,
        operate: bool,
        expected_incarnation: Option<&str>,
        call: impl FnOnce(&tokio::runtime::Runtime, Transport, &str, &str) -> Result<T, Failure> + Send,
    ) -> Result<(T, String), Failure> {
        let network = self.server.network().map_err(|_| changed())?;
        let mut args = vec!["auth", "session", "issue", "--scope", "orchestration:read"];
        if operate {
            args.extend(["--scope", "orchestration:operate"]);
        }
        args.extend(["--ttl", "1m", "--label", "guest request", "--json"]);
        let mut issued = self.server.json("conn.session.issue", &args)?;
        let witness = issued["sessionId"]
            .as_str()
            .filter(|id| guest_conn::uuid(id))
            .ok_or_else(failed)?
            .to_owned();
        let result = (|| {
            let Value::String(token) = issued["token"].take() else {
                return Err(failed());
            };
            let token = Zeroizing::new(token);
            if token.is_empty() || token.len() > 4096 || token.chars().any(char::is_control) {
                return Err(failed());
            }
            let incarnation = match expected_incarnation {
                Some(expected) => {
                    let marker = expected
                        .split_once('.')
                        .map(|(marker, _)| marker)
                        .filter(|marker| safe_leaf(marker))
                        .ok_or_else(changed)?;
                    let actual = self.incarnation(marker)?;
                    if actual != expected {
                        return Err(changed());
                    }
                    actual
                }
                None => self.mark(&witness)?,
            };
            let origin = self.origin.clone();
            let environment_id = self.target.environment_id.clone();
            let version = self.version.clone();
            let answer = in_guest(network, |runtime| {
                call(
                    runtime,
                    Transport::new(origin, token)?,
                    &environment_id,
                    &version,
                )
            })?;
            let marker = incarnation
                .split_once('.')
                .map(|(marker, _)| marker)
                .ok_or_else(changed)?;
            if self.incarnation(marker)? != incarnation {
                return Err(changed());
            }
            Ok((answer, incarnation))
        })();
        let revoked = self.server.revoke(&witness);
        result.and_then(|result| revoked.map(|()| result))
    }
}

pub(super) async fn inspect_descriptor(
    transport: &Transport,
    environment: &str,
    version: &str,
) -> Result<(), Failure> {
    let descriptor = transport
        .http(Method::GET, "/.well-known/t3/environment", false)
        .await
        .map_err(|_| changed())?;
    if descriptor["environmentId"].as_str() != Some(environment)
        || descriptor["serverVersion"].as_str() != Some(version)
    {
        return Err(changed());
    }
    Ok(())
}

/// Read the project and seal its provider catalogue for the signed recipient.
///
/// # Errors
/// Returns an error when the request or guest identity is invalid,
/// the project cannot be read, or its provider catalogue cannot be sealed.
pub fn guest_project_inspect(system: &impl System, input: &Value) -> Result<Value, Failure> {
    if !at::objects(input, &[&["server"]]) {
        return Err(invalid("server"));
    }
    let (value, at) = at::take(input)?;
    let at = at.ok_or_else(|| invalid("at is required"))?;
    let input: Input = serde_json::from_value(value).map_err(|_| invalid("Conn project input"))?;
    if !bounded(&input.workspace) || !orbit_executor_core::seal::contributory(&input.seal_to) {
        return Err(invalid("workspace"));
    }
    let server = ProjectServer::open(system, &at, &input.server)?;
    let workspace = &input.workspace;
    let ((project, providers), incarnation) = server.with_session(
        false,
        None,
        |runtime, mut transport, environment, version| {
            runtime.block_on(async {
                inspect_descriptor(&transport, environment, version).await?;
                let shell = transport
                    .rpc("orchestration.subscribeShell", &json!({}))
                    .await?;
                let project = shell["snapshot"]["projects"]
                    .as_array()
                    .and_then(|projects| {
                        projects.iter().find(|project| {
                            project["workspaceRoot"].as_str() == Some(workspace)
                                && project["archivedAt"].is_null()
                        })
                    })
                    .and_then(|project| project["id"].as_str())
                    .filter(|id| !id.is_empty() && id.len() <= 255)
                    .ok_or_else(|| {
                        Failure::new("conn.launch_workspace_failed", "the Conn project is absent")
                    })?;
                let config = transport.rpc("server.getConfig", &json!({})).await?;
                let providers = provider_catalog(&config, project)?;
                inspect_descriptor(&transport, environment, version).await?;
                Ok((project.to_owned(), providers))
            })
        },
    )?;
    let sealed = orbit_executor_core::seal::seal(&input.seal_to, providers.to_string().as_bytes())
        .map_err(|_| failed())?;
    Ok(
        json!({"environment_id": input.server.environment_id, "project_id": project, "incarnation": incarnation, "sealed_catalog": sealed}),
    )
}

fn provider_catalog(config: &Value, project: &str) -> Result<Value, Failure> {
    let settings = &config["settings"];
    let catalog = config["providers"].as_array().ok_or_else(failed)?;
    let providers: Vec<_> = catalog.iter().map(|provider| {
        let id = provider["instanceId"].as_str().ok_or_else(failed)?;
        let registered = &settings["providerInstances"][id];
        let adjusted = &settings["projectSettingsOverrides"][project]["providerInstances"][id];
        let models = provider["models"].as_array().ok_or_else(failed)?;
        let models: Vec<_> = models.iter().map(|model| json!({"slug": model["slug"], "isDefault": model["isDefault"], "isCustom": model["isCustom"]})).collect();
        Ok(json!({
            "instanceId": id, "driver": provider["driver"], "enabled": provider["enabled"], "status": provider["status"],
            "availability": provider["availability"], "models": models, "override_enabled": adjusted["enabled"],
            "configured_enabled": registered["enabled"], "configured_inner_enabled": registered["config"]["enabled"],
        }))
    }).collect::<Result<_, Failure>>()?;
    let default = &settings["defaultModelSelection"];
    let result = json!({"providers": providers, "defaultModelSelection": if default.is_null() { Value::Null } else {
        json!({"instanceId": default["instanceId"], "model": default["model"], "options": default["options"]})
    }});
    if result.to_string().len() > 40 * 1024 {
        return Err(failed());
    }
    Ok(result)
}
