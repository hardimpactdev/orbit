//! [`HardenedGit`]: one isolation recipe for every Git call on a repository whose content Orbit does not trust, such as a
//! task or preparation container's `/srv/workspace`, or a folder a GitHub push reads.
//!
//! The repository's own configuration, hooks and replace refs are content the guest controls. Each call therefore runs with
//! no global or system configuration, no home, no prompt, no replace objects, `GIT_ALLOW_PROTOCOL=` (empty) so repository
//! `protocol.<name>.allow=always` entries cannot override `-c protocol.allow=never`, and fixed `-c` settings that override
//! every repository setting able to start a program or reach a transport. A caller that needs one transport (an HTTPS push,
//! a bundle fetch) sets `GIT_ALLOW_PROTOCOL=<name>` in the environment and adds `protocol.<name>.allow=always` after
//! [`HardenedGit::FIXED_CONFIG`].

/// The isolation recipe: environment, global options, fixed settings and a shell function for guest scripts.
#[derive(Debug, Clone, Copy)]
pub struct HardenedGit;

impl HardenedGit {
    /// Git's absolute path; no `PATH` lookup picks another binary.
    pub const BINARY: &'static str = "/usr/bin/git";

    /// The whole environment of a call. `HOME` and both configuration variables keep every global and system file out;
    /// `GIT_NO_REPLACE_OBJECTS` keeps a planted `refs/replace/*` from rewriting what an object id means;
    /// `GIT_ALLOW_PROTOCOL=` disables every transport at the environment layer so `.git/config` `[protocol "<name>"]
    /// allow = always` cannot bypass `-c protocol.allow=never`.
    pub const ENV: [(&'static str, &'static str); 9] = [
        ("PATH", "/usr/bin:/bin"),
        ("HOME", "/nonexistent"),
        ("LC_ALL", "C"),
        ("GIT_CONFIG_GLOBAL", "/dev/null"),
        ("GIT_CONFIG_NOSYSTEM", "1"),
        ("GIT_TERMINAL_PROMPT", "0"),
        ("GIT_ASKPASS", "/bin/false"),
        ("GIT_NO_REPLACE_OBJECTS", "1"),
        ("GIT_ALLOW_PROTOCOL", ""),
    ];

