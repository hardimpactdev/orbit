//! Qualified repository removal reuses the repository receipt worker and fences each deletion by its observed digest.
use std::time::Duration;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use laravel::{axum::http::StatusCode, db::AnyTransaction};
use serde_json::{Value, json};
use sha1::Sha1;
use sha2::{Digest, Sha256};

use crate::{
    activity_http::{Answer, error},
    engine,
};

const KIND: &str = "tool.apt_repository_remove";
const PATHS: [&str; 3] = ["source", "key", "pins"];

pub(super) async fn qualify(
    operation: i64,
    node: i64,
    definition: &Value,
) -> Result<Option<Vec<(String, Value)>>, Answer> {
    if !std::env::var("ORBIT_RUST_RECEIPT_PLANS")
        .is_ok_and(|plans| plans.split(',').any(|plan| plan == KIND))
        || !engine::supports_local_plan("tool.apt_repository_remove.r1").await
    {
        return Ok(None);
    }
    let report = tokio::time::timeout(Duration::from_secs(2), engine::node_report(node)).await;
    let Ok(Ok(report)) = report else {
        return Ok(None);
    };
    if !["actions", "node_targets"].iter().all(|field| {
        report[field].as_array().is_some_and(|actions| {
            ["file.read", "file.delete_if_digest"]
                .iter()
                .all(|action| actions.iter().any(|entry| entry == *action))
        })
    }) || !report["features"].as_array().is_some_and(|features| {
        features
            .iter()
            .any(|feature| feature == "file.read_content")
    }) {
        return Ok(None);
    }
    let Some(name) = definition["name"].as_str().filter(|name| safe_name(name)) else {
        return Err(foreign_file());
    };
    let paths = [
        format!("/etc/apt/sources.list.d/orbit-{name}.sources"),
        format!("/etc/apt/keyrings/orbit-{name}.gpg"),
        format!("/etc/apt/preferences.d/orbit-{name}.pref"),
    ];
    let read =
        |step: &'static str, input| engine::request_read(operation, node, step, "file.read", input);
    let observed = tokio::time::timeout(Duration::from_secs(4), async {
        tokio::join!(
            read(
                "repo-brew-read",
                json!({"path":"/home/linuxbrew/.linuxbrew"})
            ),
            read("repo-source-read", json!({"path":paths[0]})),
            read(
                "repo-key-read",
                json!({"path":paths[1], "content":{"offset":0,"length":8192}})
            ),
            read("repo-pins-read", json!({"path":paths[2]})),
        )
    })
    .await;
    let Ok((Ok(Some(brew)), Ok(Some(source)), Ok(Some(key)), Ok(Some(pins)))) = observed else {
        return Ok(None);
    };
    let [Some(brew), Some(source), Some(key), Some(pins)] =
        [brew, source, key, pins].map(read_output)
    else {
        return Ok(None);
    };
    if brew["state"] != "absent" {
        return Ok(None);
    }
    let Some((source_bytes, pins_bytes)) = rendered(definition, &paths[1]) else {
        return Err(foreign_file());
    };
    let expected_key = definition["signing_key"]["fingerprint"]
        .as_str()
        .ok_or_else(foreign_file)?;
    let mut steps = Vec::new();
    for (index, live) in [source, key, pins].into_iter().enumerate() {
        let path = &paths[index];
        let part = PATHS[index];
        if live["state"] == "absent" {
            continue;
        }
        let digest = live["sha256"].as_str().ok_or_else(foreign_file)?;
        if live["state"] != "present"
            || live["type"] != "file"
            || live["uid"] != 0
            || live["gid"] != 0
            || live["mode"] != "0644"
        {
            return Err(foreign_file());
        }
        let matches = match index {
            0 => hex::encode(Sha256::digest(source_bytes.as_bytes())) == digest,
            1 => live["content"]["base64"]
                .as_str()
                .and_then(|encoded| STANDARD.decode(encoded).ok())
                .is_some_and(|key| {
                    hex::encode(Sha256::digest(&key)) == digest
                        && primary_fingerprints(&key).is_some_and(|actual| actual == [expected_key])
                }),
            _ => hex::encode(Sha256::digest(pins_bytes.as_bytes())) == digest,
        };
        if !matches {
            return Err(foreign_file());
        }
        steps.push((format!("remove-{part}"), json!({"action":"file.delete_if_digest","input":{"path":path,"sha256":digest},"optional":true})));
    }
    for (part, path) in PATHS.into_iter().zip(paths) {
        steps.push((format!("check-{part}"), json!({"action":"file.read","input":{"path":path},"expect":{"state":"absent"},"optional":true})));
    }
    Ok(Some(steps))
}

