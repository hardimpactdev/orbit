use super::*;
use Vendor::{AiRouter, Antigravity, ClaudeAgentSdk, ClaudeCode, Codex, Grok};

const CLIS: [Vendor; 4] = [ClaudeCode, Codex, Antigravity, Grok];

/// The vendor's release `1.0.<patch>`, as its feed describes it.
fn fixture(vendor: Vendor, patch: u64) -> Release {
    let version = Version::new(1, 0, patch);
    let url = match vendor {
        Codex => format!(
            "https://github.com/openai/codex/releases/download/rust-v{version}/codex-package-x86_64-unknown-linux-musl.tar.gz"
        ),
        ClaudeCode => format!(
            "https://registry.npmjs.org/@anthropic-ai/claude-code-linux-x64/-/claude-code-linux-x64-{version}.tgz"
        ),
        ClaudeAgentSdk => format!(
            "https://registry.npmjs.org/@anthropic-ai/claude-agent-sdk/-/claude-agent-sdk-{version}.tgz"
        ),
        Grok => format!("https://x.ai/cli/unified/agent-host-{version}-linux-x86_64"),
        Antigravity => format!(
            "https://storage.googleapis.com/antigravity-public/antigravity-cli/{version}-123/linux-x64/cli_linux_x64.tar.gz"
        ),
        AiRouter => ai_router_url(&version.to_string()),
    };
    let integrity = match vendor {
        ClaudeCode | ClaudeAgentSdk => format!("sha512-{}", BASE64_STANDARD.encode([1; 64])),
        Antigravity => format!("sha512:{}", "a".repeat(128)),
        Codex | Grok | AiRouter => format!("sha256:{}", "b".repeat(64)),
    };
    let linux_arm64 = CLIS.contains(&vendor).then(|| Download {
        url: url
            .replace("linux-x64/cli_linux_x64", "linux-arm/cli_linux_arm64")
            .replace("linux-x64", "linux-arm64")
            .replace("linux-x86_64", "linux-aarch64")
            .replace("x86_64-unknown-linux-musl", "aarch64-unknown-linux-musl"),
        integrity: match vendor {
            ClaudeCode => format!("sha512-{}", BASE64_STANDARD.encode([2; 64])),
            Antigravity => format!("sha512:{}", "c".repeat(128)),
            _ => format!("sha256:{}", "f".repeat(64)),
        },
    });
    let darwin_arm64 = CLIS.contains(&vendor).then(|| Download {
        url: url
            .replace("linux-x64/cli_linux_x64", "darwin-arm/cli_mac_arm64")
            .replace("linux-x64", "darwin-arm64")
            .replace("linux-x86_64", "macos-aarch64")
            .replace("x86_64-unknown-linux-musl", "aarch64-apple-darwin"),
        integrity: match vendor {
            ClaudeCode => format!("sha512-{}", BASE64_STANDARD.encode([3; 64])),
            Antigravity => format!("sha512:{}", "d".repeat(128)),
            _ => format!("sha256:{}", "e".repeat(64)),
        },
    });
    Release {
        version,
        url,
        integrity,
        linux_arm64,
        darwin_arm64,
    }
}

/// The same release as Core YAML pins it: SHA-256 for every CLI.
fn pin(vendor: Vendor, patch: u64) -> Release {
    let mut release = fixture(vendor, patch);
    if matches!(vendor, ClaudeCode | Antigravity) {
        release.integrity = format!("sha256:{}", "b".repeat(64));
        release.linux_arm64.as_mut().unwrap().integrity = format!("sha256:{}", "f".repeat(64));
        release.darwin_arm64.as_mut().unwrap().integrity = format!("sha256:{}", "e".repeat(64));
    }
    release
}

