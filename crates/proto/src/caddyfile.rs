//! Splits a Caddyfile into its top-level parts without changing a byte of any part: the global options block, snippets
//! and `import` lines (the preamble, kept in the main file), and one part per site block.
//!
//! Adoption moves each site block into its own file and keeps the rest in the Caddyfile. The split is checked by Caddy
//! itself afterwards (`caddy adapt` of the old and the new configuration must answer the same JSON), so a part this
//! scanner reads wrongly can never reach the live configuration.

/// One site block: the comments right above it, its address line and its block, byte for byte.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Site {
    /// The comment lines directly above the block, without their `#`.
    pub comments: Vec<String>,
    /// The addresses of the block's key line, such as `shop.example.com` or `https://a.orbit:443`.
    pub addresses: Vec<String>,
    /// The comments, the key line and the block as written.
    pub text: String,
}

impl Site {
    /// The name Orbit gave the site (`# orbit: <source> <name>`), else its first address.
    pub fn name(&self) -> String {
        self.comments
            .iter()
            .rev()
            .find_map(|c| {
                let rest = c.trim().strip_prefix("orbit:")?;
                rest.split_whitespace().nth(1).map(str::to_owned)
            })
            .unwrap_or_else(|| self.addresses.first().cloned().unwrap_or_default())
    }

    /// The upstreams of the block's `reverse_proxy` directives, in order: every token after the directive that is not a
    /// matcher (`@name`, a path, `*`) up to the end of the line or its `{`.
    pub fn upstreams(&self) -> Vec<String> {
        upstreams(&self.text)
    }

    /// The host names the site serves: its addresses without scheme, port and path.
    pub fn hosts(&self) -> Vec<String> {
        self.addresses.iter().filter_map(|a| host(a)).collect()
    }
}

/// The host of a site address (`https://a.b:443/x` → `a.b`); `None` for an address that names only a port.
pub fn host(address: &str) -> Option<String> {
    let rest = address.split_once("://").map_or(address, |(_, r)| r);
    let rest = rest.split('/').next().unwrap_or_default();
    let host = match rest.rsplit_once(':') {
        Some((h, p)) if p.bytes().all(|b| b.is_ascii_digit()) => h,
        _ => rest,
    };
    (!host.is_empty()).then(|| host.to_ascii_lowercase())
}

/// The parts of a Caddyfile.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Caddyfile {
    /// Everything that is not a site block (the global options block, snippets, `import` lines and loose comments), in
    /// order and as written.
    pub preamble: String,
    pub sites: Vec<Site>,
}

/// Every token after `reverse_proxy` that names an upstream.
pub fn upstreams(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in text.lines() {
        let mut tokens = line.split_whitespace();
        if tokens.next() != Some("reverse_proxy") {
            continue;
        }
        for t in tokens {
            if t == "{" || t.starts_with('#') {
                break;
            }
            if t.starts_with('@') || t.starts_with('/') || t == "*" {
                continue;
            }
            out.push(t.to_owned());
        }
    }
    out
}

/// Replaces the upstreams of every `reverse_proxy` line in `text` with `upstreams`, keeping matchers, the line's
/// indentation and anything after its `{`. Refuses text with no `reverse_proxy` line.
pub fn set_upstreams(text: &str, upstreams: &[String]) -> Result<String, String> {
    let mut found = false;
    let mut out = String::with_capacity(text.len());
    for line in text.split_inclusive('\n') {
        let body = line.trim_end_matches(['\n', '\r']);
        let ending = &line[body.len()..];
        let indent = &body[..body.len() - body.trim_start().len()];
        let mut tokens = body.split_whitespace();
        if tokens.next() != Some("reverse_proxy") {
            out.push_str(line);
            continue;
        }
        found = true;
        let mut kept = vec!["reverse_proxy".to_owned()];
        let mut tail = Vec::new();
        let mut in_tail = false;
        for t in tokens {
            if in_tail || t == "{" || t.starts_with('#') {
                in_tail = true;
                tail.push(t);
            } else if t.starts_with('@') || t.starts_with('/') || t == "*" {
                kept.push(t.to_owned());
            }
        }
        kept.extend(upstreams.iter().cloned());
        kept.extend(tail.into_iter().map(str::to_owned));
        out.push_str(indent);
        out.push_str(&kept.join(" "));
        out.push_str(ending);
    }
    if !found {
        return Err("the site has no reverse_proxy to point elsewhere".into());
    }
    Ok(out)
}

