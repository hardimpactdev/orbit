//! Passive reader of the local Varnish shared-memory log for public site metrics.
//!
//! `follow` streams `varnishlog` in VXID grouping for client requests only and calls
//! `super::record_request` once per completed client transaction. It never reads old log
//! entries (no `-d`), never writes to Varnish, and keeps no raw log lines: each line is parsed
//! into a few typed fields and dropped.
//!
//! `varnishlog` prints only the records this reader needs (`-i`/`-I`). Request headers are
//! limited to `Host`, `Authorization`, `Cookie` and `X-Inertia`. The reader keeps only whether
//! `Authorization`, `Cookie` and `X-Inertia` are present, never their values.
//!
//! The cache outcome comes from Varnish's own records (Varnish 7.7):
//! - `Hit` without a background fetch is a `hit`.
//! - `Link bereq <vxid> bgfetch` is a grace hit that refreshes the object: `refresh`.
//! - `Link bereq <vxid> fetch` is a `miss`, or `miss_uncacheable` after a hit-for-miss.
//! - `Link bereq <vxid> pass` is a pass. When `vcl_recv` returned `pass`, the request shape
//!   gives the reason in the order `default.vcl` checks it: method, then `Authorization`, then
//!   any app cookie. A pass decided later (hit-for-pass, backend response) is `pass_other`.
//! - Anything else (synthetic responses, pipe) is `other`.
//!
//! Origin time is the client `Timestamp Fetch` delta, logged when the backend response headers
//! arrive. It is reported only for `miss` and pass outcomes, where the client waited on the
//! origin. A background fetch's timestamp only marks the hand-off, so `refresh` has none.

use std::path::Path;
use std::process::Stdio;

use anyhow::{Context, bail};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
use tokio::process::Command;

const VARNISHLOG: &str = "/usr/bin/varnishlog";
/// Most stderr kept for the error message when `varnishlog` stops.
const STDERR_LIMIT: usize = 1024;

/// Streams client transactions from the Varnish instance in `work_dir` until `varnishlog`
/// stops. It always returns an error: a clean exit or end of output is also a failure, because
/// the caller expects the stream to run until it drops this future.
pub(super) async fn follow(work_dir: &Path) -> anyhow::Result<()> {
    let mut child = Command::new(VARNISHLOG)
        .args(varnishlog_args(work_dir))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .context("start varnishlog")?;

    let stdout = child.stdout.take().context("varnishlog stdout")?;
    let stderr = child.stderr.take().context("varnishlog stderr")?;
    let stderr_task = tokio::spawn(async move {
        let mut kept = Vec::new();
        let mut buf = [0u8; 512];
        let mut stderr = stderr;
        loop {
            match stderr.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    let room = STDERR_LIMIT.saturating_sub(kept.len());
                    kept.extend_from_slice(&buf[..n.min(room)]);
                }
            }
        }
        String::from_utf8_lossy(&kept).trim().to_owned()
    });

    let mut reader = BufReader::new(stdout);
    let mut parser = Parser::default();
    let mut line = Vec::new();
    loop {
        line.clear();
        let read = reader
            .read_until(b'\n', &mut line)
            .await
            .context("read varnishlog output")?;
        if read == 0 {
            break;
        }
        if let Some(request) = parser.line(&String::from_utf8_lossy(&line)) {
            record(&request);
        }
    }
    if let Some(request) = parser.finish() {
        record(&request);
    }

    let status = child.wait().await.context("wait for varnishlog")?;
    let stderr = stderr_task.await.unwrap_or_default();
    if stderr.is_empty() {
        bail!("varnishlog stopped ({status})");
    }
    bail!("varnishlog stopped ({status}): {stderr}");
}

fn record(r: &Request) {
    super::record_request(
        &r.host,
        &r.path,
        r.class,
        r.outcome,
        r.status,
        r.origin_seconds,
    );
}

/// The `varnishlog` arguments: client requests only, VXID grouping, unbuffered, and only the
/// records the parser reads. `-C` comes first so the `-I` expressions compile caseless.
fn varnishlog_args(work_dir: &Path) -> Vec<std::ffi::OsString> {
    let mut args: Vec<std::ffi::OsString> = vec!["-n".into(), work_dir.as_os_str().to_owned()];
    for arg in [
        "-g",
        "vxid",
        "-c",
        "-u",
        "-C",
        "-i",
        "Begin,End,ReqMethod,ReqURL,RespStatus,Link,Hit,HitMiss,VCL_call,VCL_return",
        "-I",
        "ReqHeader:^(host|authorization|cookie|x-inertia):",
        "-I",
        "RespHeader:^(content-type|x-inertia):",
        "-I",
        "Timestamp:^Fetch:",
    ] {
        args.push(arg.into());
    }
    args
}

