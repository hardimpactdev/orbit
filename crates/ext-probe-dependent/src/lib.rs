//! A test-only extension that depends on the `probe` extension, to prove the dependency rules of the switch. The
//! Gateway registers it only in its tests.

use laravel::db::Migrations;
use orbit_extension::{EncryptedColumn, EncryptedTable, Extension, Registry};

/// The switch slug.
pub const SLUG: &str = "probe-dependent";

laravel::db::migrations!(fn probe_dependent_migrations = "database/migrations");

#[derive(Debug)]
struct ProbeDependent;

impl Extension for ProbeDependent {
    fn slug(&self) -> &'static str {
        SLUG
    }

    fn description(&self) -> &'static str {
        "A test extension that needs the probe extension."
    }

    fn dependencies(&self) -> &'static [&'static str] {
        &["probe"]
    }

    fn migrations(&self) -> Migrations {
        probe_dependent_migrations()
    }

    fn encrypted_tables(&self) -> &'static [EncryptedTable] {
        const {
            &[EncryptedTable::new(
                "probe_dependent_secrets",
                &[
                    EncryptedColumn::Text("secret"),
                    EncryptedColumn::Json("settings"),
                ],
            )]
        }
    }
}

/// Adds the extension to the Gateway's registry.
pub fn register(registry: &mut Registry) {
    registry.register(ProbeDependent);
}
