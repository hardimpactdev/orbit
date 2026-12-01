//! Prints the `ufw` fact the real Node agent would report for a UFW configuration copied out of a fixture's target, and
//! the digest PHP's RecordNodeFactAction stores with it, so a native proof can record the agent's report without running
//! the agent's observer loop (which needs systemd and a Gateway session). It decides nothing.
//!
//!   fx-ufw-fact DIR     DIR holds copies of the target's ufw.conf, user.rules and user6.rules; a missing file is absent
//!
//! Output, one line: `<sha256 digest> <fact JSON>`.
use sha2::{Digest, Sha256};

fn main() {
    let dir = std::env::args().nth(1).expect("usage: fx-ufw-fact DIR");
    let read = |name: &str| std::fs::read_to_string(format!("{dir}/{name}")).ok();
    // The agent reads exactly these files (orbit_agent::facts::UFW_CONF and UFW_RULES); only their directory differs.
    let rules: Vec<(Option<String>, &str)> = orbit_agent::facts::UFW_RULES
        .iter()
        .map(|(path, family)| (read(path.rsplit('/').next().unwrap_or(path)), *family))
        .collect();
    let conf = orbit_agent::facts::UFW_CONF.rsplit('/').next().unwrap_or_default();
    let data = orbit_agent::facts::ufw_data(read(conf).as_deref(), &rules);
    let encoded = serde_json::to_string(&data).expect("the fact serializes");
    // RecordNodeFactAction::digest(): sha256 of "ufw\0<subject>\0<json>", subject '' for ufw.
    let digest = hex::encode(Sha256::digest(format!("ufw\0\0{encoded}").as_bytes()));
    println!("{digest} {encoded}");
}