/// One completed client transaction, ready for `record_request`.
#[derive(Debug, Clone, PartialEq)]
struct Request {
    host: String,
    path: String,
    class: &'static str,
    outcome: &'static str,
    status: u16,
    origin_seconds: Option<f64>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Backend {
    Fetch,
    Background,
    Pass,
}

/// The fields of one transaction. Header values other than `Host` and `Content-Type` are never
/// stored.
#[derive(Debug, Default)]
struct Txn {
    client: bool,
    restarted: bool,
    method: Option<String>,
    path: Option<String>,
    host: Option<String>,
    authorization: bool,
    cookie: bool,
    inertia: bool,
    content_type: Option<String>,
    status: Option<u16>,
    hit: bool,
    hit_miss: bool,
    fetch: Option<Backend>,
    last_call: Option<String>,
    recv_pass: bool,
    fetch_seconds: Option<f64>,
}

/// Turns `varnishlog -g vxid` output into completed client transactions.
#[derive(Debug, Default)]
struct Parser {
    txn: Option<Txn>,
}

impl Parser {
    /// Feeds one output line. Returns a request when the line completes a transaction.
    fn line(&mut self, line: &str) -> Option<Request> {
        let line = line.trim_end_matches(['\n', '\r']);
        if line.trim().is_empty() {
            return self.finish();
        }
        if line.starts_with('*') {
            let done = self.finish();
            self.txn = Some(Txn::default());
            return done;
        }
        let record = line.strip_prefix('-')?;
        let record = record.trim_start();
        let (tag, data) = record
            .split_once(|c: char| c.is_ascii_whitespace())
            .unwrap_or((record, ""));
        let data = data.trim_start();
        let txn = self.txn.as_mut()?;
        txn.apply(tag, data);
        if tag == "End" {
            return self.finish();
        }
        None
    }

    /// Ends the current transaction, if any.
    fn finish(&mut self) -> Option<Request> {
        self.txn.take().and_then(|txn| txn.into_request())
    }
}

impl Txn {
    fn apply(&mut self, tag: &str, data: &str) {
        match tag {
            "Begin" => {
                let mut parts = data.split_ascii_whitespace();
                let kind = parts.next();
                let reason = parts.nth(1);
                self.client = kind == Some("req") && matches!(reason, Some("rxreq" | "restart"));
            }
            "ReqMethod" => {
                if self.method.is_none() {
                    self.method = Some(data.to_owned());
                }
            }
            "ReqURL" => {
                if self.path.is_none() {
                    self.path = Some(url_path(data));
                }
            }
            "ReqHeader" => {
                let Some((name, value)) = data.split_once(':') else {
                    return;
                };
                let name = name.trim();
                if name.eq_ignore_ascii_case("host") {
                    if self.host.is_none() {
                        self.host = normalize_host(value);
                    }
                } else if name.eq_ignore_ascii_case("authorization") {
                    self.authorization = true;
                } else if name.eq_ignore_ascii_case("cookie") {
                    self.cookie = true;
                } else if name.eq_ignore_ascii_case("x-inertia") {
                    self.inertia = true;
                }
            }
            "RespHeader" => {
                let Some((name, value)) = data.split_once(':') else {
                    return;
                };
                let name = name.trim();
                if name.eq_ignore_ascii_case("content-type") {
                    let essence = value.split(';').next().unwrap_or("").trim();
                    self.content_type = Some(essence.to_ascii_lowercase());
                } else if name.eq_ignore_ascii_case("x-inertia") {
                    self.inertia = true;
                }
            }
            "RespStatus" => {
                if let Ok(status) = data.trim().parse() {
                    self.status = Some(status);
                }
            }
            "Hit" => self.hit = true,
            "HitMiss" => self.hit_miss = true,
            "Link" => {
                let mut parts = data.split_ascii_whitespace();
                match (parts.next(), parts.nth(1)) {
                    (Some("bereq"), Some("fetch")) => self.fetch = Some(Backend::Fetch),
                    (Some("bereq"), Some("bgfetch")) => self.fetch = Some(Backend::Background),
                    (Some("bereq"), Some("pass")) => self.fetch = Some(Backend::Pass),
                    (Some("req"), Some("restart")) => self.restarted = true,
                    _ => {}
                }
            }
            "VCL_call" => self.last_call = Some(data.trim().to_owned()),
            "VCL_return" => {
                if data.trim() == "pass" && self.last_call.as_deref() == Some("RECV") {
                    self.recv_pass = true;
                }
            }
            "Timestamp" => {
                if let Some(rest) = data.strip_prefix("Fetch:") {
                    self.fetch_seconds = rest
                        .split_ascii_whitespace()
                        .nth(2)
                        .and_then(|delta| delta.parse::<f64>().ok())
                        .filter(|delta| delta.is_finite() && *delta >= 0.0);
                }
            }
            _ => {}
        }
    }

