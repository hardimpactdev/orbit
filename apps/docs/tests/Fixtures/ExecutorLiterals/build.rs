//! A build script is production Rust of its crate.

fn main() {
    println!("cargo:rustc-env=SETTINGS=/etc/orbit/build");
}