/// Drops network `bind` directives from a site block so another node can serve it on its own addresses (keeping
/// `bind unix/...` listeners, comments, and every other line untouched).
pub fn strip_network_binds(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for line in text.split_inclusive('\n') {
        let body = line.trim_end_matches(['\n', '\r']);
        let ending = &line[body.len()..];
        let indent = &body[..body.len() - body.trim_start().len()];
        let mut tokens = body.split_whitespace();
        if tokens.next() != Some("bind") {
            out.push_str(line);
            continue;
        }
        let mut unix = Vec::new();
        let mut network = false;
        for t in tokens {
            if t.starts_with('#') {
                break;
            }
            if t.starts_with("unix/") {
                unix.push(t);
            } else {
                network = true;
            }
        }
        if !network {
            out.push_str(line);
        } else if !unix.is_empty() {
            out.push_str(indent);
            out.push_str("bind ");
            out.push_str(&unix.join(" "));
            out.push_str(ending);
        }
    }
    out
}

/// Inserts `line` as the first directive of a site block's text (after its opening `{`).
pub fn insert_first(text: &str, line: &str) -> Result<String, String> {
    let open = block_open(text).ok_or("the site has no block")?;
    let (head, rest) = text.split_at(open + 1);
    Ok(format!("{head}\n    {line}{rest}"))
}

/// The byte offset of the `{` that opens a site's block: the first one outside a comment or a quote.
fn block_open(text: &str) -> Option<usize> {
    let mut comment = false;
    let mut quote: Option<u8> = None;
    for (i, b) in text.bytes().enumerate() {
        match (comment, quote, b) {
            (true, _, b'\n') => comment = false,
            (true, ..) => {}
            (false, Some(q), b) if b == q => quote = None,
            (false, Some(_), _) => {}
            (false, None, b'#') => comment = true,
            (false, None, b'"' | b'`') => quote = Some(b),
            (false, None, b'{') => return Some(i),
            _ => {}
        }
    }
    None
}

/// One top-level item while scanning.
enum Item {
    /// Comments or blank lines.
    Loose(String),
    /// A key line and its block.
    Block { head: String, text: String },
    /// A line without a block, such as `import x`.
    Line(String),
}

/// Splits `text`. Refuses what adoption cannot keep apart safely: heredocs, a block that never closes, a stray `}`,
/// a site without a block (a single-site Caddyfile), and a top-level line other than `import`.
pub fn parse(text: &str) -> Result<Caddyfile, String> {
    if text.contains("<<") {
        return Err("the Caddyfile uses a heredoc, which adoption does not split".into());
    }
    let items = scan(text)?;
    let mut out = Caddyfile::default();
    let mut comments: Vec<String> = Vec::new();
    let mut pending = String::new();
    let mut first_block = true;
    for item in items {
        match item {
            Item::Loose(s) => {
                // Comment lines right above a block belong to it; a blank line ends that run.
                for line in s.split_inclusive('\n') {
                    let t = line.trim();
                    if let Some(c) = t.strip_prefix('#') {
                        comments.push(c.to_owned());
                        pending.push_str(line);
                    } else {
                        out.preamble.push_str(&pending);
                        out.preamble.push_str(line);
                        pending.clear();
                        comments.clear();
                    }
                }
            }
            Item::Line(line) => {
                let key = line.split_whitespace().next().unwrap_or_default();
                if key != "import" {
                    return Err(format!(
                        "top-level line {:?} is not a site block; adoption keeps only blocks and imports",
                        line.trim()
                    ));
                }
                out.preamble.push_str(&pending);
                out.preamble.push_str(&line);
                pending.clear();
                comments.clear();
            }
            Item::Block { head, text } => {
                let head_t = head.trim();
                let global = head_t.is_empty() && first_block;
                let snippet = head_t.starts_with('(') && head_t.ends_with(')');
                first_block = false;
                if head_t.is_empty() && !global {
                    return Err("a block without addresses that is not the first".into());
                }
                if global || snippet {
                    out.preamble.push_str(&pending);
                    out.preamble.push_str(&text);
                } else {
                    let addresses = head_t
                        .split([' ', '\t', ','])
                        .filter(|a| !a.is_empty())
                        .map(str::to_owned)
                        .collect();
                    out.sites.push(Site {
                        comments: std::mem::take(&mut comments),
                        addresses,
                        text: format!("{pending}{text}"),
                    });
                }
                pending.clear();
                comments.clear();
            }
        }
    }
    out.preamble.push_str(&pending);
    Ok(out)
}