    fn into_request(self) -> Option<Request> {
        // A restarted request is counted once, by the transaction that delivers the response.
        if !self.client || self.restarted {
            return None;
        }
        let method = self.method?;
        if method.eq_ignore_ascii_case("PURGE") {
            return None;
        }
        let status = self.status?;
        let host = self.host?;
        let path = self.path?;

        let outcome = match self.fetch {
            Some(Backend::Background) => "refresh",
            _ if self.hit => "hit",
            Some(Backend::Fetch) if self.hit_miss => "miss_uncacheable",
            Some(Backend::Fetch) => "miss",
            Some(Backend::Pass) if self.recv_pass => {
                if !matches!(method.as_str(), "GET" | "HEAD") {
                    "pass_method"
                } else if self.authorization {
                    "pass_auth"
                } else if self.cookie {
                    "pass_cookie"
                } else {
                    "pass_other"
                }
            }
            Some(Backend::Pass) => "pass_other",
            None => "other",
        };
        let origin_seconds = match self.fetch {
            Some(Backend::Fetch | Backend::Pass) if !self.hit => self.fetch_seconds,
            _ => None,
        };
        let class = classify(status, self.inertia, self.content_type.as_deref(), &path);

        Some(Request {
            host,
            path,
            class,
            outcome,
            status,
            origin_seconds,
        })
    }
}

/// `page`, `inertia`, `asset`, `other`, or `error` for any 4xx/5xx status.
fn classify(status: u16, inertia: bool, content_type: Option<&str>, path: &str) -> &'static str {
    if status >= 400 {
        return "error";
    }
    if inertia {
        return "inertia";
    }
    if let Some(ct) = content_type {
        if ct == "text/html" || ct == "application/xhtml+xml" {
            return "page";
        }
        if ct.starts_with("image/")
            || ct.starts_with("font/")
            || ct.starts_with("audio/")
            || ct.starts_with("video/")
            || matches!(
                ct,
                "text/css"
                    | "text/javascript"
                    | "application/javascript"
                    | "application/wasm"
                    | "application/manifest+json"
            )
        {
            return "asset";
        }
    }
    if has_asset_extension(path) {
        return "asset";
    }
    "other"
}

fn has_asset_extension(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or("");
    let Some((_, ext)) = name.rsplit_once('.') else {
        return false;
    };
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "css"
            | "js"
            | "mjs"
            | "map"
            | "png"
            | "jpg"
            | "jpeg"
            | "gif"
            | "svg"
            | "webp"
            | "avif"
            | "ico"
            | "woff"
            | "woff2"
            | "ttf"
            | "otf"
            | "eot"
            | "mp4"
            | "webm"
            | "mp3"
            | "wasm"
            | "webmanifest"
    )
}

/// The path of a request target, without query or fragment. An absolute-form target keeps only
/// its path.
fn url_path(target: &str) -> String {
    let target = target.trim();
    let target = ["http://", "https://"]
        .iter()
        .find_map(|scheme| {
            target
                .get(..scheme.len())
                .filter(|p| p.eq_ignore_ascii_case(scheme))
                .map(|_| &target[scheme.len()..])
        })
        .map(|rest| rest.find('/').map_or("/", |i| &rest[i..]))
        .unwrap_or(target);
    let end = target.find(['?', '#']).unwrap_or(target.len());
    let path = &target[..end];
    if path.is_empty() {
        "/".to_owned()
    } else {
        path.to_owned()
    }
}