    /// Options before the subcommand: a read never takes or writes an optional lock, and replace refs are ignored.
    pub const GLOBAL_OPTIONS: [&'static str; 2] = ["--no-optional-locks", "--no-replace-objects"];

    /// Settings every call takes, each as one `-c` value: no hook, no filesystem monitor, no program Git could start for a
    /// credential, diff, pager, proxy, alternate refs or SSH, no untracked cache to write, no bundle URI, no submodule
    /// recursion and no remote protocol. A caller that needs one transport sets `GIT_ALLOW_PROTOCOL=<name>` and adds
    /// `protocol.<name>.allow=always` after these.
    pub const FIXED_CONFIG: [&'static str; 16] = [
        "core.hooksPath=/dev/null",
        "core.fsmonitor=false",
        "core.untrackedCache=false",
        "core.pager=cat",
        "core.sshCommand=/bin/false",
        "core.askPass=/bin/false",
        "diff.external=",
        "credential.helper=",
        "protocol.allow=never",
        "http.followRedirects=false",
        "submodule.recurse=false",
        "fetch.recurseSubmodules=false",
        "fetch.bundleURI=",
        "transfer.bundleURI=false",
        "core.alternateRefsCommand=",
        "core.gitProxy=",
    ];

    /// The argument list of one call: [`Self::BINARY`], [`Self::GLOBAL_OPTIONS`], each [`Self::FIXED_CONFIG`] and then each
    /// of `config` as `-c`, then `args` as given.
    #[must_use]
    pub fn argv(config: &[&str], args: &[&str]) -> Vec<String> {
        let mut call = vec![Self::BINARY.to_owned()];
        call.extend(Self::options(config));
        call.extend(args.iter().map(|arg| (*arg).to_owned()));
        call
    }

    /// [`Self::argv`] without the binary or the subcommand: the global options and every `-c` pair.
    #[must_use]
    pub fn options(config: &[&str]) -> Vec<String> {
        let mut options: Vec<String> = Self::GLOBAL_OPTIONS
            .iter()
            .map(|option| (*option).to_owned())
            .collect();
        for setting in Self::FIXED_CONFIG.iter().chain(config) {
            options.push("-c".to_owned());
            options.push((*setting).to_owned());
        }
        options
    }

    /// [`Self::ENV`] as `KEY=value` words, for `/usr/bin/env -i`.
    #[must_use]
    pub fn env_assignments() -> Vec<String> {
        Self::ENV
            .iter()
            .map(|(key, value)| format!("{key}={value}"))
            .collect()
    }

    /// POSIX shell helpers for guest scripts:
    /// - `orbit_git <args>` runs [`Self::BINARY`] in exactly [`Self::ENV`] (`GIT_ALLOW_PROTOCOL=`) with
    ///   [`Self::GLOBAL_OPTIONS`] and [`Self::FIXED_CONFIG`], on the repository at `$PWD/.git` with `$PWD` as its work
    ///   tree, so a repository's `core.worktree` cannot point the call at another folder.
    /// - `orbit_git_with_protocol <proto> <args>` enables only `<proto>` via both `GIT_ALLOW_PROTOCOL=<proto>` and
    ///   `-c protocol.<proto>.allow=always`.
    ///
    /// Prepend it to a script; [`Self::script`] does that.
    pub const SHELL_PREAMBLE: &'static str = r#"_orbit_git_exec() {
  _orbit_proto=$1
  shift
  /usr/bin/env -i PATH=/usr/bin:/bin HOME=/nonexistent LC_ALL=C GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1 \
    GIT_TERMINAL_PROMPT=0 GIT_ASKPASS=/bin/false GIT_NO_REPLACE_OBJECTS=1 "GIT_ALLOW_PROTOCOL=$_orbit_proto" \
    /usr/bin/git --no-optional-locks --no-replace-objects \
    -c core.hooksPath=/dev/null -c core.fsmonitor=false -c core.untrackedCache=false \
    -c core.pager=cat -c core.sshCommand=/bin/false -c core.askPass=/bin/false -c diff.external= -c credential.helper= \
    -c protocol.allow=never -c http.followRedirects=false -c submodule.recurse=false -c fetch.recurseSubmodules=false \
    -c fetch.bundleURI= -c transfer.bundleURI=false -c core.alternateRefsCommand= -c core.gitProxy= \
    --git-dir="$PWD/.git" --work-tree="$PWD" "$@"
}
orbit_git() {
  _orbit_git_exec "" "$@"
}
orbit_git_with_protocol() {
  _orbit_proto=$1
  shift
  _orbit_git_exec "$_orbit_proto" -c "protocol.${_orbit_proto}.allow=always" "$@"
}
"#;

    /// `body` with [`Self::SHELL_PREAMBLE`] before it.
    #[must_use]
    pub fn script(body: &str) -> String {
        format!("{}{body}", Self::SHELL_PREAMBLE)
    }
}

#[cfg(test)]
mod tests {
    use super::HardenedGit;

    #[test]
    fn the_shell_preamble_spells_the_same_environment_options_and_settings() {
        let preamble = HardenedGit::SHELL_PREAMBLE.replace("\\\n", " ");
        let words: Vec<&str> = preamble.split_whitespace().collect();
        let call = words
            .iter()
            .position(|word| *word == "/usr/bin/env")
            .expect("the preamble runs env");
        let mut expected = vec!["/usr/bin/env".to_owned(), "-i".to_owned()];
        expected.extend(HardenedGit::env_assignments().into_iter().map(|entry| {
            if entry == "GIT_ALLOW_PROTOCOL=" {
                "\"GIT_ALLOW_PROTOCOL=$_orbit_proto\"".to_owned()
            } else {
                entry
            }
        }));
        expected.extend(HardenedGit::argv(&[], &[]));
        expected.extend(
            ["--git-dir=\"$PWD/.git\"", "--work-tree=\"$PWD\"", "\"$@\""].map(str::to_owned),
        );
        assert_eq!(&words[call..call + expected.len()], expected.as_slice());
    }

