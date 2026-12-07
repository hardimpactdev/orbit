//! The websocket role's Reverb release: the pinned `orbit-reverb` checkout behind `/opt/<prefix>/websocket`.
//!
//! A release whose checkout is at the pinned ref, clean, with its autoloader, is kept. Otherwise, under the install
//! lock, the agent clones the ref into a new `release.<random>` folder as the websocket user, installs its Composer
//! packages and checks that `orbit:reverb:start` loads. Only then does it switch the link, restart a running Reverb
//! and wait for its listener. A Reverb that does not come back switches the link to the previous release and restarts
//! again. A failed or cut-off build never touches the link, so the previous release keeps serving; the next run
//! prunes what it left. The current and the previous release stay; older ones go.

use std::{
    fs,
    net::{SocketAddr, TcpStream},
    os::unix::fs::symlink,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

/// What the step needs; [`super::websocket::install`] fills it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Release {
    /// The link to the current release, `/opt/<prefix>/websocket`. Releases live in `<install>.releases`.
    pub install: String,
    /// The websocket user, who owns the releases and runs the build.
    pub user: String,
    pub repository: String,
    /// The pinned commit.
    pub reference: String,
    pub php: String,
    pub composer: String,
    /// Reverb's unit, restarted on a switch while it runs.
    pub unit: String,
    pub port: u16,
}

/// What a converge did.
#[derive(Debug, PartialEq, Eq)]
pub struct Outcome {
    pub changed: bool,
    /// Reverb was running and restarted on the new release.
    pub restarted: bool,
}

/// The node boundary: programs as the websocket user, systemd and the listener probe. Paths stay real files.
pub trait Host {
    /// Runs `program` as `user` with `env`; answers its standard error on failure.
    fn run(
        &mut self,
        user: &str,
        program: &str,
        args: &[&str],
        env: &[(&str, &str)],
    ) -> Result<(), String>;
    fn systemctl(&mut self, args: &[&str]) -> bool;
    /// Waits up to 30 seconds for a TCP listener on the loopback port.
    fn listening(&mut self, port: u16) -> bool;
}

pub struct Native;

impl Host for Native {
    fn run(
        &mut self,
        user: &str,
        program: &str,
        args: &[&str],
        env: &[(&str, &str)],
    ) -> Result<(), String> {
        let out = Command::new("runuser")
            .args(["-u", user, "--", program])
            .args(args)
            .envs(env.iter().copied())
            .stdin(Stdio::null())
            .output()
            .map_err(|e| format!("{program}: {e}"))?;
        if out.status.success() {
            Ok(())
        } else {
            Err(tail(&String::from_utf8_lossy(&out.stderr)))
        }
    }

    fn systemctl(&mut self, args: &[&str]) -> bool {
        Command::new("systemctl")
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }

    fn listening(&mut self, port: u16) -> bool {
        let end = Instant::now() + Duration::from_secs(30);
        let address = SocketAddr::from(([127, 0, 0, 1], port));
        loop {
            if TcpStream::connect_timeout(&address, Duration::from_secs(1)).is_ok() {
                return true;
            }
            if Instant::now() >= end {
                return false;
            }
            std::thread::sleep(Duration::from_millis(500));
        }
    }
}

/// The last 1000 characters of a program's standard error.
fn tail(stderr: &str) -> String {
    let start = stderr.char_indices().rev().nth(999).map_or(0, |(i, _)| i);
    stderr[start..].trim().to_owned()
}

fn random_name(prefix: &str) -> String {
    format!(
        "{prefix}.{}",
        &uuid::Uuid::new_v4().simple().to_string()[..16]
    )
}

fn releases(r: &Release) -> PathBuf {
    PathBuf::from(format!("{}.releases", r.install))
}

/// The release the link names, made absolute.
fn current(r: &Release) -> Option<PathBuf> {
    let install = Path::new(&r.install);
    let target = fs::read_link(install).ok()?;
    Some(match install.parent() {
        Some(parent) => parent.join(target),
        None => target,
    })
}

/// Whether `release` is complete at the pinned ref with no tracked change.
fn complete(release: &Path, reference: &str) -> bool {
    let git = |args: &[&str]| {
        Command::new("git")
            .arg("-C")
            .arg(release)
            .args(args)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .ok()
            .filter(|o| o.status.success())
    };
    release.join("vendor/autoload.php").is_file()
        && git(&["-c", "safe.directory=*", "rev-parse", "HEAD"])
            .is_some_and(|o| String::from_utf8_lossy(&o.stdout).trim() == reference)
        && git(&["-c", "safe.directory=*", "diff", "--quiet", "HEAD", "--"]).is_some()
}