fn read_output(receipt: Value) -> Option<Value> {
    if receipt["status"] != "output" {
        return None;
    }
    let output: Value = serde_json::from_str(receipt["stdout"].as_str()?).ok()?;
    output.is_object().then_some(output)
}

fn safe_name(name: &str) -> bool {
    name.len() <= 63
        && name.as_bytes().first().is_some_and(u8::is_ascii_lowercase)
        && name.split('-').all(|segment| {
            !segment.is_empty()
                && segment
                    .bytes()
                    .all(|byte| matches!(byte, b'a'..=b'z' | b'0'..=b'9'))
        })
}

fn rendered(definition: &Value, key_path: &str) -> Option<(String, String)> {
    let list = |field: &str| {
        definition[field]
            .as_array()?
            .iter()
            .map(Value::as_str)
            .collect::<Option<Vec<_>>>()
    };
    let uris = list("uris")?;
    let suites = list("suites")?.join(" ");
    let components = list("components")?.join(" ");
    let architectures = if definition["architectures"].is_null() {
        "amd64".into()
    } else {
        list("architectures")?.join(" ")
    };
    let source = format!(
        "Types: deb\nURIs: {}\nSuites: {suites}\nComponents: {components}\nArchitectures: {architectures}\nSigned-By: {key_path}\n",
        uris.join(" "),
    );
    let mut hosts = Vec::new();
    for uri in uris {
        let authority = uri.strip_prefix("https://")?.split('/').next()?;
        let host = match authority.strip_prefix('[') {
            Some(ipv6) => ipv6.split_once(']')?.0,
            None => authority.split(':').next()?,
        }
        .to_ascii_lowercase();
        if !hosts.contains(&host) {
            hosts.push(host);
        }
    }
    let pins = hosts
        .into_iter()
        .map(|host| format!("Package: *\nPin: origin \"{host}\"\nPin-Priority: 1\n"))
        .collect::<Vec<_>>()
        .join("\n");
    Some((source, pins))
}

fn primary_fingerprints(mut bytes: &[u8]) -> Option<Vec<String>> {
    let mut seeds = Vec::new();
    while let Some((&header, rest)) = bytes.split_first() {
        if header & 0x80 == 0 {
            return None;
        }
        let (tag, size, remaining) = if header & 0x40 != 0 {
            let (&length, tail) = rest.split_first()?;
            let (size, remaining) = match length {
                0..=191 => (usize::from(length), tail),
                192..=223 => (
                    ((usize::from(length) - 192) << 8) + usize::from(*tail.first()?) + 192,
                    &tail[1..],
                ),
                255 => (
                    u32::from_be_bytes(tail.get(..4)?.try_into().ok()?) as usize,
                    &tail[4..],
                ),
                _ => return None,
            };
            (header & 0x3f, size, remaining)
        } else {
            let width = *[1, 2, 4].get(usize::from(header & 3))?;
            let size = rest
                .get(..width)?
                .iter()
                .fold(0usize, |size, byte| (size << 8) | usize::from(*byte));
            ((header >> 2) & 15, size, &rest[width..])
        };
        let (body, remaining) = remaining.split_at_checked(size)?;
        bytes = remaining;
        if tag != 6 {
            continue;
        }
        let fingerprint = match *body.first()? {
            4 => {
                let mut hash = Sha1::new();
                hash.update([0x99]);
                hash.update(u16::try_from(size).ok()?.to_be_bytes());
                hash.update(body);
                hex::encode_upper(hash.finalize())
            }
            6 => {
                let mut hash = Sha256::new();
                hash.update([0x9b]);
                hash.update(u32::try_from(size).ok()?.to_be_bytes());
                hash.update(body);
                hex::encode_upper(hash.finalize())
            }
            _ => return None,
        };
        seeds.push(fingerprint);
    }
    Some(seeds)
}

