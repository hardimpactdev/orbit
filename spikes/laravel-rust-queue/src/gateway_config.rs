/// The families selected for Rust in the shared Gateway configuration.
pub fn enabled_families() -> Vec<String> {
    std::env::var("ORBIT_RUST_FAMILIES")
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|family| !family.is_empty())
        .map(str::to_owned)
        .collect()
}