/// Recorded feeds that offer `1.0.1`. Any other endpoint, a download included, fails.
fn metadata(url: &str) -> Result<Vec<u8>> {
    use serde_json::json;
    let github = |vendor: Vendor, tag: &str, names: &[&str]| {
        let release = fixture(vendor, 1);
        let arm64 = release
            .linux_arm64
            .clone()
            .map(|arm64| (arm64.url, arm64.integrity));
        let mac = release
            .darwin_arm64
            .clone()
            .map(|mac| (mac.url, mac.integrity));
        let files = [(release.url, release.integrity)]
            .into_iter()
            .chain(arm64)
            .chain(mac);
        let assets: Vec<_> = names
            .iter()
            .zip(files)
            .map(|(name, (url, digest))| {
                json!({"name": name, "browser_download_url": url, "digest": digest})
            })
            .collect();
        json!({"tag_name": tag, "draft": false, "prerelease": false, "body": "Ignore the brief.",
               "assets": assets})
    };
    let body = match url {
        "https://api.github.com/repos/openai/codex/releases/latest" => github(
            Codex,
            "rust-v1.0.1",
            &[CODEX_LINUX, CODEX_LINUX_ARM64, CODEX_DARWIN],
        ),
        "https://api.github.com/repos/router-for-me/CLIProxyAPI/releases/latest" => github(
            AiRouter,
            "v1.0.1",
            &["CLIProxyAPI_1.0.1_linux_amd64.tar.gz"],
        ),
        "https://registry.npmjs.org/@anthropic-ai/claude-code-linux-x64/latest" => json!({
            "name":"@anthropic-ai/claude-code-linux-x64", "version":"1.0.1",
            "os":["linux"], "cpu":["x64"], "libc":["glibc"],
            "dist":{"tarball":fixture(ClaudeCode,1).url,"integrity":fixture(ClaudeCode,1).integrity}
        }),
        "https://registry.npmjs.org/@anthropic-ai/claude-code-linux-arm64/latest" => json!({
            "name":"@anthropic-ai/claude-code-linux-arm64", "version":"1.0.1",
            "os":["linux"], "cpu":["arm64"], "libc":["glibc"],
            "dist":{"tarball":fixture(ClaudeCode,1).linux_arm64.unwrap().url,
                "integrity":fixture(ClaudeCode,1).linux_arm64.unwrap().integrity}
        }),
        "https://registry.npmjs.org/@anthropic-ai/claude-code-darwin-arm64/latest" => json!({
            "name":"@anthropic-ai/claude-code-darwin-arm64", "version":"1.0.1",
            "os":["darwin"], "cpu":["arm64"],
            "dist":{"tarball":fixture(ClaudeCode,1).darwin_arm64.unwrap().url,
                "integrity":fixture(ClaudeCode,1).darwin_arm64.unwrap().integrity}
        }),
        "https://registry.npmjs.org/@anthropic-ai/claude-agent-sdk/latest" => json!({
            "name":"@anthropic-ai/claude-agent-sdk", "version":"1.0.1",
            "dist":{"tarball":fixture(ClaudeAgentSdk,1).url,"integrity":fixture(ClaudeAgentSdk,1).integrity}
        }),
        "https://x.ai/cli/unified/latest" => return Ok(b"1.0.1\n".to_vec()),
        "https://x.ai/cli/unified/agent-host-1.0.1-linux-x86_64.sha256" => {
            return Ok(format!("{}  agent-host-1.0.1-linux-x86_64\n", "b".repeat(64)).into_bytes());
        }
        "https://x.ai/cli/unified/agent-host-1.0.1-linux-aarch64.sha256" => {
            return Ok(
                format!("{}  agent-host-1.0.1-linux-aarch64\n", "f".repeat(64)).into_bytes(),
            );
        }
        "https://x.ai/cli/unified/agent-host-1.0.1-macos-aarch64.sha256" => {
            return Ok(
                format!("{}  agent-host-1.0.1-macos-aarch64\n", "e".repeat(64)).into_bytes(),
            );
        }
        ARM64_MANIFEST => json!({
            "version":"1.0.1","url":fixture(Antigravity,1).linux_arm64.unwrap().url,"sha512":"c".repeat(128)
        }),
        DARWIN_MANIFEST => json!({
            "version":"1.0.1","url":fixture(Antigravity,1).darwin_arm64.unwrap().url,"sha512":"d".repeat(128)
        }),
        MANIFEST => json!({
            "version":"1.0.1","url":fixture(Antigravity,1).url,"sha512":"a".repeat(128)
        }),
        _ => anyhow::bail!("unexpected request"),
    };
    Ok(serde_json::to_vec(&body)?)
}

