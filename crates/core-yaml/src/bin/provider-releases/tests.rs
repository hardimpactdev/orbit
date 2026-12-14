use super::*;
use Provider::*;
use base64::prelude::{BASE64_STANDARD, Engine as _};
use semver::Version;
use std::os::unix::fs::MetadataExt as _;

fn fixture(provider: Provider, patch: u64) -> Release {
    let version = Version::new(1, 0, patch);
    let url = match provider {
        Codex => format!(
            "https://github.com/openai/codex/releases/download/rust-v{version}/codex-package-x86_64-unknown-linux-musl.tar.gz"
        ),
        ClaudeCode => format!(
            "https://registry.npmjs.org/@anthropic-ai/claude-code-linux-x64/-/claude-code-linux-x64-{version}.tgz"
        ),
        ClaudeAgentSdk => format!(
            "https://registry.npmjs.org/@anthropic-ai/claude-agent-sdk/-/claude-agent-sdk-{version}.tgz"
        ),
        GrokUnified => format!("https://x.ai/cli/unified/agent-host-{version}-linux-x86_64"),
        Antigravity => format!(
            "https://storage.googleapis.com/antigravity-public/antigravity-cli/{version}-123/linux-x64/cli_linux_x64.tar.gz"
        ),
    };
    let integrity = match provider {
        ClaudeCode | ClaudeAgentSdk => format!("sha512-{}", BASE64_STANDARD.encode([1; 64])),
        Antigravity => format!("sha512:{}", "a".repeat(128)),
        _ => format!("sha256:{}", "b".repeat(64)),
    };
    Release {
        version,
        url,
        integrity,
    }
}

fn pin(provider: Provider) -> Option<Release> {
    match provider {
        GrokUnified | Antigravity => None,
        ClaudeCode => Some(Release {
            integrity: fixture(Codex, 0).integrity,
            ..fixture(provider, 0)
        }),
        _ => Some(fixture(provider, 0)),
    }
}

// Any unexpected endpoint (including a payload request) fails the scan.
fn metadata(url: &str) -> Result<Vec<u8>> {
    use serde_json::json;
    let body = match url {
        "https://api.github.com/repos/openai/codex/releases/latest" => json!({
            "tag_name":"rust-v1.0.1", "draft":false, "prerelease":false,
            "assets":[{"name":"codex-package-x86_64-unknown-linux-musl.tar.gz",
                       "browser_download_url":fixture(Codex,1).url,"digest":fixture(Codex,1).integrity}]
        }),
        "https://registry.npmjs.org/@anthropic-ai/claude-code-linux-x64/latest" => json!({
            "name":"@anthropic-ai/claude-code-linux-x64", "version":"1.0.1",
            "os":["linux"], "cpu":["x64"], "libc":["glibc"],
            "dist":{"tarball":fixture(ClaudeCode,1).url,"integrity":fixture(ClaudeCode,1).integrity}
        }),
        "https://registry.npmjs.org/@anthropic-ai/claude-agent-sdk/latest" => json!({
            "name":"@anthropic-ai/claude-agent-sdk", "version":"1.0.1",
            "dist":{"tarball":fixture(ClaudeAgentSdk,1).url,"integrity":fixture(ClaudeAgentSdk,1).integrity}
        }),
        "https://x.ai/cli/unified/latest" => return Ok(b"1.0.1\n".to_vec()),
        "https://x.ai/cli/unified/agent-host-1.0.1-linux-x86_64.sha256" => {
            return Ok(format!("{}  agent-host-1.0.1-linux-x86_64\n", "b".repeat(64)).into_bytes());
        }
        "https://antigravity-cli-auto-updater-974169037036.us-central1.run.app/manifests/linux_amd64.json" =>
        {
            json!({
                "version":"1.0.1","url":fixture(Antigravity,1).url,"sha512":"a".repeat(128)
            })
        }
        _ => anyhow::bail!("unexpected request"),
    };
    Ok(serde_json::to_vec(&body)?)
}

#[tokio::test]
async fn reject_prerelease_flags_and_checksum_for_another_target() {
    let codex = Codex
        .latest(async |url| {
            let mut value: serde_json::Value = serde_json::from_slice(&metadata(url)?)?;
            value["prerelease"] = true.into();
            Ok(serde_json::to_vec(&value)?)
        })
        .await;
    assert!(codex.is_err());
    let grok = GrokUnified
        .latest(async |url| {
            if url.ends_with(".sha256") {
                return Ok(format!("{}  agent-host-1.0.1-linux-arm64", "b".repeat(64)).into_bytes());
            }
            metadata(url)
        })
        .await;
    assert!(grok.is_err());
}

