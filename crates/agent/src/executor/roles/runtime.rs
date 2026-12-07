//! The shared runtime folder that Instances mount: the static PHP build (with FrankenPHP)
//! and Composer, as Orbit builds `/opt/orbit-runtime` from its recipe.
//!
//! Layout: `<root>/<version>/{php/<php>/bin/{php,frankenphp},composer/composer.phar,bin/composer}`
//! and `<root>/current` pointing at the version. A version names its pins, so a new pin
//! builds a new version beside the old one and `current` flips to it.

use super::{Settings, Step, fetch, pins, script};

const BUILD: &str = include_str!("../../../../../node/scripts/runtime-build.sh");

/// app-dev uses the development folder, app-prod the production one (Orbit leaves the
/// `dev_only` tools out of it; slice 2 ships none of them, so both hold the same parts).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Flavor {
    Development,
    Production,
}

pub fn root(s: &Settings, flavor: Flavor) -> String {
    match flavor {
        Flavor::Development => format!("/opt/{}-runtime", s.prefix),
        Flavor::Production => format!("/opt/{}-production-runtime", s.prefix),
    }
}

/// The folder version: the first 12 characters of each part's SHA-256.
pub fn version() -> String {
    format!(
        "{}-{}",
        &pins::STATIC_PHP.sha256[..12],
        &pins::COMPOSER.sha256[..12]
    )
}

/// The PHP binary in the current runtime folder.
pub fn php(s: &Settings, flavor: Flavor) -> String {
    format!(
        "{}/current/php/{}/bin/php",
        root(s, flavor),
        pins::PHP_VERSION
    )
}

/// Composer in the current runtime folder.
pub fn composer(s: &Settings, flavor: Flavor) -> String {
    format!("{}/current/composer/composer.phar", root(s, flavor))
}

fn cache(s: &Settings) -> String {
    format!("{}/runtime-parts", s.cache())
}

fn cached(s: &Settings, sha256: &str) -> String {
    format!("{}/{sha256}", cache(s))
}

pub fn install(s: &Settings, flavor: Flavor) -> Vec<Step> {
    let root = root(s, flavor);
    let php = cached(s, pins::STATIC_PHP.sha256);
    let composer = cached(s, pins::COMPOSER.sha256);
    vec![
        Step::Packages(vec!["ca-certificates".into(), "curl".into()]),
        fetch(&pins::STATIC_PHP, php.clone()),
        fetch(&pins::COMPOSER, composer.clone()),
        script(
            "runtime-build",
            BUILD,
            vec![
                root.clone(),
                version(),
                php,
                pins::PHP_VERSION.into(),
                composer,
            ],
        ),
        Step::Link {
            path: format!("{root}/current"),
            target: version(),
        },
    ]
}

pub fn uninstall(s: &Settings, flavor: Flavor) -> Vec<Step> {
    vec![Step::Remove {
        path: root(s, flavor),
    }]
}

/// Removes the downloaded parts, once no runtime folder needs them.
pub fn uninstall_cache(s: &Settings) -> Vec<Step> {
    vec![Step::Remove { path: cache(s) }]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::executor::roles::tests::settings;

    #[test]
    fn folders_follow_orbit_names() {
        let s = settings("orbit-omega");
        assert_eq!(root(&s, Flavor::Development), "/opt/orbit-omega-runtime");
        assert_eq!(
            root(&s, Flavor::Production),
            "/opt/orbit-omega-production-runtime"
        );
        assert_eq!(
            php(&s, Flavor::Development),
            "/opt/orbit-omega-runtime/current/php/8.5/bin/php"
        );
    }

    #[test]
    fn install_builds_a_version_then_flips_current() {
        let s = settings("orbit");
        let steps = install(&s, Flavor::Development);
        let Some(Step::Script { name, args, .. }) = steps.get(3) else {
            panic!("{steps:?}")
        };
        assert_eq!(*name, "runtime-build");
        assert_eq!(args[0], "/opt/orbit-runtime");
        assert_eq!(args[1], "2fce2fdae702-c86ce603fe83");
        // The agent lives in its own folder: a runtime version never carries it.
        assert_eq!(args.len(), 5);
        assert!(!args.iter().any(|a| a.contains("orbit-agent")), "{args:?}");
        assert_eq!(
            steps.last(),
            Some(&Step::Link {
                path: "/opt/orbit-runtime/current".into(),
                target: "2fce2fdae702-c86ce603fe83".into(),
            })
        );
    }

    #[test]
    fn the_agent_folder_is_apart_from_the_runtime_folders() {
        let s = settings("orbit-omega");
        assert_eq!(s.agent_folder(), "/opt/orbit-omega-agent");
        assert_ne!(s.agent_folder(), root(&s, Flavor::Development));
    }
}