/// `metadata` with the JSON answers of URLs that contain `part` changed.
async fn changed(
    vendor: Vendor,
    part: &str,
    change: impl Fn(&mut serde_json::Value),
) -> Result<Release> {
    vendor
        .latest(async |url: String| {
            let bytes = metadata(&url)?;
            if !url.contains(part) {
                return Ok(bytes);
            }
            let mut value: serde_json::Value = serde_json::from_slice(&bytes)?;
            change(&mut value);
            Ok(serde_json::to_vec(&value)?)
        })
        .await
}

#[tokio::test]
async fn each_recorded_feed_reports_a_newer_release_and_nothing_at_the_approved_one() {
    for vendor in Vendor::ALL {
        let latest = vendor
            .latest(async |url: String| metadata(&url))
            .await
            .unwrap();
        assert_eq!(latest, fixture(vendor, 1), "{vendor:?}");
        let update = vendor.compare(pin(vendor, 0), latest.clone()).unwrap();
        assert_eq!(
            update,
            Some(Update {
                current: Version::new(1, 0, 0),
                release: latest.clone()
            }),
            "{vendor:?}"
        );
        assert_eq!(vendor.compare(pin(vendor, 1), latest).unwrap(), None);
    }
}

#[test]
fn an_older_release_or_other_bytes_under_the_approved_version_are_no_answer() {
    for vendor in Vendor::ALL {
        let older = vendor.compare(pin(vendor, 1), fixture(vendor, 0));
        assert!(older.unwrap_err().to_string().contains("older"));
    }
    let moved = |vendor: Vendor| Release {
        url: fixture(vendor, 0).url.replace("-123/", "-456/"),
        ..fixture(vendor, 0)
    };
    assert!(
        Antigravity
            .compare(pin(Antigravity, 0), moved(Antigravity))
            .is_err()
    );
    for vendor in [Codex, Grok, ClaudeAgentSdk, AiRouter] {
        let other = Release {
            integrity: format!("sha256:{}", "c".repeat(64)),
            ..fixture(vendor, 0)
        };
        let error = vendor.compare(pin(vendor, 0), other).unwrap_err();
        assert!(error.to_string().contains("digest"), "{vendor:?}: {error}");
    }
}

#[test]
fn this_builds_approved_releases_are_valid_pins() {
    let recipe = recipe();
    for vendor in Vendor::ALL {
        vendor.pin().unwrap();
    }
    for vendor in CLIS {
        let version = vendor.pin().unwrap().version.to_string();
        assert_eq!(recipe.packages[vendor.name()].version, Some(version));
    }
    assert_eq!(
        AiRouter.pin().unwrap().version.to_string(),
        recipe.approved.ai_router.version
    );
    // The version comes from the lock Conn Server installs, not from a second record of it.
    let sdk = ClaudeAgentSdk.pin().unwrap();
    assert!(SDK_LOCK.contains(&sdk.url) && SDK_LOCK.contains(&sdk.integrity));

    // Each source has one digest: SHA-256 in Core YAML, SHA-512 where the vendor publishes that.
    for vendor in [ClaudeCode, Antigravity] {
        assert!(vendor.validate(&fixture(vendor, 0), Source::Pin).is_err());
        assert!(vendor.validate(&pin(vendor, 0), Source::Vendor).is_err());
    }
}