fn scan(text: &str) -> Result<Vec<Item>, String> {
    let bytes = text.as_bytes();
    let mut items = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        // Loose run: blank lines and comment lines.
        let start = i;
        while i < bytes.len() {
            let end = line_end(bytes, i);
            let line = text[i..end].trim();
            if line.is_empty() || line.starts_with('#') {
                i = end;
            } else {
                break;
            }
        }
        if i > start {
            items.push(Item::Loose(text[start..i].to_owned()));
        }
        if i >= bytes.len() {
            break;
        }
        // A key line: up to its `{` or the end of the line.
        let line_start = i;
        let mut quote: Option<u8> = None;
        let mut open = None;
        let end = line_end(bytes, i);
        let mut j = i;
        while j < end {
            let b = bytes[j];
            match (quote, b) {
                (Some(q), b) if b == q => quote = None,
                (Some(_), _) => {}
                (None, b'"' | b'`') => quote = Some(b),
                (None, b'#') if j == line_start || bytes[j - 1].is_ascii_whitespace() => break,
                (None, b'{') if j + 1 >= end || bytes[j + 1].is_ascii_whitespace() => {
                    open = Some(j);
                    break;
                }
                (None, b'}') if text[line_start..j].trim().is_empty() => {
                    return Err("a `}` closes no block".into());
                }
                _ => {}
            }
            j += 1;
        }
        let Some(open) = open else {
            items.push(Item::Line(text[line_start..end].to_owned()));
            i = end;
            continue;
        };
        let close = matching_close(text, open)?;
        let stop = line_end(bytes, close);
        items.push(Item::Block {
            head: text[line_start..open].to_owned(),
            text: text[line_start..stop].to_owned(),
        });
        i = stop;
    }
    Ok(items)
}

/// The index after the end of the line at `i` (past its `\n`).
fn line_end(bytes: &[u8], i: usize) -> usize {
    bytes[i..]
        .iter()
        .position(|b| *b == b'\n')
        .map_or(bytes.len(), |p| i + p + 1)
}