#[tokio::test]
async fn simultaneous_releases_are_reported_once_and_replay_is_explicit() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state");
    let lookup = async |provider| {
        Ok((
            pin(provider),
            provider.latest(async |url| metadata(url)).await?,
        ))
    };
    let first = scan(&path, lookup).await.unwrap();
    assert!(first.errors.is_empty());
    assert_eq!(
        first.releases.keys().copied().collect::<Vec<_>>(),
        [Codex, ClaudeCode, ClaudeAgentSdk]
    );
    assert!(rerun(&path, GrokUnified).is_err());
    let inode = path.metadata().unwrap().ino();
    let quiet = scan(&path, lookup).await.unwrap();
    assert!(quiet.releases.is_empty() && quiet.errors.is_empty());
    assert_eq!(
        rerun(&path, Codex).unwrap().releases[&Codex],
        first.releases[&Codex]
    );
    assert_eq!(path.metadata().unwrap().ino(), inode);

    let next = scan(&path, async |provider| {
        if provider == ClaudeCode {
            anyhow::bail!("metadata HTTP 503");
        }
        Ok((pin(provider), fixture(provider, 2)))
    })
    .await
    .unwrap();
    assert_eq!(next.errors[&ClaudeCode], "metadata HTTP 503");
    assert_eq!(next.releases.len(), 4);
    assert_eq!(next.releases[&Codex].last_good, fixture(Codex, 0));
    assert_eq!(
        next.releases[&GrokUnified].last_good,
        fixture(GrokUnified, 1)
    );
    assert_eq!(
        rerun(&path, ClaudeCode).unwrap().releases[&ClaudeCode],
        first.releases[&ClaudeCode]
    );
}

#[tokio::test]
async fn failed_delivery_lists_only_saved_releases_for_explicit_replay() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state");
    let lookup = async |p| {
        if p == ClaudeCode {
            anyhow::bail!("metadata HTTP 503");
        }
        Ok((pin(p), fixture(p, 1)))
    };
    let report = scan(&path, lookup).await.unwrap();
    // Buffer the whole report, then fail when delivery flushes to the empty slice.
    let output = io::BufWriter::with_capacity(4096, &mut [][..]);
    let error = report.deliver(output).unwrap_err().to_string();
    assert!(error.contains("stdout") && error.contains("already saved"));
    assert_eq!(
        error.lines().skip(1).collect::<Vec<_>>(),
        [
            "  --state FILE --rerun codex",
            "  --state FILE --rerun claude-agent-sdk"
        ]
    );
    assert!(scan(&path, lookup).await.unwrap().releases.is_empty());
    for (provider, saved) in report.releases {
        assert_eq!(rerun(&path, provider).unwrap().releases[&provider], saved);
    }
}

#[tokio::test]
async fn invalid_updates_preserve_history_and_pin_catch_up_is_quiet() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state");
    scan(&path, async |p| Ok((pin(p), fixture(p, 2))))
        .await
        .unwrap();
    let before = fs::read(&path).unwrap();
    let bad = scan(&path, async |p| {
        let mut release = fixture(p, 2);
        match p {
            Codex => release = fixture(p, 1),
            ClaudeCode => release.integrity = format!("sha512-{}", BASE64_STANDARD.encode([2; 64])),
            ClaudeAgentSdk => release.integrity.clear(),
            GrokUnified => release.version.pre = "rc.1".parse().unwrap(),
            Antigravity => release.url = release.url.replace("linux-x64", "darwin-arm64"),
        }
        Ok((pin(p), release))
    })
    .await
    .unwrap();
    assert_eq!(bad.errors.len(), 5);
    assert!(bad.releases.is_empty());
    assert_eq!(fs::read(&path).unwrap(), before);
    let caught_up = scan(&path, async |p| {
        let current = if p == Codex {
            Some(fixture(p, 2))
        } else {
            pin(p)
        };
        Ok((current, fixture(p, 2)))
    })
    .await
    .unwrap();
    assert!(caught_up.errors.is_empty() && caught_up.releases.is_empty());
    assert!(rerun(&path, Codex).is_err());
}

#[tokio::test]
async fn corrupt_state_stops_before_lookup_or_replacement() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state");
    scan(&path, async |p| Ok((pin(p), fixture(p, 1))))
        .await
        .unwrap();
    let invalid = fs::read_to_string(&path)
        .unwrap()
        .replace("sha256:b", "sha256:c");
    for bytes in ["{", r#"{"linux_x86_64":{}}"#, &invalid] {
        fs::write(&path, bytes).unwrap();
        let mut called = false;
        assert!(
            scan(&path, async |p| {
                called = true;
                Ok((pin(p), fixture(p, 1)))
            })
            .await
            .is_err()
        );
        assert!(!called);
        assert_eq!(fs::read_to_string(&path).unwrap(), bytes);
    }
}
