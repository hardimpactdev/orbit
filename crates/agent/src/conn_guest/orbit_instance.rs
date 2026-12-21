//! The Instance facts file Conn Server reads for its `orbitInstance` (`parse_orbit_instance` in
//! `conn/apps/server/crates/conn-server/src/environment.rs`), rendered once for both platforms: Linux writes it to
//! `/etc/orbit/instance`, macOS to the guest account's `~/.config/orbit/instance`. It holds no secret.

/// The facts the Gateway's `conn` order names for an Instance. An older Gateway leaves out every identity field.
#[derive(Debug, Clone, Copy, Default)]
pub struct OrbitInstance<'a> {
    /// The Orbit Project's id.
    pub project_id: Option<u64>,
    /// The Instance's id.
    pub instance_id: Option<u64>,
    /// The Orbit Project's slug.
    pub project_slug: Option<&'a str>,
    /// The title of the workspace's project.
    pub project_name: &'a str,
    /// The Instance's name.
    pub instance_name: Option<&'a str>,
    /// The node that serves the Instance.
    pub node_name: Option<&'a str>,
    /// The Instance's `https://<primary Route domain>`.
    pub url: Option<&'a str>,
}

impl OrbitInstance<'_> {
    /// The file's text, or `None` without both ids (an older Gateway's order). The ids are positive decimals without
    /// leading zeros; an optional fact Conn Server would refuse is left out.
    #[must_use]
    pub fn file(&self) -> Option<String> {
        let project_id = self.project_id.filter(|id| *id > 0)?;
        let instance_id = self.instance_id.filter(|id| *id > 0)?;
        let mut out = format!(
            "# Managed by Orbit.\nORBIT_PROJECT_ID={project_id}\nORBIT_INSTANCE_ID={instance_id}\n"
        );
        let plain = |key: &str, value: Option<&str>, out: &mut String| {
            if let Some(value) = value.filter(|v| plain_value(v)) {
                out.push_str(&format!("{key}={value}\n"));
            }
        };
        plain("ORBIT_PROJECT", self.project_slug, &mut out);
        if let Some(name) = quoted_project_name(self.project_name) {
            out.push_str(&format!("ORBIT_PROJECT_NAME={name}\n"));
        }
        plain("ORBIT_INSTANCE", self.instance_name, &mut out);
        plain("ORBIT_NODE", self.node_name, &mut out);
        Some(with_orbit_url(&out, self.url))
    }
}

/// A value Conn Server takes verbatim: one line of printable characters without leading or trailing blanks or quote.
fn plain_value(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 255
        && value.trim() == value
        && !value.starts_with('"')
        && value.chars().all(|c| !c.is_control())
}

/// `ORBIT_PROJECT_NAME` quoted as Conn Server's `orbit_project_name` reads it: `\`, `"` and `$` escaped, newlines as
/// `\n` and `\r`, nothing expanded. `None` for a name Conn Server would drop (blank or with other controls).
fn quoted_project_name(name: &str) -> Option<String> {
    if name.trim().is_empty()
        || name
            .chars()
            .any(|c| c.is_control() && c != '\n' && c != '\r')
    {
        return None;
    }
    let mut out = String::with_capacity(name.len() + 2);
    out.push('"');
    for c in name.chars() {
        match c {
            '\\' | '"' | '$' => {
                out.push('\\');
                out.push(c);
            }
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            c => out.push(c),
        }
    }
    out.push('"');
    Some(out)
}

/// An `http`/`https` URL of printable characters without blanks.
fn orbit_url(url: &str) -> bool {
    (url.starts_with("https://") || url.starts_with("http://"))
        && url.len() <= 2048
        && url.bytes().all(|b| b.is_ascii_graphic())
}

/// Replaces the `ORBIT_URL` line of a rendered facts file with `url`'s, or drops it for none. Every other line stays
/// as it was.
#[must_use]
pub fn with_orbit_url(file: &str, url: Option<&str>) -> String {
    let mut out: String = file
        .lines()
        .filter(|line| {
            line.split_once('=')
                .is_none_or(|(key, _)| key.trim() != "ORBIT_URL")
        })
        .flat_map(|line| [line, "\n"])
        .collect();
    if let Some(url) = url.filter(|u| orbit_url(u)) {
        out.push_str(&format!("ORBIT_URL={url}\n"));
    }
    out
}