/// Whether the link names a complete release at the pinned ref.
pub fn in_place(r: &Release) -> bool {
    current(r).is_some_and(|release| complete(&release, &r.reference))
}

/// Points the link at `release` with one rename.
fn switch(r: &Release, release: &Path) -> Result<(), String> {
    let install = Path::new(&r.install);
    let link = install.with_file_name(random_name(".orbit-current"));
    symlink(release, &link)
        .and_then(|()| fs::rename(&link, install))
        .map_err(|e| {
            let _ = fs::remove_file(&link);
            format!("switch {}: {e}", r.install)
        })
}

/// Removes every release except the ones in `keep`. Dot folders (the build's home) stay.
fn prune(releases: &Path, keep: &[&Path]) {
    for entry in fs::read_dir(releases).into_iter().flatten().flatten() {
        let path = entry.path();
        if !entry.file_name().to_string_lossy().starts_with('.') && !keep.contains(&path.as_path())
        {
            let _ = fs::remove_dir_all(&path);
        }
    }
}

/// Clones, installs and checks a release in `candidate`; the caller removes it when this fails.
fn prepare(host: &mut impl Host, r: &Release, candidate: &str, home: &str) -> Result<(), String> {
    let composer_home = format!("{home}/composer");
    let env = [("HOME", home), ("COMPOSER_HOME", composer_home.as_str())];
    let step = |name: &str, e: String| format!("reverb release {name}: {e}");
    host.run(
        &r.user,
        "git",
        &[
            "clone",
            "--quiet",
            "--no-checkout",
            "--",
            &r.repository,
            candidate,
        ],
        &env,
    )
    .map_err(|e| step("clone", e))?;
    host.run(
        &r.user,
        "git",
        &["-C", candidate, "fetch", "--quiet", "origin", &r.reference],
        &env,
    )
    .map_err(|e| step("fetch", e))?;
    host.run(
        &r.user,
        "git",
        &[
            "-C",
            candidate,
            "checkout",
            "--quiet",
            "--detach",
            "FETCH_HEAD",
        ],
        &env,
    )
    .map_err(|e| step("checkout", e))?;
    let working_dir = format!("--working-dir={candidate}");
    host.run(
        &r.user,
        &r.php,
        &[
            &r.composer,
            "install",
            "--no-dev",
            "--optimize-autoloader",
            "--no-interaction",
            "--no-progress",
            "--quiet",
            &working_dir,
        ],
        &env,
    )
    .map_err(|e| step("composer", e))?;
    let artisan = format!("{candidate}/artisan");
    host.run(
        &r.user,
        &r.php,
        &[&artisan, "orbit:reverb:start", "--help"],
        &env,
    )
    .map_err(|e| step("check", e))
}

