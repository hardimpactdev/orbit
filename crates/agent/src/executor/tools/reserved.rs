//! The apt packages no Tool may install, update, adopt or remove.
//!
//! - **Role-owned** (`tool.package_role_owned`): what a node role's steps install, from the role definitions themselves
//!   ([`roles::packages`]), for every role, as Orbit reserves them whichever roles a node holds (`ReservesRolePackages`).
//! - **Protected** (`tool.package_protected`): what the host needs, Orbit's `ToolPackageProtection` for apt: the node bootstrap
//!   packages (`NodeBootstrapPackageCatalog::forNode`), each Orbit role's bootstrap packages (`forRole`), `openssh-server`,
//!   `wireguard-tools`, `conn-server`, `docker-ce`, the queue package (`valkey-server`), the recipe's Git package, the PHP
//!   rollback tool (`dpkg-repack`) and the Incus packages.
//!
//! A package in both is role-owned. The observer reports the set in the node state, so the Gateway refuses at admission; the
//! Tool actions refuse it again on the node.

use std::collections::BTreeMap;

use orbit_proto::state::{PROTECTED, ROLE_OWNED};

use super::ToolError;
use crate::executor::roles::{self, Settings};

/// Orbit's protected apt packages (hardimpactdev/orbit `main`, `ToolPackageProtection::forNode`).
pub const HOST_PROTECTED: &[&str] = &[
    // NodeBootstrapPackageCatalog::forNode
    "ca-certificates",
    "curl",
    "gnupg",
    "libnss-resolve",
    "openssh-client",
    "sudo",
    "ufw",
    "wireguard",
    // ToolPackageProtection's fixed list, the queue package, the recipe's Git package and the PHP rollback tool.
    "openssh-server",
    "wireguard-tools",
    "conn-server",
    "docker-ce",
    "valkey-server",
    "git",
    "dpkg-repack",
    // NodeBootstrapPackageCatalog::forRole, every role.
    "caddy",
    "logrotate",
    "bind9-dnsutils",
    "dnsmasq",
    "openssl",
    "jq",
    "python3-venv",
    "acl",
    "attr",
    "composer",
    "docker.io",
    "php-curl",
    "php-xml",
    "unzip",
    // RecipeLoader::IncusPackages
    "incus",
    "incus-base",
    "incus-client",
];

/// Package → refusal code.
pub type Reserved = BTreeMap<String, &'static str>;

/// Every reserved package with its code.
pub fn reserved(s: &Settings) -> Reserved {
    let effective = s.effective();
    let s = &effective;
    let mut out: Reserved = HOST_PROTECTED
        .iter()
        .map(|p| ((*p).to_owned(), PROTECTED))
        .collect();
    for role in orbit_proto::ROLES {
        for package in roles::packages(role, s) {
            out.insert(package, ROLE_OWNED);
        }
    }
    out
}

/// The refusal of a Tool write to `package`, when it is reserved.
pub fn check(reserved: &Reserved, package: &str) -> Result<(), ToolError> {
    match reserved.get(package) {
        Some(&code) if code == ROLE_OWNED => Err(ToolError::new(
            code,
            format!("{package} belongs to a node role; Tools never write it"),
        )),
        Some(&code) => Err(ToolError::new(
            code,
            format!("{package} is protected on Orbit hosts; Tools never write it"),
        )),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::executor::roles::tests::settings;

    #[test]
    fn role_packages_are_role_owned_and_the_rest_of_orbit_list_protected() {
        let r = reserved(&settings("orbit"));
        for p in [
            "caddy",
            "docker.io",
            "docker-ce",
            "wireguard-tools",
            "incus-base",
            "git",
            "curl",
        ] {
            assert_eq!(r.get(p), Some(&ROLE_OWNED), "{p}");
        }
        for p in [
            "openssh-server",
            "sudo",
            "ufw",
            "valkey-server",
            "jq",
            "incus",
            "conn-server",
        ] {
            assert_eq!(r.get(p), Some(&PROTECTED), "{p}");
        }
        assert!(!r.contains_key("ripgrep"));
        assert_eq!(check(&r, "caddy").unwrap_err().code, ROLE_OWNED);
        assert_eq!(check(&r, "sudo").unwrap_err().code, PROTECTED);
        assert!(check(&r, "ripgrep").is_ok());
    }
}
