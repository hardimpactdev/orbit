//! The public DNS watch of `node:role:relocate ... ingress`: the old ingress goes only once public DNS sends each public
//! name to the new ingress node, plus one more TTL (Nick 2026-11-19, `ingress-node-plan-v4`).
//!
//! Public DNS is managed outside Orbit, and a Cloudflare-proxied name answers with Cloudflare's addresses, not the
//! node's. So the watch does not compare addresses: it asks each public name through a public resolver, sends one HTTPS
//! request to every address the name has, and looks for the `Orbit-Ingress: <node>` header that only the new ingress
//! adds. A DNS-only name and a proxied name pass the same way once their traffic reaches the new node. When every name
//! passed, the watch waits the longest TTL it saw (at most [`Config::ttl_cap`]), so resolvers that cached the old answer
//! have let it go.

use std::net::{Ipv4Addr, SocketAddr};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::net::UdpSocket;

/// The response header the new ingress adds (agent `adopt::MARK_HEADER`).
pub const MARK_HEADER: &str = "orbit-ingress";

/// How the watch runs.
#[derive(Debug, Clone)]
pub struct Config {
    /// Public resolvers, asked in order (`ORBIT_PUBLIC_DNS`, default `1.1.1.1:53,8.8.8.8:53`).
    pub resolvers: Vec<SocketAddr>,
    /// Between two rounds.
    pub interval: Duration,
    /// The longest the watch waits for DNS (`ORBIT_INGRESS_DNS_WATCH_SECS`, default one hour).
    pub timeout: Duration,
    /// The longest TTL wait after the last name passed.
    pub ttl_cap: Duration,
}

impl Config {
    pub fn from_env() -> Result<Self, String> {
        let resolvers = std::env::var("ORBIT_PUBLIC_DNS")
            .unwrap_or_else(|_| "1.1.1.1:53,8.8.8.8:53".into())
            .split(',')
            .map(|r| r.trim().parse::<SocketAddr>())
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("ORBIT_PUBLIC_DNS: {e}"))?;
        let timeout = std::env::var("ORBIT_INGRESS_DNS_WATCH_SECS")
            .ok()
            .map(|s| s.parse::<u64>())
            .transpose()
            .map_err(|e| format!("ORBIT_INGRESS_DNS_WATCH_SECS: {e}"))?
            .unwrap_or(3600);
        Ok(Self {
            resolvers,
            interval: Duration::from_secs(15),
            timeout: Duration::from_secs(timeout),
            ttl_cap: Duration::from_secs(300),
        })
    }
}

/// An A query for `name` with id `id`, recursion desired.
pub fn query(id: u16, name: &str) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(32 + name.len());
    out.extend_from_slice(&id.to_be_bytes());
    out.extend_from_slice(&[0x01, 0x00, 0, 1, 0, 0, 0, 0, 0, 0]);
    for label in name.trim_end_matches('.').split('.') {
        let len = u8::try_from(label.len()).map_err(|_| format!("{name}: a label is too long"))?;
        if len == 0 || len > 63 {
            return Err(format!("{name} is not a host name"));
        }
        out.push(len);
        out.extend_from_slice(label.as_bytes());
    }
    out.extend_from_slice(&[0, 0, 1, 0, 1]);
    Ok(out)
}

fn skip_name(msg: &[u8], mut i: usize) -> Result<usize, String> {
    loop {
        let len = *msg.get(i).ok_or("truncated name")?;
        match len {
            0 => return Ok(i + 1),
            l if l & 0xc0 == 0xc0 => return Ok(i + 2),
            l => i += 1 + usize::from(l),
        }
    }
}

