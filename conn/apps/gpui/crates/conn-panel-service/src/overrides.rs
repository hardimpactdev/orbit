//! Test overrides and the build channel that allows them.
//!
//! A development build lets its tests point a session's MCP host at another saved-servers file
//! ([`SessionConfig::mcp_store_path`]) and the Nodes relay at another gateway, plain `http` on
//! loopback included ([`NodesOverrides`]). A release build (`CONN_WEB_OFFICIAL_RELEASE=1`, so
//! [`AppChannel::for_build`] is [`AppChannel::Release`]) refuses each, failing closed at run
//! time: a session that names an MCP store is refused, and a service started with a gateway
//! override does not start. It uses the desktop's own store and the Orbit gateway only.

use conn_panel_service_proto::SessionConfig;
use conn_web::AppChannel;
use std::path::PathBuf;
use thiserror::Error;

/// The gateway the Nodes relay reads `GET /api/v1/nodes` from.
pub const ORBIT_NODES_URL: &str = "https://gateway.orbit/api/v1/nodes";

/// An override this build refuses.
#[derive(Clone, Debug, PartialEq, Eq, Error)]
#[error("{0} is a test override, which a release build refuses")]
pub struct OverrideRefused(pub &'static str);

/// The Nodes relay's endpoints.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NodesOverrides {
    /// Where the relay reads the Nodes list.
    pub nodes_url: String,
}

impl Default for NodesOverrides {
    fn default() -> Self {
        Self {
            nodes_url: ORBIT_NODES_URL.to_owned(),
        }
    }
}

impl NodesOverrides {
    /// The relay's endpoints with the Nodes list read from `url` (`--test-nodes-url`), in a
    /// build of `channel`.
    ///
    /// # Errors
    ///
    /// [`OverrideRefused`] in a release build, or for a URL that is neither `https` nor
    /// loopback `http`.
    pub fn with_nodes_url(channel: AppChannel, url: &str) -> Result<Self, OverrideRefused> {
        if channel == AppChannel::Release {
            return Err(OverrideRefused("the Nodes gateway"));
        }
        let parsed = url::Url::parse(url).map_err(|_| OverrideRefused("the Nodes gateway"))?;
        let loopback = matches!(
            parsed.host(),
            Some(url::Host::Ipv4(ip)) if ip.is_loopback()
        );
        match parsed.scheme() {
            "https" => {}
            "http" if loopback => {}
            _ => return Err(OverrideRefused("the Nodes gateway")),
        }
        Ok(Self {
            nodes_url: url.to_owned(),
        })
    }

    /// [`Self::with_nodes_url`] for this build's channel.
    ///
    /// # Errors
    ///
    /// As [`Self::with_nodes_url`].
    pub fn for_build(url: &str) -> Result<Self, OverrideRefused> {
        Self::with_nodes_url(AppChannel::for_build(), url)
    }
}

/// The saved MCP servers file a session's host uses, in a build of `channel`: the session's
/// own file in a development build, else the desktop's store; `None` when there is none.
///
/// # Errors
///
/// [`OverrideRefused`] when a release build is asked for a file of the session's choosing, or
/// the file is not an absolute path.
pub fn mcp_store_path(
    channel: AppChannel,
    config: &SessionConfig,
) -> Result<Option<PathBuf>, OverrideRefused> {
    match &config.mcp_store_path {
        None => Ok(conn_mcp_client::disk::store_path()),
        Some(_) if channel == AppChannel::Release => Err(OverrideRefused("the MCP store path")),
        Some(path) if path.is_absolute() => Ok(Some(path.clone())),
        Some(_) => Err(OverrideRefused("the MCP store path")),
    }
}

/// [`mcp_store_path`] for this build's channel.
///
/// # Errors
///
/// As [`mcp_store_path`].
pub fn mcp_store_path_for_build(
    config: &SessionConfig,
) -> Result<Option<PathBuf>, OverrideRefused> {
    mcp_store_path(AppChannel::for_build(), config)
}

#[cfg(test)]
mod tests {
    use super::*;
    use conn_panel_service_proto::SessionCapabilities;

    fn config(store: Option<&str>) -> SessionConfig {
        SessionConfig {
            panel_id: "mcp".into(),
            registration_id: None,
            is_remote: false,
            mounted_origin: None,
            static_root: None,
            entry_rel_path: None,
            capabilities: SessionCapabilities { api_send: true },
            context_key: None,
            upstream_key: None,
            upstream_connected: false,
            orbit_tasks_status: Default::default(),
            observe_api_responses: false,
            requests_store_trusted: false,
            requests_store_root: None,
            requests_origin: None,
            requests_scope: None,
            mcp_store_path: store.map(PathBuf::from),
            mcp_context: None,
            mcp_editor_visible: false,
            nodes_route: None,
            owner_panel_key: None,
            host_compat_fingerprint: None,
            cef_page_id: None,
            cef_document_id: None,
            cef_nav_seq: None,
            cef_host_incarnation: None,
            webmcp_console_prefix: None,
            webmcp_invocation_key: None,
        }
    }

    /// Run with `CONN_WEB_OFFICIAL_RELEASE=1` too: then this build is a release build, and
    /// every override is refused at run time.
    #[test]
    fn official_release_refuses_every_test_override_at_run_time() {
        let release = AppChannel::for_build() == AppChannel::Release;
        assert_eq!(
            release,
            option_env!("CONN_WEB_OFFICIAL_RELEASE") == Some("1"),
            "the build channel follows CONN_WEB_OFFICIAL_RELEASE"
        );
        let store = mcp_store_path_for_build(&config(Some("/tmp/cps-mcp/mcp.json")));
        let gateway = NodesOverrides::for_build("http://127.0.0.1:9/api/v1/nodes");
        if release {
            assert_eq!(store, Err(OverrideRefused("the MCP store path")), "store");
            assert_eq!(
                gateway,
                Err(OverrideRefused("the Nodes gateway")),
                "gateway"
            );
        } else {
            assert_eq!(
                store,
                Ok(Some(PathBuf::from("/tmp/cps-mcp/mcp.json"))),
                "store"
            );
            assert_eq!(
                gateway.map(|o| o.nodes_url),
                Ok("http://127.0.0.1:9/api/v1/nodes".to_owned()),
                "gateway"
            );
        }
        // Without an override both builds use the desktop's own store and the Orbit gateway.
        assert_eq!(
            mcp_store_path_for_build(&config(None)),
            Ok(conn_mcp_client::disk::store_path()),
            "the desktop's store"
        );
        assert_eq!(NodesOverrides::default().nodes_url, ORBIT_NODES_URL);
    }

    #[test]
    fn official_release_channel_refuses_overrides_whatever_this_build_is() {
        assert!(
            mcp_store_path(AppChannel::Release, &config(Some("/tmp/x/mcp.json"))).is_err(),
            "a release service refuses a store of the session's choosing"
        );
        assert!(
            NodesOverrides::with_nodes_url(AppChannel::Release, "https://other.test/n").is_err(),
            "and any gateway"
        );
        assert!(
            mcp_store_path(AppChannel::Dev, &config(Some("relative/mcp.json"))).is_err(),
            "absolute paths only"
        );
        for refused in [
            "http://example.test/api/v1/nodes",
            "http://localhost:9/n",
            "ftp://127.0.0.1/n",
            "not a url",
        ] {
            assert!(
                NodesOverrides::with_nodes_url(AppChannel::Dev, refused).is_err(),
                "{refused}"
            );
        }
        assert!(NodesOverrides::with_nodes_url(AppChannel::Dev, "https://gw.test/n").is_ok());
    }
}