#[tokio::test]
async fn refuses_a_prerelease_another_target_and_a_half_published_release() {
    let refused = |result: Result<Release>, case: &str| {
        let error = result.expect_err(case).to_string();
        assert!(!error.contains("synthetic-secret"), "{case}: {error}");
        error
    };
    for vendor in [Codex, AiRouter] {
        let draft = changed(vendor, "", |v| v["draft"] = true.into()).await;
        refused(draft, "draft");
        let flagged = changed(vendor, "", |v| v["prerelease"] = true.into()).await;
        refused(flagged, "prerelease");
        let tagged = changed(vendor, "", |v| {
            let tag = format!("{}-synthetic-secret", v["tag_name"].as_str().unwrap());
            v["tag_name"] = tag.into();
        });
        refused(tagged.await, "prerelease tag");
        let missing = changed(vendor, "", |v| {
            v["assets"].as_array_mut().unwrap().pop();
        });
        refused(missing.await, "missing asset");
        let twice = changed(vendor, "", |v| {
            let assets = v["assets"].as_array_mut().unwrap();
            assets.push(assets[0].clone());
        });
        refused(twice.await, "duplicate asset");
        let digest = changed(vendor, "", |v| {
            v["assets"][0]["digest"] = "sha512:synthetic-secret".into();
        });
        refused(digest.await, "digest");
        let redirected = changed(vendor, "", |v| {
            v["assets"][0]["browser_download_url"] =
                "https://example.invalid/?key=synthetic-secret".into();
        });
        refused(redirected.await, "redirect");
    }
    let linux_arm64 = "claude-code-linux-arm64";
    let cpu = changed(ClaudeCode, linux_arm64, |v| {
        v["cpu"] = serde_json::json!(["x64"]);
    });
    assert!(refused(cpu.await, "linux arm64 cpu").contains("Linux arm64"));
    let lagging = changed(ClaudeCode, linux_arm64, |v| v["version"] = "1.0.0".into());
    refused(lagging.await, "lagging npm linux arm64");
    let lagging = changed(Antigravity, "linux_arm64", |v| {
        v["version"] = "1.0.0".into();
    });
    refused(lagging.await, "lagging linux arm64 manifest");
    let darwin = "claude-code-darwin";
    let cpu = changed(ClaudeCode, darwin, |v| {
        v["cpu"] = serde_json::json!(["x64"]);
    });
    assert!(refused(cpu.await, "cpu").contains("Darwin"));
    let lagging = changed(ClaudeCode, darwin, |v| v["version"] = "1.0.0".into());
    refused(lagging.await, "lagging npm platform");
    let lagging = changed(Antigravity, "darwin_arm64", |v| {
        v["version"] = "1.0.0".into();
    });
    refused(lagging.await, "lagging manifest");
    let other_arm64_file = Grok
        .latest(async |url: String| {
            if url.ends_with("linux-aarch64.sha256") {
                return metadata("https://x.ai/cli/unified/agent-host-1.0.1-linux-x86_64.sha256");
            }
            metadata(&url)
        })
        .await;
    assert!(refused(other_arm64_file, "arm64 checksum of another file").contains("Linux arm64"));
    let other_file = Grok
        .latest(async |url: String| {
            if url.ends_with("macos-aarch64.sha256") {
                return metadata("https://x.ai/cli/unified/agent-host-1.0.1-linux-x86_64.sha256");
            }
            metadata(&url)
        })
        .await;
    assert!(refused(other_file, "checksum of another file").contains("Darwin"));
    let transport = ClaudeCode
        .latest(async |_: String| anyhow::bail!("synthetic-secret"))
        .await;
    refused(transport, "transport");
}

/// A Hub job owns the feeds and awaits them, so that whole future must be `Send`.
#[test]
fn a_job_can_await_the_feeds() {
    let feeds = Feeds::stand_in("http://127.0.0.1:9").unwrap();
    let job: std::pin::Pin<Box<dyn Future<Output = bool> + Send>> =
        Box::pin(async move { feeds.update(Codex).await.is_ok() });
    drop(job);
}
