//! Build one Phpactor index under the admitted user in a verified local guest.

use std::path::Path;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::at::{objects, At};
use crate::{bounded, invalid, parse, strings, Exit, Failure, System};

const QUERY: Duration = Duration::from_secs(10);
const MAX_BUILD_SECONDS: u32 = 600;
const MAX_TOOL_ANSWER: usize = 64 * 1024;
const FAILED: &str = "phpactor.index_failed";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    at: At,
    uid: u32,
    gid: u32,
    home: String,
    checkout: String,
    php: String,
    phpactor: String,
    /// Presence of this part marks a runtime that supplies Phpactor.
    phpactor_part: String,
    search_path: Vec<String>,
    seconds: u32,
}

/// The bounded index build outcome. The Gateway owns the fingerprint and the seed.
#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "index", rename_all = "snake_case")]
pub enum PhpactorIndex {
    /// The installed runtime predates Phpactor; nothing ran.
    Skipped,
    /// Phpactor built the requested index.
    Updated,
}

/// Runs only `phpactor index:build` with a fixed argv and an explicit, clean guest environment.
///
/// # Errors
/// Refuses malformed accounts, paths and deadlines, missing PHP, a broken Phpactor install, or a failed build.
pub fn phpactor_index_ensure(
    system: &impl System,
    input: &serde_json::Value,
) -> Result<PhpactorIndex, Failure> {
    if !objects(input, &[&["at"], &["at", "instance"]]) {
        return Err(invalid("the local guest must be an object"));
    }
    let input: Input = parse(input)?;
    if !input.valid() {
        return Err(invalid("guest Phpactor index"));
    }

    let failed = || Failure::new(FAILED, "the admitted guest or build could not be verified");
    let query = |argv: &[String]| At::query_local(system, QUERY, argv);
    let guest = input.at.guest_with(system, query).map_err(|_| failed())?;
    let still = || input.at.still_with(&guest, query).map_err(|_| failed());
    let inspect = |option, path| {
        still()?;
        let output = input.call(system, 5, &strings(&["/usr/bin/test", option, path]))?;
        match output.code {
            Some(0) => Ok(true),
            Some(1) => Ok(false),
            _ => Err(failed()),
        }
    };
    if !inspect("-f", &input.php)? || !inspect("-x", &input.php)? {
        return Err(Failure::new(
            FAILED,
            "the selected PHP executable is unavailable",
        ));
    }
    if !inspect("-L", &input.phpactor)?
        && !inspect("-e", &input.phpactor)?
        && !inspect("-e", &input.phpactor_part)?
    {
        still()?;
        return Ok(PhpactorIndex::Skipped);
    }
    if !inspect("-f", &input.phpactor)? || !inspect("-x", &input.phpactor)? {
        return Err(Failure::new(
            FAILED,
            "the runtime's Phpactor executable is unavailable",
        ));
    }

    let home = format!("HOME={}", input.home);
    let path = format!("PATH={}", input.search_path.join(":"));
    let limit = input.seconds.to_string();
    let build = strings(&[
        "/usr/bin/env",
        "--chdir",
        &input.checkout,
        &home,
        &path,
        "/usr/bin/timeout",
        "--kill-after=10",
        &limit,
        "/usr/bin/nice",
        "-n",
        "19",
        "/usr/bin/ionice",
        "-c",
        "3",
        &input.phpactor,
        "index:build",
        "--no-interaction",
        "--no-ansi",
    ]);
    still()?;
    let answer = input.call(system, input.seconds + 20, &build)?;
    still()?;
    match answer.code {
        Some(0) => Ok(PhpactorIndex::Updated),
        Some(124 | 137) => Err(Failure::new(
            "phpactor.index_timeout",
            "the index build exceeded its bound",
        )),
        _ => Err(Failure::new(FAILED, "Phpactor did not complete its index")),
    }
}

impl Input {
    fn valid(&self) -> bool {
        let named =
            |path: &str, name: &str| Path::new(path).file_name().is_some_and(|leaf| leaf == name);
        self.at.valid()
            && ![0, u32::MAX].contains(&self.uid)
            && ![0, u32::MAX].contains(&self.gid)
            && (1..=MAX_BUILD_SECONDS).contains(&self.seconds)
            && [
                &self.home,
                &self.checkout,
                &self.php,
                &self.phpactor,
                &self.phpactor_part,
            ]
            .into_iter()
            .all(|path| bounded(path))
            && named(&self.php, "php")
            && named(&self.phpactor, "phpactor")
            && !self.search_path.is_empty()
            && self.search_path.len() <= 16
            && self
                .search_path
                .iter()
                .all(|path| bounded(path) && !path.contains(':'))
            && Path::new(&self.php).parent() == Some(Path::new(&self.search_path[0]))
    }

    fn call(&self, system: &impl System, seconds: u32, argv: &[String]) -> Result<Exit, Failure> {
        let call = self.at.exec_account(
            Duration::from_secs(u64::from(seconds)),
            self.uid,
            self.gid,
            argv,
        );
        system
            .exec_bounded(seconds + 5, &call, MAX_TOOL_ANSWER)
            .map_err(|_| Failure::new(FAILED, "the bounded guest call gave no answer"))
    }
}