/// The A addresses of an answer to query `id`, with the smallest TTL among them. A name that does not exist or has no A
/// record answers no addresses.
pub fn answer(id: u16, msg: &[u8]) -> Result<(Vec<Ipv4Addr>, u32), String> {
    let be16 = |i: usize| -> Result<u16, String> {
        Ok(u16::from_be_bytes([
            *msg.get(i).ok_or("truncated answer")?,
            *msg.get(i + 1).ok_or("truncated answer")?,
        ]))
    };
    if msg.len() < 12 || be16(0)? != id {
        return Err("an answer to another query".into());
    }
    let flags = be16(2)?;
    let rcode = flags & 0x000f;
    if flags & 0x8000 == 0 || (rcode != 0 && rcode != 3) {
        return Err(format!("the resolver answered rcode {rcode}"));
    }
    let (questions, answers) = (be16(4)?, be16(6)?);
    let mut i = 12;
    for _ in 0..questions {
        i = skip_name(msg, i)? + 4;
    }
    let mut addresses = Vec::new();
    let mut ttl = u32::MAX;
    for _ in 0..answers {
        i = skip_name(msg, i)?;
        let kind = be16(i)?;
        let rr_ttl = u32::from(be16(i + 4)?) << 16 | u32::from(be16(i + 6)?);
        let len = usize::from(be16(i + 8)?);
        let data = msg.get(i + 10..i + 10 + len).ok_or("truncated record")?;
        if kind == 1 && len == 4 {
            addresses.push(Ipv4Addr::new(data[0], data[1], data[2], data[3]));
            ttl = ttl.min(rr_ttl);
        }
        i += 10 + len;
    }
    let ttl = if addresses.is_empty() { 0 } else { ttl };
    Ok((addresses, ttl))
}

/// Asks the resolvers in order for `name`'s A records.
async fn resolve(cfg: &Config, name: &str) -> Result<(Vec<Ipv4Addr>, u32), String> {
    let mut last = String::from("no resolver");
    for resolver in &cfg.resolvers {
        let id = rand_id();
        let attempt = async {
            let socket = UdpSocket::bind(("0.0.0.0", 0))
                .await
                .map_err(|e| e.to_string())?;
            socket
                .send_to(&query(id, name)?, resolver)
                .await
                .map_err(|e| e.to_string())?;
            let mut buf = vec![0u8; 1500];
            let (n, _) = socket
                .recv_from(&mut buf)
                .await
                .map_err(|e| e.to_string())?;
            answer(id, &buf[..n])
        };
        match tokio::time::timeout(Duration::from_secs(5), attempt).await {
            Ok(Ok(a)) => return Ok(a),
            Ok(Err(e)) => last = format!("{resolver}: {e}"),
            Err(_) => last = format!("{resolver}: no answer in 5 s"),
        }
    }
    Err(last)
}

fn rand_id() -> u16 {
    let b = uuid::Uuid::new_v4();
    u16::from_be_bytes([b.as_bytes()[0], b.as_bytes()[1]])
}

/// The node named in the response's `Orbit-Ingress` header, from `curl -D -` output.
pub fn marked(headers: &str) -> Option<String> {
    headers.lines().find_map(|l| {
        let (k, v) = l.split_once(':')?;
        (k.trim().eq_ignore_ascii_case(MARK_HEADER)).then(|| v.trim().to_owned())
    })
}

/// One HTTPS request to `name` at `address`: which ingress answered, if it said. The answer's status does not matter.
async fn ask(name: &str, address: Ipv4Addr) -> Option<String> {
    let resolve = format!("{name}:443:{address}");
    let url = format!("https://{name}/");
    let out = tokio::process::Command::new("curl")
        .args([
            "-sk",
            // The request goes to the address the public resolver named, never through a proxy.
            "--noproxy",
            "*",
            "--max-time",
            "10",
            "-o",
            "/dev/null",
            "-D",
            "-",
            "-H",
            "Cache-Control: no-cache",
            "--resolve",
            &resolve,
            &url,
        ])
        .output()
        .await
        .ok()?;
    marked(&String::from_utf8_lossy(&out.stdout))
}