/// The `}` that closes the block opened at `open`, skipping quotes, backtick strings and comments.
fn matching_close(text: &str, open: usize) -> Result<usize, String> {
    let bytes = text.as_bytes();
    let mut depth = 0usize;
    let mut quote: Option<u8> = None;
    let mut comment = false;
    let mut i = open;
    while i < bytes.len() {
        let b = bytes[i];
        if comment {
            if b == b'\n' {
                comment = false;
            }
        } else if let Some(q) = quote {
            if b == b'\\' && q == b'"' {
                i += 1;
            } else if b == q {
                quote = None;
            }
        } else {
            match b {
                b'"' | b'`' => quote = Some(b),
                b'#' if i == 0 || bytes[i - 1].is_ascii_whitespace() => comment = true,
                b'{' => depth += 1,
                b'}' => {
                    depth -= 1;
                    if depth == 0 {
                        return Ok(i);
                    }
                }
                _ => {}
            }
        }
        i += 1;
    }
    Err("a block never closes".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The shape Orbit's Node Caddy build writes on an ingress node.
    const INGRESS: &str = "# Managed by Orbit: Node Caddy build
{
    auto_https disable_certs
    order abort first
    metrics {
        per_host
    }
}

# orbit: ingress route-389
nckrtl.com {
    bind 0.0.0.0 10.44.0.16 10.0.0.8
    tls force_automate
    reverse_proxy https://10.0.0.4 {
    header_up Host nckrtl.com
    transport http {
        tls_server_name nckrtl.com
        tls_trusted_ca_certs /etc/ssl/certs/ca-certificates.crt
    }
}
}

# orbit: ingress route-277
sync.mealou.app {
    bind 0.0.0.0 10.44.0.16 10.0.0.8
    tls force_automate
    respond \"} not a brace\" 200
    reverse_proxy http://10.0.0.6:8095
}
";

    #[test]
    fn splits_the_global_block_from_each_site_byte_for_byte() {
        let c = parse(INGRESS).unwrap();
        assert!(
            c.preamble
                .starts_with("# Managed by Orbit: Node Caddy build\n{\n")
        );
        assert!(c.preamble.contains("order abort first"));
        assert_eq!(c.sites.len(), 2);
        assert_eq!(c.sites[0].name(), "route-389");
        assert_eq!(c.sites[0].addresses, ["nckrtl.com"]);
        assert_eq!(c.sites[0].hosts(), ["nckrtl.com"]);
        assert_eq!(c.sites[0].upstreams(), ["https://10.0.0.4"]);
        assert_eq!(c.sites[1].upstreams(), ["http://10.0.0.6:8095"]);
        assert!(c.sites[1].text.contains("\"} not a brace\""));
        // Nothing is lost: the parts give back the file.
        let mut joined = c.preamble.clone();
        for s in &c.sites {
            joined.push_str(&s.text);
        }
        let mut sorted_original: Vec<&str> = INGRESS.lines().collect();
        let mut sorted_joined: Vec<&str> = joined.lines().collect();
        sorted_original.sort_unstable();
        sorted_joined.sort_unstable();
        assert_eq!(sorted_original, sorted_joined);
    }

    #[test]
    fn a_site_without_an_orbit_comment_is_named_by_its_address() {
        let c = parse("a.example, https://b.example:443 {\n  respond 200\n}\n").unwrap();
        assert_eq!(c.sites[0].name(), "a.example");
        assert_eq!(c.sites[0].hosts(), ["a.example", "b.example"]);
        assert_eq!(c.preamble, "");
    }

    #[test]
    fn snippets_and_imports_stay_in_the_preamble() {
        let c = parse("(common) {\n  encode gzip\n}\nimport /etc/caddy/extra/*\n\na.orbit {\n  import common\n}\n")
            .unwrap();
        assert!(c.preamble.contains("(common)"));
        assert!(c.preamble.contains("import /etc/caddy/extra/*"));
        assert_eq!(c.sites.len(), 1);
    }

    #[test]
    fn refuses_what_it_cannot_split_safely() {
        for bad in [
            "a.orbit\nrespond 200\n",
            "a.orbit {\n respond 200\n",
            "}\n",
            "a.orbit {\n respond <<EOF\nx\nEOF 200\n}\n",
            "{\n}\n{\n}\n",
        ] {
            assert!(parse(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn set_upstreams_keeps_matchers_and_the_block() {
        let text = "a.orbit {\n    reverse_proxy @x https://10.0.0.4 https://10.0.0.5 {\n        header_up Host a\n    }\n}\n";
        let new = set_upstreams(text, &["https://10.0.0.4:8443".into()]).unwrap();
        assert_eq!(
            new,
            "a.orbit {\n    reverse_proxy @x https://10.0.0.4:8443 {\n        header_up Host a\n    }\n}\n"
        );
        assert!(set_upstreams("a.orbit {\n respond 200\n}\n", &[]).is_err());
    }

    #[test]
    fn insert_first_puts_a_directive_inside_the_block() {
        let text = "# orbit: ingress route-1\na.orbit {\n    respond 200\n}\n";
        assert_eq!(
            insert_first(text, "header +Orbit-Ingress n2").unwrap(),
            "# orbit: ingress route-1\na.orbit {\n    header +Orbit-Ingress n2\n    respond 200\n}\n"
        );
    }

    #[test]
    fn host_strips_scheme_port_and_path() {
        assert_eq!(host("https://A.b:443/x").as_deref(), Some("a.b"));
        assert_eq!(host(":443"), None);
        assert_eq!(host("*.old.test").as_deref(), Some("*.old.test"));
    }

    #[test]
    fn strip_network_binds_drops_source_ips_and_keeps_unix_binds() {
        let c = parse(INGRESS).unwrap();
        let stripped = strip_network_binds(&c.sites[0].text);
        assert!(!stripped.contains("bind 0.0.0.0"), "{stripped}");
        assert!(!stripped.contains("10.44.0.16"), "{stripped}");
        assert!(stripped.contains("tls force_automate"), "{stripped}");
        assert!(
            stripped.contains("reverse_proxy https://10.0.0.4"),
            "{stripped}"
        );

        let unix = "http://unix//run/app.sock {
    bind unix//run/app.sock
    respond 200
}
";
        assert_eq!(strip_network_binds(unix), unix);

        let mixed = "a.example {\n    bind unix//run/a.sock 10.0.0.8\n    # bind 10.0.0.8\n    respond \"bind 10.0.0.8\" 200\n}\n";
        assert_eq!(
            strip_network_binds(mixed),
            "a.example {\n    bind unix//run/a.sock\n    # bind 10.0.0.8\n    respond \"bind 10.0.0.8\" 200\n}\n"
        );
    }
}
