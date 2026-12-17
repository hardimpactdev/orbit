use std::fs;
use std::path::Path;

fn fnv1a_update(mut hash: u64, bytes: &[u8]) -> u64 {
    for &byte in bytes {
        hash = (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

fn main() {
    let dir = Path::new("database/migrations");
    println!("cargo::rerun-if-changed=database/migrations");

    let mut entries: Vec<(String, std::path::PathBuf)> = fs::read_dir(dir)
        .expect("read database/migrations directory")
        .map(|entry| entry.expect("read database/migrations entry").path())
        .filter(|path| path.is_file() && path.extension().is_some_and(|ext| ext == "rs"))
        .filter_map(|path| {
            let name = path
                .file_name()
                .and_then(|n| n.to_str())
                .expect("migration filename must be valid UTF-8")
                .to_owned();
            (!name.starts_with('.')).then_some((name, path))
        })
        .collect();
    entries.sort_by(|left, right| left.0.cmp(&right.0));

    // Deterministic content fingerprint for `laravel::db::Migrations::__new`.
    // Replaces `laravel::db::migrations!`'s `SystemTime::now() ^ process::id()` build stamp so
    // clean release builds are byte-reproducible while still invalidating test databases whenever
    // any migration file changes.
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for (name, path) in &entries {
        println!("cargo::rerun-if-changed=database/migrations/{name}");
        hash = fnv1a_update(hash, name.as_bytes());
        hash = fnv1a_update(hash, &[0]);
        let bytes = fs::read(path).expect("read migration file bytes");
        hash = fnv1a_update(hash, &bytes);
        hash = fnv1a_update(hash, &[0]);
    }

    println!("cargo::rustc-env=CONN_APP_DB_MIGRATIONS_FINGERPRINT={hash:016x}");
}