/// Waits until every name reaches `node` on all its public addresses, then one TTL. Fails with `ingress.dns_unchanged`
/// after [`Config::timeout`], naming the names that still reach elsewhere.
pub async fn watch(cfg: &Config, names: &[String], node: &str) -> Result<Value, String> {
    let deadline = tokio::time::Instant::now() + cfg.timeout;
    let mut pending: Vec<String> = names.to_vec();
    let mut ttl = 0u32;
    let mut rounds = 0u32;
    let mut last: Vec<String> = Vec::new();
    loop {
        rounds += 1;
        let mut still = Vec::new();
        last.clear();
        for name in &pending {
            match resolve(cfg, name).await {
                Ok((addresses, t)) if !addresses.is_empty() => {
                    let mut all = true;
                    for a in &addresses {
                        let who = ask(name, *a).await;
                        if who.as_deref() != Some(node) {
                            all = false;
                            last.push(format!(
                                "{name} at {a}: {}",
                                who.unwrap_or_else(|| "no mark".into())
                            ));
                            break;
                        }
                    }
                    if all {
                        ttl = ttl.max(t);
                    } else {
                        still.push(name.clone());
                    }
                }
                Ok(_) => {
                    last.push(format!("{name}: no A record"));
                    still.push(name.clone());
                }
                Err(e) => {
                    last.push(format!("{name}: {e}"));
                    still.push(name.clone());
                }
            }
        }
        pending = still;
        if pending.is_empty() {
            break;
        }
        if tokio::time::Instant::now() + cfg.interval > deadline {
            return Err(format!(
                "ingress.dns_unchanged: after {rounds} rounds, public DNS still sends traffic elsewhere ({}); the old ingress keeps serving",
                last.join("; ")
            ));
        }
        tokio::time::sleep(cfg.interval).await;
    }
    let wait = Duration::from_secs(u64::from(ttl)).min(cfg.ttl_cap);
    tokio::time::sleep(wait).await;
    Ok(json!({"names": names, "rounds": rounds, "ttl_waited_seconds": wait.as_secs()}))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An answer to `query(7, "a.example")` with a CNAME and two A records.
    fn sample() -> Vec<u8> {
        let mut m = query(7, "a.example").unwrap();
        m[2] = 0x81;
        m[3] = 0x80;
        m[7] = 3;
        // CNAME a.example -> b.example (pointer to the question name), TTL 600.
        m.extend_from_slice(&[0xc0, 12, 0, 5, 0, 1, 0, 0, 2, 0x58, 0, 4, 1, b'b', 0xc0, 14]);
        for (ip, ttl) in [([188, 114, 96, 0], 300u16), ([188, 114, 97, 0], 120)] {
            m.extend_from_slice(&[0xc0, 12, 0, 1, 0, 1, 0, 0]);
            m.extend_from_slice(&ttl.to_be_bytes());
            m.extend_from_slice(&[0, 4]);
            m.extend_from_slice(&ip);
        }
        m
    }

    #[test]
    fn reads_the_a_records_and_their_smallest_ttl() {
        let (addresses, ttl) = answer(7, &sample()).unwrap();
        assert_eq!(
            addresses,
            [
                Ipv4Addr::new(188, 114, 96, 0),
                Ipv4Addr::new(188, 114, 97, 0)
            ]
        );
        assert_eq!(ttl, 120);
        assert!(answer(8, &sample()).is_err(), "another query's answer");
    }

    #[test]
    fn a_missing_name_answers_no_addresses_and_a_failure_is_an_error() {
        let mut m = query(9, "gone.example").unwrap();
        m[2] = 0x81;
        m[3] = 0x83;
        assert_eq!(answer(9, &m).unwrap(), (vec![], 0));
        m[3] = 0x82;
        assert!(answer(9, &m).is_err());
    }

    #[test]
    fn queries_refuse_what_is_not_a_host_name() {
        assert_eq!(
            query(1, "a.b").unwrap()[12..],
            [1, b'a', 1, b'b', 0, 0, 1, 0, 1]
        );
        assert!(query(1, "a..b").is_err());
    }

    #[test]
    fn the_mark_is_read_case_blind() {
        assert_eq!(
            marked("HTTP/2 200\r\nserver: Caddy\r\nOrbit-Ingress: ingress-2\r\n\r\n").as_deref(),
            Some("ingress-2")
        );
        assert_eq!(marked("HTTP/2 200\r\n\r\n"), None);
    }
}
