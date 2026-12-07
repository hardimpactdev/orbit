//! `ping`: proves the agent answers, with the hostname and uptimes.

use chrono::Utc;
use serde_json::{Value, json};

use super::Context;

pub fn ping(ctx: &Context, _params: &Value) -> Result<Value, String> {
    Ok(json!({
        "hostname": hostname()?,
        "uptime_secs": system_uptime_secs(),
        "agent_uptime_secs": (Utc::now() - ctx.started_at).num_seconds(),
    }))
}

fn hostname() -> Result<String, String> {
    let mut buf = [0u8; 256];
    // SAFETY: buf is valid for buf.len() bytes; gethostname writes a NUL-terminated name into it.
    let rc = unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) };
    if rc != 0 {
        return Err(format!(
            "gethostname failed: {}",
            std::io::Error::last_os_error()
        ));
    }
    let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    Ok(String::from_utf8_lossy(&buf[..end]).into_owned())
}

/// Seconds since boot from /proc/uptime (Linux nodes); None elsewhere.
fn system_uptime_secs() -> Option<u64> {
    let raw = std::fs::read_to_string("/proc/uptime").ok()?;
    let secs: f64 = raw.split_whitespace().next()?.parse().ok()?;
    Some(secs as u64)
}
