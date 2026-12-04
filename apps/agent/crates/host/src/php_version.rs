//! Read a guest PHP CLI version without exposing tool diagnostics or configuration.

use std::path::Path;
use std::sync::LazyLock;
use std::time::Duration;

use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::at::{objects, At};
use crate::{bounded, invalid, parse, strings, Failure, System};

const QUERY: Duration = Duration::from_secs(5);
const MAX_REPLY: usize = 8 * 1024;
static BANNER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^PHP ([0-9]+\.[0-9]+\.[0-9]+(?:[A-Za-z0-9+.-]*)) \(cli\)(?: |$)")
        .expect("valid PHP banner pattern")
});

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    at: At,
    php: String,
    home: String,
    uid: u32,
    gid: u32,
}

/// Version from the CLI banner of the nominated executable.
#[derive(Debug, Serialize)]
pub struct PhpVersion {
    version: String,
}

/// Run a single fixed `php -v` as a non-root account in a verified local guest.
///
/// # Errors
/// Refuses malformed inputs, a stale guest, command failure, timeout, or an invalid PHP CLI banner.
pub fn php_version_read(
    system: &impl System,
    input: &serde_json::Value,
) -> Result<PhpVersion, Failure> {
    if !objects(input, &[&["at"], &["at", "instance"]]) {
        return Err(invalid("the local guest must be an object"));
    }
    let input: Input = parse(input)?;
    if !input.at.valid()
        || !bounded(&input.php)
        || !bounded(&input.home)
        || Path::new(&input.php)
            .file_name()
            .is_none_or(|name| name != "php")
        || [0, u32::MAX].contains(&input.uid)
        || [0, u32::MAX].contains(&input.gid)
    {
        return Err(invalid("guest PHP CLI version"));
    }
    let failed = || {
        Failure::new(
            "php.version_unavailable",
            "the guest PHP CLI version could not be verified",
        )
    };
    let query = |argv: &[String]| At::query_local(system, QUERY, argv);
    let guest = input.at.guest_with(system, query).map_err(|_| failed())?;
    let argv = input.at.exec_local(
        QUERY,
        &strings(&[
            "/usr/bin/setpriv",
            "--reuid",
            &input.uid.to_string(),
            "--regid",
            &input.gid.to_string(),
            "--init-groups",
            "--",
            "/usr/bin/env",
            "-i",
            &format!("HOME={}", input.home),
            "LC_ALL=C",
            &input.php,
            "-v",
        ]),
    );
    input.at.still_with(&guest, query).map_err(|_| failed())?;
    let output = system
        .exec_bounded(6, &argv, MAX_REPLY)
        .map_err(|_| failed())?;
    if output.code != Some(0) {
        return Err(failed());
    }
    input.at.still_with(&guest, query).map_err(|_| failed())?;
    let line = std::str::from_utf8(&output.stdout)
        .ok()
        .and_then(|output| output.lines().next())
        .ok_or_else(failed)?;
    let version = BANNER
        .captures(line)
        .and_then(|matched| matched.get(1))
        .ok_or_else(failed)?;
    Ok(PhpVersion {
        version: version.as_str().to_owned(),
    })
}