/// Converges the release. The caller made `<install>.releases` and its `.home`, owned by the websocket user.
pub fn converge(host: &mut impl Host, r: &Release) -> Result<Outcome, String> {
    let releases = releases(r);
    let _lock = orbit_host::lock_exclusive(
        &orbit_host::NodeSystem::new(),
        &format!("{}.install.lock", r.install),
        orbit_host::LOCK_WAIT,
    )
    .map_err(|f| format!("{}: {}", f.code, f.detail))?;
    let previous = current(r);
    if let Some(previous) = &previous
        && complete(previous, &r.reference)
    {
        // Builds that were cut off before leave nothing behind.
        prune(&releases, &[previous]);
        return Ok(Outcome {
            changed: false,
            restarted: false,
        });
    }

    // The websocket user owns the releases folder and its `.home`, so `git clone` makes the candidate as that user.
    let home = releases.join(".home").to_string_lossy().into_owned();
    let candidate = releases.join(random_name("release"));
    let candidate_str = candidate.to_string_lossy().into_owned();
    if let Err(e) = prepare(host, r, &candidate_str, &home) {
        let _ = fs::remove_dir_all(&candidate);
        return Err(e);
    }

    // Every check passed: only now does the link change.
    let running = host.systemctl(&["is-active", "--quiet", &r.unit]);
    switch(r, &candidate)?;
    if running && !(host.systemctl(&["restart", &r.unit]) && host.listening(r.port)) {
        let Some(previous) = previous.filter(|p| p.is_dir()) else {
            return Err(format!(
                "{} did not serve on port {} after the switch, and no previous release is kept",
                r.unit, r.port
            ));
        };
        switch(r, &previous)?;
        let back = host.systemctl(&["restart", &r.unit]) && host.listening(r.port);
        let _ = fs::remove_dir_all(&candidate);
        return Err(format!(
            "{} did not serve on port {} on the new release; switched back to {}{}",
            r.unit,
            r.port,
            previous.display(),
            if back {
                ""
            } else {
                ", which does not serve either"
            }
        ));
    }
    let mut keep = vec![candidate.as_path()];
    keep.extend(previous.as_deref());
    prune(&releases, &keep);
    Ok(Outcome {
        changed: true,
        restarted: running,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    /// A local `orbit-reverb` with two commits, releases under a scratch install, and real programs: git, `sh` as
    /// PHP, and a Composer stand-in. systemd and the listener are faked.
    struct Sandbox {
        dir: tempfile::TempDir,
        commits: Vec<String>,
        host: Fake,
    }

    #[derive(Default)]
    struct Fake {
        /// Fail the program run with an argument that starts with this.
        fail: Option<&'static str>,
        running: bool,
        /// Listener answers, one per restart; empty means it listens.
        listens: Vec<bool>,
        systemctl: Vec<String>,
    }

    impl Host for Fake {
        fn run(
            &mut self,
            _user: &str,
            program: &str,
            args: &[&str],
            env: &[(&str, &str)],
        ) -> Result<(), String> {
            if let Some(fail) = self.fail
                && args.iter().any(|a| a.starts_with(fail))
            {
                return Err(format!("{fail} failed"));
            }
            let out = Command::new(program)
                .args(args)
                .envs(env.iter().copied())
                .output()
                .unwrap();
            if out.status.success() {
                Ok(())
            } else {
                Err(String::from_utf8_lossy(&out.stderr).into_owned())
            }
        }

        fn systemctl(&mut self, args: &[&str]) -> bool {
            self.systemctl.push(args.join(" "));
            match args[0] {
                "is-active" => self.running,
                _ => true,
            }
        }

        fn listening(&mut self, _: u16) -> bool {
            if self.listens.is_empty() {
                true
            } else {
                self.listens.remove(0)
            }
        }
    }

    impl Sandbox {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let repo = dir.path().join("repo");
            fs::create_dir(&repo).unwrap();
            let git = |args: &[&str]| {
                let out = Command::new("git")
                    .args(["-c", "user.name=t", "-c", "user.email=t@t", "-C"])
                    .arg(&repo)
                    .args(args)
                    .output()
                    .unwrap();
                assert!(out.status.success(), "{out:?}");
                String::from_utf8(out.stdout).unwrap().trim().to_owned()
            };
            git(&["init", "--quiet"]);
            let mut commits = Vec::new();
            for n in ["one", "two"] {
                // `sh artisan orbit:reverb:start --help` is the load check.
                fs::write(repo.join("artisan"), format!("# {n}\nexit 0\n")).unwrap();
                git(&["add", "artisan"]);
                git(&["commit", "--quiet", "-m", n]);
                commits.push(git(&["rev-parse", "HEAD"]));
            }
            // `sh composer install ... --working-dir=<release>` writes the autoloader.
            fs::write(
                dir.path().join("composer"),
                "for a; do case $a in --working-dir=*) d=${a#--working-dir=};; esac; done\n\
                 mkdir -p \"$d/vendor\" && echo '<?php' > \"$d/vendor/autoload.php\"\n",
            )
            .unwrap();
            fs::create_dir_all(dir.path().join("websocket.releases/.home")).unwrap();
            Self {
                dir,
                commits,
                host: Fake::default(),
            }
        }

        fn release(&self, commit: usize) -> Release {
            let p = |n: &str| self.dir.path().join(n).to_string_lossy().into_owned();
            Release {
                install: p("websocket"),
                user: "unused".into(),
                repository: p("repo"),
                reference: self.commits[commit].clone(),
                php: "sh".into(),
                composer: p("composer"),
                unit: "orbit-websocket.service".into(),
                port: 8790,
            }
        }

        fn converge(&mut self, commit: usize) -> Result<Outcome, String> {
            let r = self.release(commit);
            converge(&mut self.host, &r)
        }

        fn current(&self) -> PathBuf {
            current(&self.release(0)).expect("a current release")
        }

        fn releases(&self) -> Vec<PathBuf> {
            let mut all: Vec<_> = fs::read_dir(self.dir.path().join("websocket.releases"))
                .unwrap()
                .flatten()
                .filter(|e| !e.file_name().to_string_lossy().starts_with('.'))
                .map(|e| e.path())
                .collect();
            all.sort();
            all
        }
    }

    #[test]
    fn a_first_install_builds_checks_and_links_a_release() {
        let mut sb = Sandbox::new();
        let out = sb.converge(0).unwrap();
        assert_eq!(
            out,
            Outcome {
                changed: true,
                restarted: false
            }
        );
        let release = sb.current();
        assert!(complete(&release, &sb.commits[0]));
        assert_eq!(sb.releases(), [release]);
        // Reverb was not running, so the Service step starts it.
        assert_eq!(
            sb.host.systemctl,
            ["is-active --quiet orbit-websocket.service"]
        );
        // Again: kept, nothing runs.
        sb.host.systemctl.clear();
        assert_eq!(
            sb.converge(0).unwrap(),
            Outcome {
                changed: false,
                restarted: false
            }
        );
        assert!(sb.host.systemctl.is_empty());
    }

    #[test]
    fn an_upgrade_switches_restarts_and_keeps_the_previous_release() {
        let mut sb = Sandbox::new();
        sb.converge(0).unwrap();
        let first = sb.current();
        sb.host.running = true;
        let out = sb.converge(1).unwrap();
        assert_eq!(
            out,
            Outcome {
                changed: true,
                restarted: true
            }
        );
        let second = sb.current();
        assert!(complete(&second, &sb.commits[1]));
        let mut kept = vec![first.clone(), second.clone()];
        kept.sort();
        assert_eq!(sb.releases(), kept);
        assert!(
            sb.host
                .systemctl
                .contains(&"restart orbit-websocket.service".to_string())
        );
        // A third release drops the first.
        sb.converge(0).unwrap();
        assert!(!first.exists());
        assert!(second.exists());
    }

    #[test]
    fn a_failed_upgrade_leaves_the_previous_release_serving() {
        for fail in [
            "--no-checkout",
            "fetch",
            "--detach",
            "--working-dir",
            "--help",
        ] {
            let mut sb = Sandbox::new();
            sb.converge(0).unwrap();
            let running = sb.current();
            sb.host.running = true;
            sb.host.systemctl.clear();
            sb.host.fail = Some(fail);
            assert!(sb.converge(1).is_err(), "{fail}");
            assert_eq!(sb.current(), running, "{fail}");
            assert_eq!(sb.releases(), [running.clone()], "{fail}");
            // Reverb was never stopped or restarted.
            assert!(
                sb.host.systemctl.is_empty(),
                "{fail}: {:?}",
                sb.host.systemctl
            );
        }
    }

    #[test]
    fn an_interrupted_upgrade_leaves_the_previous_release_serving_and_the_next_run_finishes() {
        let mut sb = Sandbox::new();
        sb.converge(0).unwrap();
        let running = sb.current();
        // A run killed mid-clone: a half-made release folder that the link never named.
        let cut = sb
            .dir
            .path()
            .join("websocket.releases/release.00000000deadbeef");
        Command::new("git")
            .args(["init", "--quiet"])
            .arg(&cut)
            .status()
            .unwrap();
        assert_eq!(sb.current(), running);
        sb.converge(1).unwrap();
        let upgraded = sb.current();
        assert!(complete(&upgraded, &sb.commits[1]));
        assert!(!cut.exists());
        let mut kept = vec![running, upgraded];
        kept.sort();
        assert_eq!(sb.releases(), kept);
    }

    #[test]
    fn a_reverb_that_does_not_come_back_is_switched_back_to_the_previous_release() {
        let mut sb = Sandbox::new();
        sb.converge(0).unwrap();
        let running = sb.current();
        sb.host.running = true;
        sb.host.listens = vec![false, true];
        let err = sb.converge(1).unwrap_err();
        assert!(err.contains("switched back"), "{err}");
        assert_eq!(sb.current(), running);
        assert_eq!(sb.releases(), [running]);
        assert_eq!(
            sb.host
                .systemctl
                .iter()
                .filter(|c| *c == "restart orbit-websocket.service")
                .count(),
            2
        );
    }

    #[test]
    fn a_release_from_the_ref_named_layout_is_replaced_and_pruned() {
        // Releases were once `<releases>/<ref>`, built in place.
        let mut sb = Sandbox::new();
        let old = sb
            .dir
            .path()
            .join("websocket.releases")
            .join(&sb.commits[0]);
        fs::create_dir(&old).unwrap();
        symlink(&old, sb.dir.path().join("websocket")).unwrap();
        sb.converge(0).unwrap();
        assert_ne!(sb.current(), old);
        // The old folder is the previous release now; the next upgrade drops it.
        sb.converge(1).unwrap();
        assert!(!old.exists());
    }
}