    #[test]
    fn argv_puts_the_fixed_settings_before_the_callers_and_the_arguments_last() {
        let argv = HardenedGit::argv(&["protocol.https.allow=always"], &["push", "--", "origin"]);
        assert_eq!(argv[0], "/usr/bin/git");
        assert_eq!(&argv[1..3], ["--no-optional-locks", "--no-replace-objects"]);
        let fixed = HardenedGit::FIXED_CONFIG.len() * 2;
        assert_eq!(
            argv[3 + fixed..3 + fixed + 2],
            ["-c", "protocol.https.allow=always"]
        );
        assert_eq!(argv[argv.len() - 3..], ["push", "--", "origin"]);
        for setting in HardenedGit::FIXED_CONFIG {
            assert!(
                argv.windows(2).any(|pair| pair == ["-c", setting]),
                "{setting}"
            );
        }
        assert!(HardenedGit::ENV.contains(&("GIT_NO_REPLACE_OBJECTS", "1")));
        assert!(HardenedGit::ENV.contains(&("GIT_ALLOW_PROTOCOL", "")));
        for setting in [
            "fetch.bundleURI=",
            "transfer.bundleURI=false",
            "core.alternateRefsCommand=",
            "core.gitProxy=",
        ] {
            assert!(
                HardenedGit::FIXED_CONFIG.contains(&setting),
                "missing fixed setting {setting}"
            );
        }
    }

    #[test]
    fn git_allow_protocol_blocks_ext_protocol_override_in_repo_config() {
        use std::process::Command;

        let dir = tempfile::tempdir().expect("tempdir");
        let src = dir.path().join("src");
        let dst = dir.path().join("dst");
        let marker = dir.path().join("ext-ran");
        let bundle = dir.path().join("r.bundle");
        std::fs::create_dir(&src).expect("src");
        std::fs::create_dir(&dst).expect("dst");

        let git = |cwd: &std::path::Path, args: &[&str]| {
            let out = Command::new(HardenedGit::BINARY)
                .current_dir(cwd)
                .args(args)
                .output()
                .expect("run git");
            assert!(
                out.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        git(&src, &["init", "-q", "-b", "main"]);
        std::fs::write(src.join("a"), "hi\n").expect("write");
        git(&src, &["add", "a"]);
        git(
            &src,
            &[
                "-c",
                "user.name=Orbit",
                "-c",
                "user.email=test@orbit.test",
                "commit",
                "-qm",
                "init",
            ],
        );
        git(
            &src,
            &[
                "bundle",
                "create",
                "-q",
                bundle.to_str().expect("bundle path"),
                "HEAD",
            ],
        );
        git(&dst, &["init", "-q"]);
        git(&dst, &["config", "protocol.ext.allow", "always"]);
        let ext_key = format!("url.ext::touch {} #.insteadOf", marker.display());
        git(
            &dst,
            &["config", &ext_key, bundle.to_str().expect("bundle")],
        );

        // Even with `orbit_git_with_protocol file`, GIT_ALLOW_PROTOCOL=file blocks `.git/config` `protocol.ext.allow=always`.
        let script = HardenedGit::script("orbit_git_with_protocol file fetch -q \"$1\" HEAD");
        let out = Command::new("/bin/sh")
            .current_dir(&dst)
            .args(["-ec", &script, "sh", bundle.to_str().expect("bundle")])
            .output()
            .expect("run fetch");
        assert!(!out.status.success(), "ext protocol override must fail");
        assert!(!marker.exists(), "ext protocol command executed!");
    }
}
