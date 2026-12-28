//! Local images of the node's own Incus and the build containers that make them: a container launched from a remote
//! image, its status and configuration, a clean or forced state change, the container published as an image under one
//! alias in the same operation, and an alias pointed at an image in one request.
//!
//! Each change waits for its Incus operation within the caller's deadline. A change whose answer is lost or late can
//! still have happened, so callers read the result back ([`Local::image_alias`], [`Local::builder`]) before they act on
//! a failure.

use std::collections::BTreeMap;
use std::time::Instant;

use serde::Deserialize;
use serde_json::{json, Value};

use crate::api::{Answer, API_FAILED};
use crate::exec::{encoded, names};
use crate::read::encode;
use crate::{Failure, Local};

/// The `images:` remote the `incus` client knows by default.
const IMAGES_SERVER: &str = "https://images.linuxcontainers.org";
/// How Incus reads that server.
const IMAGES_PROTOCOL: &str = "simplestreams";

/// An image on a public simplestreams server, which Incus downloads and caches itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteImage {
    server: String,
    alias: String,
}

impl RemoteImage {
    /// Reads `images:<alias>`, as the `incus` client names an image of its default `images` remote.
    ///
    /// # Errors
    ///
    /// `incus.input_invalid` for another remote or an alias that is not one plain path.
    pub fn parse(name: &str) -> Result<Self, Failure> {
        name.strip_prefix("images:")
            .filter(|alias| {
                !alias.is_empty()
                    && alias.split('/').all(|part| {
                        !part.is_empty()
                            && part != "."
                            && part != ".."
                            && part
                                .bytes()
                                .all(|b| b.is_ascii_alphanumeric() || b"-._".contains(&b))
                    })
            })
            .map(|alias| Self {
                server: IMAGES_SERVER.to_owned(),
                alias: alias.to_owned(),
            })
            .ok_or_else(|| {
                Failure::new(
                    "incus.input_invalid",
                    format!("{name:?} is not an image of the images remote"),
                )
            })
    }

    /// Whether `image`, as Incus lists it, is its own cached download of exactly this image: the same server, protocol
    /// and alias, and no local alias. A field that is missing or of another shape makes it another image.
    #[must_use]
    pub fn is_cached_as(&self, image: &Value) -> bool {
        let source = &image["update_source"];
        image["cached"] == true
            && image.get("aliases").is_some_and(|aliases| {
                aliases.is_null() || aliases.as_array().is_some_and(Vec::is_empty)
            })
            && source["server"] == self.server.as_str()
            && source["protocol"] == IMAGES_PROTOCOL
            && source["alias"] == self.alias.as_str()
    }
}

/// The status and own configuration of one container, as Incus reports them.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[non_exhaustive]
pub struct Builder {
    /// Incus's status name, such as `Running` or `Stopped`.
    pub status: String,
    /// The container's own configuration keys, not its profiles'.
    #[serde(default)]
    pub config: BTreeMap<String, String>,
}

impl Builder {
    /// Whether the container is stopped, so its disk holds still.
    #[must_use]
    pub fn is_stopped(&self) -> bool {
        self.status == "Stopped"
    }
}

/// A state change of one container.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Power {
    /// Start it.
    Start,
    /// Shut it down cleanly and wait for that, as `incus stop` does.
    Stop,
    /// Kill it, as `incus stop --force` does.
    Kill,
}

/// Where an alias points.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AliasTarget {
    /// The image's fingerprint.
    pub fingerprint: String,
    etag: Option<String>,
}

