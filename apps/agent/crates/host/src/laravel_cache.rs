//! Clear one Laravel application's configuration cache through its unprivileged account.

use std::path::Path;
use std::time::Duration;

use serde::Deserialize;
use serde_json::Value;

use crate::at::{self, At};
use crate::{bounded, invalid, parse, strings, Failure, System, NAME};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    application: String,
    php: String,
    user: String,
    timeout_seconds: u32,
}

/// Attempt the application's fixed `artisan config:clear` command as its guest account, including supplemental groups.
/// A missing PHP executable or artisan entry leaves the cache alone. A failing Artisan command is best effort.
///
/// # Errors
///
/// Invalid input, a root or missing account, an unavailable guest, or failure to inspect the two command paths.
pub fn laravel_config_clear(system: &impl System, raw: &Value) -> Result<u32, Failure> {
    let (body, at) = at::take(raw)?;
    let at = at.ok_or_else(|| invalid("a guest is required"))?;
    let input: Input = parse(&body)?;
    if !bounded(&input.application) || !bounded(&input.php) || !NAME.is_match(&input.user)
        || !(1..=30).contains(&input.timeout_seconds)
        || Path::new(&input.php).file_name().is_none_or(|name| name != "php")
    {
        return Err(invalid("application, php, user and timeout_seconds"));
    }

    let failed = || Failure::new("laravel.config_clear_failed", "cannot inspect the named guest application");
    let limit = Duration::from_secs(u64::from(input.timeout_seconds));
    at.running(&At::query_local(system, limit, &at.state()).map_err(|_| failed())?).map_err(|_| failed())?;
    let user = crate::account::user_in(system, &at, &input.user).map_err(|_| failed())?
        .filter(|user| user.uid != 0).ok_or_else(failed)?;
    let run = |program: &[&str]| {
        let account = [strings(&["/usr/sbin/runuser", "-u", &user.user, "--"]), strings(program)].concat();
        let mut argv = at.exec_local(limit, &account);
        argv.splice(4..4, strings(&["--cwd", &input.application]));
        system.exec_bounded(input.timeout_seconds, &argv, 8192)
    };
    for (flag, path) in [("-x", input.php.as_str()), ("-f", "artisan")] {
        match run(&["/usr/bin/test", flag, path]).map_err(|_| failed())?.code {
            Some(0) => {}
            Some(1) => return Ok(0),
            _ => return Err(failed()),
        }
    }
    let _ = run(&[&input.php, "artisan", "config:clear"]);
    Ok(0)
}
