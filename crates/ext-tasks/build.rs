//! Rebuilds the crate when a migration is added, so `migrations!` sees it.

fn main() {
    println!("cargo::rerun-if-changed=database/migrations");
    println!("cargo::rerun-if-changed=database/test_migrations");
}