/// Whether `fingerprint` is a whole SHA-256 fingerprint as Incus writes it.
fn fingerprint(fingerprint: &str) -> bool {
    fingerprint.len() == 64
        && fingerprint
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn alias_path(project: &str, alias: &str) -> Result<String, Failure> {
    crate::resources(&[project, alias])?;
    Ok(format!(
        "/1.0/images/aliases/{}?project={}",
        encode(alias),
        encoded(project)
    ))
}

impl Local {
    /// The image `alias` names in `project`, or `None` when the alias does not exist.
    ///
    /// # Errors
    ///
    /// `incus.input_invalid` for a name Incus would refuse, `incus.api_failed` for a refused read or a target that is not a
    /// fingerprint, `incus.operation_timeout` past the deadline.
    pub fn image_alias(
        &self,
        project: &str,
        alias: &str,
        deadline: Instant,
    ) -> Result<Option<AliasTarget>, Failure> {
        let path = alias_path(project, alias)?;
        let Some((entry, etag)) = self.query_tagged::<Value>(&path, deadline)? else {
            return Ok(None);
        };
        let target = entry["target"]
            .as_str()
            .filter(|target| fingerprint(target))
            .ok_or_else(|| Failure::new(API_FAILED, format!("GET {path}: no image target")))?;
        Ok(Some(AliasTarget {
            fingerprint: target.to_owned(),
            etag,
        }))
    }

    /// Whether the image `fingerprint` exists in `project`.
    ///
    /// # Errors
    ///
    /// `incus.input_invalid` for a fingerprint or project Incus would refuse, else as [`Local::query_optional`].
    pub fn image_exists(
        &self,
        project: &str,
        fingerprint: &str,
        deadline: Instant,
    ) -> Result<bool, Failure> {
        crate::resources(&[project])?;
        if !self::fingerprint(fingerprint) {
            return Err(Failure::new("incus.input_invalid", "image fingerprint"));
        }
        let path = format!("/1.0/images/{fingerprint}?project={}", encoded(project));
        Ok(self.query_optional::<Value>(&path, deadline)?.is_some())
    }

    /// Points `alias` in `project` at `fingerprint` and answers whether it moved. An existing alias moves in one `PUT` under
    /// the `ETag` of its read, so a create never finds it missing; only a missing alias is created. The alias is read back.
    ///
    /// # Errors
    ///
    /// `incus.input_invalid` for an invalid name or fingerprint, `incus.api_failed` for a refused write,
    /// `incus.not_converged` when the read-back names another image, `incus.operation_timeout` past the deadline.
    pub fn point_image_alias(
        &self,
        project: &str,
        alias: &str,
        fingerprint: &str,
        deadline: Instant,
    ) -> Result<bool, Failure> {
        if !self::fingerprint(fingerprint) {
            return Err(Failure::new("incus.input_invalid", "image fingerprint"));
        }
        let path = alias_path(project, alias)?;
        let held = self.image_alias(project, alias, deadline)?;
        if held
            .as_ref()
            .is_some_and(|held| held.fingerprint == fingerprint)
        {
            return Ok(false);
        }
        let written = match held {
            Some(held) => self.change(
                "PUT",
                &path,
                Some(&json!({"target": fingerprint, "description": ""})),
                held.etag.as_deref(),
                deadline,
            ),
            None => self.change(
                "POST",
                &format!("/1.0/images/aliases?project={}", encoded(project)),
                Some(&json!({"name": alias, "target": fingerprint, "description": ""})),
                None,
                deadline,
            ),
        };
        // A lost answer can hide a write that happened: the read-back decides.
        match self.image_alias(project, alias, deadline)? {
            Some(now) if now.fingerprint == fingerprint => Ok(true),
            _ => written.and(Err(crate::not_converged(&format!("image alias {alias}")))),
        }
    }

    /// The status and configuration of container `name`, or `None` when it does not exist.
    ///
    /// # Errors
    ///
    /// `incus.input_invalid` for an invalid name, else as [`Local::query_optional`].
    pub fn builder(
        &self,
        project: &str,
        name: &str,
        deadline: Instant,
    ) -> Result<Option<Builder>, Failure> {
        names(project, name)?;
        self.query_optional(
            &format!("/1.0/instances/{name}?project={}", encoded(project)),
            deadline,
        )
    }

    /// Creates container `name` in `project` from `source` with the project's `default` profile and `config`, then starts
    /// it.
    ///
    /// # Errors
    ///
    /// `incus.input_invalid` for an invalid name, `incus.api_failed` for a refused create or start,
    /// `incus.operation_timeout` past the deadline.
    pub fn launch(
        &self,
        project: &str,
        name: &str,
        source: &RemoteImage,
        config: &BTreeMap<String, String>,
        deadline: Instant,
    ) -> Result<(), Failure> {
        names(project, name)?;
        let body = json!({
            "name": name,
            "type": "container",
            "profiles": ["default"],
            "config": config,
            "source": {
                "type": "image",
                "mode": "pull",
                "server": source.server,
                "protocol": IMAGES_PROTOCOL,
                "alias": source.alias,
            },
        });
        self.change(
            "POST",
            &format!("/1.0/instances?project={}", encoded(project)),
            Some(&body),
            None,
            deadline,
        )?;
        self.power(project, name, Power::Start, deadline)
    }

    /// Changes the state of container `name` and waits for it.
    ///
    /// # Errors
    ///
    /// `incus.input_invalid` for an invalid name, `incus.api_failed` for a refused change, `incus.operation_timeout` past
    /// the deadline.
    pub fn power(
        &self,
        project: &str,
        name: &str,
        power: Power,
        deadline: Instant,
    ) -> Result<(), Failure> {
        names(project, name)?;
        let body = match power {
            Power::Start => json!({"action": "start", "timeout": -1, "force": false}),
            Power::Stop => json!({"action": "stop", "timeout": -1, "force": false}),
            Power::Kill => json!({"action": "stop", "timeout": -1, "force": true}),
        };
        self.change(
            "PUT",
            &format!("/1.0/instances/{name}/state?project={}", encoded(project)),
            Some(&body),
            None,
            deadline,
        )
    }

    /// Publishes container `name` as a new image of `project` that `alias` names, in one Incus operation, and answers its
    /// fingerprint. The `zstd` that every Instance host has compresses it: Incus's default `gzip` makes the publish take twice
    /// as long, and an uncompressed image is three times as large for no gain in time.
    ///
    /// # Errors
    ///
    /// `incus.input_invalid` for an invalid name, `incus.api_failed` for a refused or failed publish or an answer without a
    /// fingerprint, `incus.operation_timeout` past the deadline. The image can exist after any of these.
    pub fn publish_image(
        &self,
        project: &str,
        name: &str,
        alias: &str,
        deadline: Instant,
    ) -> Result<String, Failure> {
        names(project, name)?;
        crate::resources(&[alias])?;
        let path = format!("/1.0/images?project={}", encoded(project));
        let body = json!({
            "source": {"type": "instance", "name": name},
            "aliases": [{"name": alias, "description": ""}],
            "compression_algorithm": "zstd",
        });
        let server = self.server.until(deadline);
        let metadata = match server.request("POST", &path, Some(&body))? {
            Answer::Async(operation) => server.finished(&operation)?,
            answer => return Err(Failure::new(API_FAILED, format!("POST {path}: {answer:?}"))),
        };
        metadata["metadata"]["fingerprint"]
            .as_str()
            .filter(|found| fingerprint(found))
            .map(str::to_owned)
            .ok_or_else(|| Failure::new(API_FAILED, format!("POST {path}: no fingerprint")))
    }
}