/// Lowercases a `Host` value and strips a trailing `:port`, as `default.vcl` does.
fn normalize_host(value: &str) -> Option<String> {
    let host = value.trim().to_ascii_lowercase();
    let host = match host.rsplit_once(':') {
        Some((name, port))
            if !port.is_empty()
                && port.bytes().all(|b| b.is_ascii_digit())
                && (!name.contains(':') || name.ends_with(']')) =>
        {
            name.to_owned()
        }
        _ => host,
    };
    (!host.is_empty()).then_some(host)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(fixture: &str) -> Vec<Request> {
        let mut parser = Parser::default();
        let mut out: Vec<Request> = fixture.lines().filter_map(|l| parser.line(l)).collect();
        out.extend(parser.finish());
        out
    }

    const MISS: &str = "\
*   << Request  >> 32770
-   Begin          req 32769 rxreq
-   ReqMethod      GET
-   ReqURL         /blog/post?utm_source=x&token=secret
-   ReqHeader      Host: Example.COM:443
-   VCL_call       RECV
-   VCL_return     hash
-   VCL_call       HASH
-   VCL_return     lookup
-   VCL_call       MISS
-   VCL_return     fetch
-   Link           bereq 32771 fetch
-   Timestamp      Fetch: 1733990000.250000 0.250100 0.250000
-   RespStatus     200
-   RespHeader     Content-Type: text/html; charset=utf-8
-   VCL_call       DELIVER
-   VCL_return     deliver
-   End

";

    #[test]
    fn miss_reports_page_path_host_and_origin_time() {
        assert_eq!(
            parse(MISS),
            vec![Request {
                host: "example.com".into(),
                path: "/blog/post".into(),
                class: "page",
                outcome: "miss",
                status: 200,
                origin_seconds: Some(0.25),
            }]
        );
    }

    #[test]
    fn hit_and_grace_refresh_have_no_origin_time() {
        let fixture = "\
*   << Request  >> 10
-   Begin          req 9 rxreq
-   ReqMethod      GET
-   ReqURL         /app.css
-   ReqHeader      Host: example.com
-   Hit            8 119.9 86400.0 3600.0
-   RespStatus     200
-   RespHeader     Content-Type: text/css
-   End

*   << Request  >> 12
-   Begin          req 11 rxreq
-   ReqMethod      GET
-   ReqURL         /
-   ReqHeader      Host: example.com
-   ReqHeader      X-Inertia: true
-   Hit            8 -2.0 86400.0 3600.0
-   Link           bereq 13 bgfetch
-   Timestamp      Fetch: 1733990000.0 0.0001 0.0001
-   RespStatus     200
-   RespHeader     Content-Type: application/json
-   End
";
        let got = parse(fixture);
        assert_eq!(got.len(), 2);
        assert_eq!(
            (got[0].class, got[0].outcome, got[0].origin_seconds),
            ("asset", "hit", None)
        );
        assert_eq!(
            (got[1].class, got[1].outcome, got[1].origin_seconds),
            ("inertia", "refresh", None)
        );
    }

    #[test]
    fn recv_pass_reasons_follow_vcl_order() {
        let pass = |method: &str, headers: &str| {
            format!(
                "*   << Request  >> 20\n\
                 -   Begin          req 19 rxreq\n\
                 -   ReqMethod      {method}\n\
                 -   ReqURL         /account\n\
                 -   ReqHeader      Host: example.com\n\
                 {headers}\
                 -   VCL_call       RECV\n\
                 -   VCL_return     pass\n\
                 -   VCL_call       PASS\n\
                 -   VCL_return     fetch\n\
                 -   Link           bereq 21 pass\n\
                 -   Timestamp      Fetch: 1.0 0.5 0.4\n\
                 -   RespStatus     200\n\
                 -   RespHeader     Content-Type: text/html\n\
                 -   End\n"
            )
        };
        let auth_and_cookie = "-   ReqHeader      Authorization: Bearer s3cret\n\
                               -   ReqHeader      Cookie: session=abc\n";
        let cases = [
            ("POST", "", "pass_method"),
            ("GET", auth_and_cookie, "pass_auth"),
            (
                "GET",
                "-   ReqHeader      Cookie: session=abc\n",
                "pass_cookie",
            ),
            ("GET", "", "pass_other"),
        ];
        for (method, headers, outcome) in cases {
            let got = parse(&pass(method, headers));
            assert_eq!(got.len(), 1, "{outcome}");
            assert_eq!(got[0].outcome, outcome);
            assert_eq!(got[0].origin_seconds, Some(0.4));
        }
    }

    #[test]
    fn hit_for_miss_identifies_an_uncacheable_object_and_backend_pass_is_pass_other() {
        let fixture = "\
*   << Request  >> 30
-   Begin          req 29 rxreq
-   ReqMethod      GET
-   ReqURL         /missing
-   ReqHeader      Host: example.com
-   VCL_call       RECV
-   VCL_return     hash
-   HitMiss        28 20.000000
-   VCL_call       MISS
-   VCL_return     fetch
-   Link           bereq 31 fetch
-   Timestamp      Fetch: 1.0 0.1 0.1
-   RespStatus     404
-   End
*   << Request  >> 32
-   Begin          req 29 rxreq
-   ReqMethod      GET
-   ReqURL         /feed
-   ReqHeader      Host: example.com
-   VCL_call       RECV
-   VCL_return     hash
-   VCL_call       PASS
-   VCL_return     fetch
-   Link           bereq 33 pass
-   RespStatus     200
-   RespHeader     Content-Type: application/rss+xml
-   End
";
        let got = parse(fixture);
        assert_eq!(
            (got[0].class, got[0].outcome, got[0].status),
            ("error", "miss_uncacheable", 404)
        );
        assert_eq!(
            (got[1].class, got[1].outcome, got[1].origin_seconds),
            ("other", "pass_other", None)
        );
    }

    #[test]
    fn purge_synth_and_restarted_transactions() {
        let fixture = "\
*   << Request  >> 40
-   Begin          req 39 rxreq
-   ReqMethod      PURGE
-   ReqURL         /
-   ReqHeader      Host: example.com
-   VCL_call       RECV
-   VCL_return     synth
-   RespStatus     200
-   End

*   << Request  >> 42
-   Begin          req 41 rxreq
-   ReqMethod      DELETE
-   ReqURL         /x
-   ReqHeader      Host: example.com
-   VCL_call       RECV
-   VCL_return     synth
-   RespStatus     405
-   End

*   << Request  >> 44
-   Begin          req 43 rxreq
-   ReqMethod      GET
-   ReqURL         /old
-   ReqHeader      Host: example.com
-   Link           req 45 restart
-   End

*   << Request  >> 45
-   Begin          req 44 restart
-   ReqMethod      GET
-   ReqURL         /new
-   ReqHeader      Host: example.com
-   Hit            8 10.0 0.0 0.0
-   RespStatus     301
-   End
";
        let got = parse(fixture);
        assert_eq!(got.len(), 2);
        assert_eq!(
            (got[0].outcome, got[0].class, got[0].status),
            ("other", "error", 405)
        );
        assert_eq!(
            (got[1].path.as_str(), got[1].outcome, got[1].class),
            ("/new", "hit", "other")
        );
    }

    #[test]
    fn incomplete_transactions_are_dropped() {
        // No status (client went away) and no Host.
        let fixture = "\
*   << Request  >> 50
-   Begin          req 49 rxreq
-   ReqMethod      GET
-   ReqURL         /
-   ReqHeader      Host: example.com
-   End
*   << Request  >> 52
-   Begin          req 51 rxreq
-   ReqMethod      GET
-   ReqURL         /
-   RespStatus     200
-   End
";
        assert!(parse(fixture).is_empty());
    }

    #[test]
    fn host_and_path_normalization() {
        assert_eq!(
            normalize_host(" WWW.Example.com:8080 ").as_deref(),
            Some("www.example.com")
        );
        assert_eq!(normalize_host("[::1]:80").as_deref(), Some("[::1]"));
        assert_eq!(normalize_host("[::1]").as_deref(), Some("[::1]"));
        assert_eq!(normalize_host(""), None);
        assert_eq!(url_path("/a/b?c=d#e"), "/a/b");
        assert_eq!(url_path("https://Example.com/x?y"), "/x");
        assert_eq!(url_path("http://example.com"), "/");
        assert_eq!(url_path("?q"), "/");
    }

    #[test]
    fn args_stream_live_client_log_without_history() {
        let args: Vec<String> = varnishlog_args(Path::new("/var/lib/orbit/varnish"))
            .into_iter()
            .map(|a| a.into_string().unwrap())
            .collect();
        assert_eq!(args[..2], ["-n", "/var/lib/orbit/varnish"]);
        assert!(!args.iter().any(|a| a == "-d"));
        for flag in ["-c", "-u", "-g"] {
            assert!(args.iter().any(|a| a == flag), "{flag}");
        }
        let caseless = args.iter().position(|a| a == "-C").unwrap();
        let first_select = args.iter().position(|a| a == "-I").unwrap();
        assert!(caseless < first_select);
    }
}
