//! [`HardenedGit`]: one isolation recipe for every Git call on a repository whose content Orbit does not trust, such as a
//! task or preparation container's `/srv/workspace`, or a folder a GitHub push reads.
//!
//! The repository's own configuration, hooks and replace refs are content the guest controls. Each call therefore runs with
//! no global or system configuration, no home, no prompt, no replace objects, and with fixed `-c` settings that override
//! every repository setting able to start a program or reach a transport. A caller that needs one transport (an HTTPS push,
//! a bundle fetch) adds its own `protocol.<name>.allow=always` after [`HardenedGit::FIXED_CONFIG`].

/// The isolation recipe: environment, global options, fixed settings and a shell function for guest scripts.
#[derive(Debug, Clone, Copy)]
pub struct HardenedGit;

impl HardenedGit {
    /// Git's absolute path; no `PATH` lookup picks another binary.
    pub const BINARY: &'static str = "/usr/bin/git";

    /// The whole environment of a call. `HOME` and both configuration variables keep every global and system file out;
    /// `GIT_NO_REPLACE_OBJECTS` keeps a planted `refs/replace/*` from rewriting what an object id means.
    pub const ENV: [(&'static str, &'static str); 8] = [
        ("PATH", "/usr/bin:/bin"),
        ("HOME", "/nonexistent"),
        ("LC_ALL", "C"),
        ("GIT_CONFIG_GLOBAL", "/dev/null"),
        ("GIT_CONFIG_NOSYSTEM", "1"),
        ("GIT_TERMINAL_PROMPT", "0"),
        ("GIT_ASKPASS", "/bin/false"),
        ("GIT_NO_REPLACE_OBJECTS", "1"),
    ];

    /// Options before the subcommand: a read never takes or writes an optional lock, and replace refs are ignored.
    pub const GLOBAL_OPTIONS: [&'static str; 2] = ["--no-optional-locks", "--no-replace-objects"];

    /// Settings every call takes, each as one `-c` value: no hook, no filesystem monitor, no program Git could start for a
    /// credential, diff, pager or SSH, no untracked cache to write, no submodule recursion and no remote protocol. A
    /// caller adds the one protocol it needs after these.
    pub const FIXED_CONFIG: [&'static str; 12] = [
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

    /// A POSIX shell function for guest scripts: `orbit_git <args>` runs [`Self::BINARY`] in exactly [`Self::ENV`] with
    /// [`Self::GLOBAL_OPTIONS`] and [`Self::FIXED_CONFIG`], on the repository at `$PWD/.git` with `$PWD` as its work tree,
    /// so a repository's `core.worktree` cannot point the call at another folder. Arguments may start with more `-c`
    /// settings (a transport the script needs), which come after the fixed ones. Prepend it to a script; [`Self::script`]
    /// does that.
    pub const SHELL_PREAMBLE: &'static str = r#"orbit_git() {
  /usr/bin/env -i PATH=/usr/bin:/bin HOME=/nonexistent LC_ALL=C GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1 \
    GIT_TERMINAL_PROMPT=0 GIT_ASKPASS=/bin/false GIT_NO_REPLACE_OBJECTS=1 \
    /usr/bin/git --no-optional-locks --no-replace-objects \
    -c core.hooksPath=/dev/null -c core.fsmonitor=false -c core.untrackedCache=false \
    -c core.pager=cat -c core.sshCommand=/bin/false -c core.askPass=/bin/false -c diff.external= -c credential.helper= \
    -c protocol.allow=never -c http.followRedirects=false -c submodule.recurse=false -c fetch.recurseSubmodules=false \
    --git-dir="$PWD/.git" --work-tree="$PWD" "$@"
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
        expected.extend(HardenedGit::env_assignments());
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
    }
}
