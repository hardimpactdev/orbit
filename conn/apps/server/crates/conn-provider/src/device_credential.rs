//! The credential an agent session's shells run device commands with.

use crate::McpServer;

/// The variable an agent's processes carry their thread's device credential in. The command
/// `device_open` returns authenticates with it, so the command's text holds no secret.
pub const DEVICE_CREDENTIAL_ENV: &str = "CONN_DEVICE_CREDENTIAL";
const PREFIX: &str = "conn-device-";

/// The device credential of the agent session that holds `bearer` for `/mcp`. It leads to no
/// other tool: `/mcp` does not take it, and the bearer cannot be read back from it.
pub fn device_credential(bearer: &str) -> String {
    let digest = conn_support::hmac::hmac_sha256(bearer.as_bytes(), b"conn device command");
    format!("{PREFIX}{}", conn_support::hex::hex(&digest))
}

/// The value of [`DEVICE_CREDENTIAL_ENV`] for a session with `servers`; `None` without device
/// tools.
pub fn session_device_credential(servers: &[McpServer]) -> Option<String> {
    let server = servers.iter().find(|server| server.device_tools)?;
    let (_, value) = server
        .headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("authorization"))?;
    value.strip_prefix("Bearer ").map(device_credential)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::DesktopAccess;

    #[test]
    fn device_command_credential_is_the_sessions_own() {
        let server = |device_tools| McpServer {
            name: "conn".into(),
            url: "http://127.0.0.1:1/mcp".into(),
            headers: vec![("authorization".into(), "Bearer synthetic".into())],
            desktop: DesktopAccess::default(),
            device_tools,
        };
        assert_eq!(
            session_device_credential(&[server(false)]),
            None,
            "no devices"
        );
        let credential = session_device_credential(&[server(true)]).unwrap();
        assert_eq!(credential, device_credential("synthetic"));
        assert_ne!(credential, device_credential("other"));
        assert!(!credential.contains("synthetic"));
    }
}
