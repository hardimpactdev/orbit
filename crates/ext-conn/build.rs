//! Rebuilds the crate when a migration is added or removed, which `laravel::db::migrations!` cannot watch.

fn main() {
    println!("cargo::rerun-if-changed=database/migrations");
}