pub(super) async fn bind(
    tx: &mut AnyTransaction<'_>,
    id: i64,
    node: i64,
    at: &str,
    steps: &[(String, Value)],
) -> laravel::Result<()> {
    let mut all = serde_json::Map::new();
    let mut after = json!([]);
    for (name, spec) in steps {
        let mut spec = spec.clone();
        spec["node"] = json!(node);
        tx.query("insert into operation_engine_steps (operation_id,name,node_id,action,target,after,status,sends,
            budget_ms,resend_ms,optional,success,created_at,updated_at)
            values (?,?,?,?,?,?,'pending',0,180000,10000,1,?,?,?)")
            .bind(id).bind(name).bind(node).bind(spec["action"].as_str()).bind(node.to_string()).bind(after.to_string())
            .bind(if spec["expect"].is_null() { "applied" } else { "output" })
            .bind(at).bind(at).statement().await?;
        all.insert(name.clone(), spec);
        after = json!([name]);
    }
    let fence = format!("node_tools:{node}:apt");
    let now = engine::now_ms();
    let state = json!({"swamp_run_id":format!("engine-{id}"),"engine":{
        "owner":"rust","start_pending":true,"admitted_ms":now,"budget_seconds":700,
        "deadline_ms":now+700_000,
        "receipt_plan":{"kind":KIND,"fence":fence,"steps":all}
    }});
    tx.query("update operations set sequence = sequence + 1, state = ? where id = ?")
        .bind(state.to_string())
        .bind(id)
        .statement()
        .await?;
    crate::firewall_notices::operation(tx, id, false, false).await?;
    Ok(())
}

pub(super) fn foreign_file() -> Answer {
    error(
        StatusCode::CONFLICT,
        "tool.repository_conflict",
        "A managed repository path contains an unexpected file.",
        json!({}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_file_state_from_the_signed_reply_envelope() {
        let reply = json!({"status":"output","stdout":"{\"state\":\"absent\"}"});
        assert_eq!(read_output(reply), Some(json!({"state":"absent"})));
        assert_eq!(read_output(json!({"status":"failed","stdout":"{}"})), None);
    }

    #[test]
    fn rejects_truncated_and_partial_packets() {
        assert_eq!(primary_fingerprints(&[0xc6, 3, 4, 0]), None);
        assert_eq!(primary_fingerprints(&[0xc6, 224, 4]), None);
        assert_eq!(primary_fingerprints(&[0xc6, 1, 4]).unwrap()[0].len(), 40);
        assert_eq!(primary_fingerprints(&[0xc6, 1, 6]).unwrap()[0].len(), 64);
    }

    #[test]
    fn cleans_paths_and_deduplicates_pin_origins() {
        assert!(safe_name("example-repo"));
        assert!(!safe_name("../example"));
        let definition = json!({"uris":["https://apt.example.test/one","https://apt.example.test:443/two"],
            "suites":["stable"],"components":["main"]});
        let (source, pins) = rendered(&definition, "/etc/apt/keyrings/orbit-example.gpg").unwrap();
        assert!(source.contains("Architectures: amd64\n"));
        assert_eq!(
            pins,
            "Package: *\nPin: origin \"apt.example.test\"\nPin-Priority: 1\n"
        );
    }
}
