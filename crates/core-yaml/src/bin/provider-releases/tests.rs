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
    let darwin_arm64 = match provider {
        ClaudeAgentSdk => None,
        _ => Some(feeds::Download {
            url: url
                .replace("linux-x64/cli_linux_x64", "darwin-arm/cli_mac_arm64")
                .replace("linux-x64", "darwin-arm64")
                .replace("linux-x86_64", "macos-aarch64")
                .replace("x86_64-unknown-linux-musl", "aarch64-apple-darwin"),
            integrity: match provider {
                ClaudeCode => format!("sha512-{}", BASE64_STANDARD.encode([3; 64])),
                Antigravity => format!("sha512:{}", "d".repeat(128)),
                _ => format!("sha256:{}", "e".repeat(64)),
            },
        }),
    };
    Release {
        version,
        url,
        integrity,
        darwin_arm64,
    }
}

fn other_build(mut release: Release, build: &str) -> Release {
    release.url = release.url.replace("-123/", &format!("-{build}/"));
    let mac = release.darwin_arm64.as_mut().unwrap();
    mac.url = mac.url.replace("-123/", &format!("-{build}/"));
    release
}

fn pin(provider: Provider) -> Release {
    pin_at(provider, 0)
}

fn pin_at(provider: Provider, patch: u64) -> Release {
    let mut release = fixture(provider, patch);
    if matches!(provider, ClaudeCode | Antigravity) {
        release.integrity = format!("sha256:{}", "b".repeat(64));
        release.darwin_arm64.as_mut().unwrap().integrity = format!("sha256:{}", "e".repeat(64));
    }
    release
}

fn linux_only(mut history: Observation) -> Observation {
    history.last_good.darwin_arm64 = None;
    history.seen.darwin_arm64 = None;
    history
}

fn write_state(path: &Path, observations: BTreeMap<Provider, Option<Observation>>) {
    let mut state = State {
        linux_x86_64: observations,
        checksum: String::new(),
    };
    state.checksum = state.checksum().unwrap();
    fs::write(path, serde_json::to_vec_pretty(&state).unwrap()).unwrap();
}

// Any unexpected endpoint (including a payload request) fails the scan.
fn metadata(url: &str) -> Result<Vec<u8>> {
    use serde_json::json;
    let body = match url {
        "https://api.github.com/repos/openai/codex/releases/latest" => json!({
            "tag_name":"rust-v1.0.1", "draft":false, "prerelease":false,
            "assets":[{"name":"codex-package-x86_64-unknown-linux-musl.tar.gz",
                       "browser_download_url":fixture(Codex,1).url,"digest":fixture(Codex,1).integrity},
                      {"name":"codex-package-aarch64-apple-darwin.tar.gz",
                       "browser_download_url":fixture(Codex,1).darwin_arm64.unwrap().url,
                       "digest":format!("sha256:{}", "e".repeat(64))}]
        }),
        "https://registry.npmjs.org/@anthropic-ai/claude-code-linux-x64/latest" => json!({
            "name":"@anthropic-ai/claude-code-linux-x64", "version":"1.0.1",
            "os":["linux"], "cpu":["x64"], "libc":["glibc"],
            "dist":{"tarball":fixture(ClaudeCode,1).url,"integrity":fixture(ClaudeCode,1).integrity}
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
        "https://x.ai/cli/unified/agent-host-1.0.1-macos-aarch64.sha256" => {
            return Ok(
                format!("{}  agent-host-1.0.1-macos-aarch64\n", "e".repeat(64)).into_bytes(),
            );
        }
        "https://antigravity-cli-auto-updater-974169037036.us-central1.run.app/manifests/darwin_arm64.json" =>
        {
            json!({
                "version":"1.0.1","url":fixture(Antigravity,1).darwin_arm64.unwrap().url,"sha512":"d".repeat(128)
            })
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

#[test]
fn checked_in_pins_validate_for_all_providers() {
    let recipe = orbit_core_yaml::Recipe::parse(orbit_core_yaml::SOURCE).unwrap();
    for provider in PROVIDERS {
        let current = provider.pin().unwrap();
        provider.validate(&current, Source::Pin).unwrap();
        provider.validate(&current, Source::Baseline).unwrap();
    }
    for (provider, name, key) in [
        (ClaudeCode, "claude-code", "CLAUDE_CODE"),
        (Codex, "codex", "CODEX"),
        (GrokUnified, "grok", "GROK"),
        (Antigravity, "agy", "AGY"),
    ] {
        let pin = provider.pin().unwrap();
        let package = &recipe.packages[name];
        assert_eq!(pin.version.to_string(), package.version.as_deref().unwrap());
        let mac = pin.darwin_arm64.unwrap();
        for (key, url, integrity) in [
            (key.to_owned(), pin.url, pin.integrity),
            (format!("{key}_DARWIN_ARM64"), mac.url, mac.integrity),
        ] {
            let artifact = &package.artifacts[&key];
            assert_eq!(url, artifact.url);
            assert_eq!(integrity, format!("sha256:{}", artifact.sha256));
        }
    }
    assert!(ClaudeAgentSdk.pin().unwrap().darwin_arm64.is_none());

    // Strict source-specific digest validation: recipe pin is SHA-256, vendor manifest is SHA-512.
    assert!(
        Antigravity
            .validate(&fixture(Antigravity, 0), Source::Pin)
            .is_err()
    );
    assert!(
        Antigravity
            .validate(&pin(Antigravity), Source::Vendor)
            .is_err()
    );
    assert!(
        GrokUnified
            .validate(
                &Release {
                    integrity: fixture(Antigravity, 0).integrity,
                    ..fixture(GrokUnified, 0)
                },
                Source::Pin
            )
            .is_err()
    );
    assert!(
        GrokUnified
            .validate(
                &Release {
                    integrity: fixture(Antigravity, 0).integrity,
                    ..fixture(GrokUnified, 0)
                },
                Source::Vendor
            )
            .is_err()
    );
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
        [Codex, ClaudeCode, ClaudeAgentSdk, GrokUnified, Antigravity]
    );
    assert_eq!(first.releases[&GrokUnified].last_good, pin(GrokUnified));
    assert_eq!(first.releases[&Antigravity].last_good, pin(Antigravity));
    assert_eq!(
        rerun(&path, GrokUnified).unwrap().releases[&GrokUnified],
        first.releases[&GrokUnified]
    );
    assert_eq!(
        rerun(&path, Antigravity).unwrap().releases[&Antigravity],
        first.releases[&Antigravity]
    );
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
    assert_eq!(next.releases[&Codex].last_good, pin(Codex));
    assert_eq!(next.releases[&GrokUnified].last_good, pin(GrokUnified));
    assert_eq!(next.releases[&Antigravity].last_good, pin(Antigravity));
    assert_eq!(
        rerun(&path, ClaudeCode).unwrap().releases[&ClaudeCode],
        first.releases[&ClaudeCode]
    );
}

#[tokio::test]
async fn first_scan_no_change_and_negative_controls_for_grok_and_antigravity() {
    let dir = tempfile::tempdir().unwrap();
    let quiet_path = dir.path().join("quiet");
    let no_change = scan(&quiet_path, async |p| Ok((pin(p), fixture(p, 0))))
        .await
        .unwrap();
    assert!(no_change.errors.is_empty() && no_change.releases.is_empty());
    for provider in PROVIDERS {
        assert!(rerun(&quiet_path, provider).is_err(), "{provider:?}");
    }
    let inode = quiet_path.metadata().unwrap().ino();
    let repeat = scan(&quiet_path, async |p| Ok((pin(p), fixture(p, 0))))
        .await
        .unwrap();
    assert!(repeat.errors.is_empty() && repeat.releases.is_empty());
    assert_eq!(quiet_path.metadata().unwrap().ino(), inode);

    // Negative first-scan cases must fail and never record bogus baselines.
    let bad_path = dir.path().join("bad");
    let bad = scan(&bad_path, async |p| match p {
        // Vendor behind recipe pin.
        GrokUnified => Ok((pin_at(p, 1), fixture(p, 0))),
        // Same-version Antigravity build URL mismatch (SHA-256 pin vs SHA-512 vendor).
        Antigravity => Ok((pin(p), other_build(fixture(p, 0), "456"))),
        _ => Ok((pin(p), fixture(p, 0))),
    })
    .await
    .unwrap();
    assert!(bad.releases.is_empty());
    assert_eq!(bad.errors[&GrokUnified], "vendor downgrade");
    assert_eq!(bad.errors[&Antigravity], "URL differs from baseline");
    assert!(rerun(&bad_path, GrokUnified).is_err());
    assert!(rerun(&bad_path, Antigravity).is_err());

    let bad_digest_path = dir.path().join("bad-digest");
    let bad_digest = scan(&bad_digest_path, async |p| match p {
        // Same-version Grok SHA-256 mismatch.
        GrokUnified => Ok((
            pin(p),
            Release {
                integrity: format!("sha256:{}", "c".repeat(64)),
                ..fixture(p, 0)
            },
        )),
        // Antigravity vendor feeding SHA-256 instead of manifest SHA-512.
        Antigravity => Ok((pin(p), pin(p))),
        // Antigravity pin feeding SHA-512 instead of recipe SHA-256 (tested via Codex slot below).
        _ => Ok((pin(p), fixture(p, 0))),
    })
    .await
    .unwrap();
    assert!(bad_digest.releases.is_empty());
    assert_eq!(
        bad_digest.errors[&GrokUnified],
        "integrity or URL differs from baseline"
    );
    assert_eq!(bad_digest.errors[&Antigravity], "invalid integrity");

    let bad_pin_path = dir.path().join("bad-pin");
    let bad_pin = scan(&bad_pin_path, async |p| match p {
        // Antigravity recipe pin must be SHA-256, never SHA-512.
        Antigravity => Ok((fixture(p, 0), fixture(p, 0))),
        _ => Ok((pin(p), fixture(p, 0))),
    })
    .await
    .unwrap();
    assert!(bad_pin.releases.is_empty());
    assert_eq!(bad_pin.errors[&Antigravity], "invalid integrity");
}

#[tokio::test]
async fn migration_from_unpinned_state_preserves_invariants() {
    let dir = tempfile::tempdir().unwrap();

    // 1. Saved unpinned state equals recipe (mirrors real state): vendor == recipe is quiet and
    //    migrates Antigravity last_good one-way from SHA-512 to recipe SHA-256; post-migration
    //    pin integrity mutation at the same version is still rejected.
    let eq_path = dir.path().join("unpinned-eq");
    write_state(
        &eq_path,
        PROVIDERS
            .map(|p| {
                let obs = match p {
                    GrokUnified | Antigravity => linux_only(Observation {
                        last_good: fixture(p, 0),
                        seen: fixture(p, 0),
                    }),
                    _ => Observation {
                        last_good: pin(p),
                        seen: fixture(p, 0),
                    },
                };
                (p, Some(obs))
            })
            .into(),
    );
    let migrated = scan(&eq_path, async |p| Ok((pin(p), fixture(p, 0))))
        .await
        .unwrap();
    assert!(migrated.errors.is_empty() && migrated.releases.is_empty());
    assert!(rerun(&eq_path, Antigravity).is_err());
    assert!(rerun(&eq_path, GrokUnified).is_err());
    let loaded = State::load(&eq_path).unwrap();
    assert_eq!(
        loaded.linux_x86_64[&Antigravity]
            .as_ref()
            .unwrap()
            .last_good,
        pin(Antigravity)
    );
    let inode = eq_path.metadata().unwrap().ino();
    let quiet = scan(&eq_path, async |p| Ok((pin(p), fixture(p, 0))))
        .await
        .unwrap();
    assert!(quiet.errors.is_empty() && quiet.releases.is_empty());
    assert_eq!(eq_path.metadata().unwrap().ino(), inode);

    let mutated_pin = scan(&eq_path, async |p| match p {
        Antigravity => Ok((
            Release {
                integrity: format!("sha256:{}", "c".repeat(64)),
                ..pin(p)
            },
            fixture(p, 0),
        )),
        _ => Ok((pin(p), fixture(p, 0))),
    })
    .await
    .unwrap();
    assert_eq!(
        mutated_pin.errors[&Antigravity],
        "integrity or URL changed at same version"
    );

    // 2. Saved unpinned state equals recipe, vendor now exceeds recipe: reports update cleanly.
    let advance_path = dir.path().join("unpinned-advance");
    write_state(
        &advance_path,
        PROVIDERS
            .map(|p| {
                let obs = match p {
                    GrokUnified | Antigravity => linux_only(Observation {
                        last_good: fixture(p, 0),
                        seen: fixture(p, 0),
                    }),
                    _ => Observation {
                        last_good: pin(p),
                        seen: fixture(p, 0),
                    },
                };
                (p, Some(obs))
            })
            .into(),
    );
    let advanced = scan(&advance_path, async |p| match p {
        GrokUnified | Antigravity => Ok((pin(p), fixture(p, 1))),
        _ => Ok((pin(p), fixture(p, 0))),
    })
    .await
    .unwrap();
    assert!(advanced.errors.is_empty());
    assert_eq!(
        advanced.releases.keys().copied().collect::<Vec<_>>(),
        [GrokUnified, Antigravity]
    );
    assert_eq!(advanced.releases[&Antigravity].last_good, pin(Antigravity));
    assert_eq!(
        advanced.releases[&Antigravity].seen,
        fixture(Antigravity, 1)
    );

    // 3. Saved unpinned state already has a pending report (1.0.0 -> 1.0.1) while recipe is 1.0.0:
    //    --rerun works before scan; scanning with vendor still 1.0.1 neither re-reports nor drops
    //    the pending comparison.
    let pending_path = dir.path().join("unpinned-pending");
    write_state(
        &pending_path,
        PROVIDERS
            .map(|p| {
                let obs = match p {
                    GrokUnified | Antigravity => linux_only(Observation {
                        last_good: fixture(p, 0),
                        seen: fixture(p, 1),
                    }),
                    _ => Observation {
                        last_good: pin(p),
                        seen: fixture(p, 0),
                    },
                };
                (p, Some(obs))
            })
            .into(),
    );
    assert_eq!(
        rerun(&pending_path, Antigravity).unwrap().releases[&Antigravity].last_good,
        Release {
            darwin_arm64: None,
            ..fixture(Antigravity, 0)
        }
    );
    let still_pending = scan(&pending_path, async |p| match p {
        GrokUnified | Antigravity => Ok((pin(p), fixture(p, 1))),
        _ => Ok((pin(p), fixture(p, 0))),
    })
    .await
    .unwrap();
    assert!(still_pending.errors.is_empty() && still_pending.releases.is_empty());
    assert_eq!(
        rerun(&pending_path, Antigravity).unwrap().releases[&Antigravity],
        Observation {
            last_good: pin(Antigravity),
            seen: fixture(Antigravity, 1),
        }
    );
    assert_eq!(
        rerun(&pending_path, GrokUnified).unwrap().releases[&GrokUnified],
        Observation {
            last_good: pin(GrokUnified),
            seen: fixture(GrokUnified, 1),
        }
    );

    // 4. Older unpinned baseline (1.0.0 -> 1.0.1) where recipe caught up to 1.0.1:
    //    mismatched Antigravity build URL is rejected; matching URL catches up quietly.
    let catchup_path = dir.path().join("unpinned-catchup");
    fs::copy(&pending_path, &catchup_path).unwrap();
    let before_catchup = fs::read(&catchup_path).unwrap();
    let wrong_build = scan(&catchup_path, async |p| match p {
        Antigravity => Ok((other_build(pin_at(p, 1), "999"), fixture(p, 2))),
        GrokUnified => Ok((pin_at(p, 1), fixture(p, 1))),
        _ => Ok((pin(p), fixture(p, 0))),
    })
    .await
    .unwrap();
    assert_eq!(
        wrong_build.errors[&Antigravity],
        "URL changed at same version"
    );
    assert_eq!(
        State::load(&catchup_path).unwrap().linux_x86_64[&Antigravity],
        State::load(&pending_path).unwrap().linux_x86_64[&Antigravity]
    );
    fs::write(&catchup_path, &before_catchup).unwrap();
    let caught_up = scan(&catchup_path, async |p| match p {
        GrokUnified | Antigravity => Ok((pin_at(p, 1), fixture(p, 1))),
        _ => Ok((pin(p), fixture(p, 0))),
    })
    .await
    .unwrap();
    assert!(caught_up.errors.is_empty() && caught_up.releases.is_empty());
    assert!(rerun(&catchup_path, Antigravity).is_err());
    assert!(rerun(&catchup_path, GrokUnified).is_err());

    // 4b. Older unpinned baseline (1.0.0) below current recipe (1.0.1):
    //     vendor == recipe (1.0.1) migrates quietly; vendor > recipe (1.0.2) reports 1.0.1 -> 1.0.2;
    //     prior pending (1.0.0 -> 1.0.2) with recipe 1.0.1 stays pending without re-reporting.
    let older_eq_path = dir.path().join("unpinned-older-eq");
    write_state(
        &older_eq_path,
        PROVIDERS
            .map(|p| {
                let obs = match p {
                    GrokUnified | Antigravity => linux_only(Observation {
                        last_good: fixture(p, 0),
                        seen: fixture(p, 0),
                    }),
                    _ => Observation {
                        last_good: pin(p),
                        seen: fixture(p, 0),
                    },
                };
                (p, Some(obs))
            })
            .into(),
    );
    let older_eq = scan(&older_eq_path, async |p| match p {
        GrokUnified | Antigravity => Ok((pin_at(p, 1), fixture(p, 1))),
        _ => Ok((pin(p), fixture(p, 0))),
    })
    .await
    .unwrap();
    assert!(older_eq.errors.is_empty() && older_eq.releases.is_empty());
    assert!(rerun(&older_eq_path, GrokUnified).is_err());
    assert!(rerun(&older_eq_path, Antigravity).is_err());

    let older_exceeds_path = dir.path().join("unpinned-older-exceeds");
    write_state(
        &older_exceeds_path,
        PROVIDERS
            .map(|p| {
                let obs = match p {
                    GrokUnified | Antigravity => linux_only(Observation {
                        last_good: fixture(p, 0),
                        seen: fixture(p, 0),
                    }),
                    _ => Observation {
                        last_good: pin(p),
                        seen: fixture(p, 0),
                    },
                };
                (p, Some(obs))
            })
            .into(),
    );
    let older_exceeds = scan(&older_exceeds_path, async |p| match p {
        GrokUnified | Antigravity => Ok((pin_at(p, 1), fixture(p, 2))),
        _ => Ok((pin(p), fixture(p, 0))),
    })
    .await
    .unwrap();
    assert!(older_exceeds.errors.is_empty());
    assert_eq!(
        older_exceeds.releases.keys().copied().collect::<Vec<_>>(),
        [GrokUnified, Antigravity]
    );
    assert_eq!(
        older_exceeds.releases[&Antigravity],
        Observation {
            last_good: pin_at(Antigravity, 1),
            seen: fixture(Antigravity, 2),
        }
    );

    let older_pending_path = dir.path().join("unpinned-older-pending");
    write_state(
        &older_pending_path,
        PROVIDERS
            .map(|p| {
                let obs = match p {
                    GrokUnified | Antigravity => linux_only(Observation {
                        last_good: fixture(p, 0),
                        seen: fixture(p, 2),
                    }),
                    _ => Observation {
                        last_good: pin(p),
                        seen: fixture(p, 0),
                    },
                };
                (p, Some(obs))
            })
            .into(),
    );
    let older_pending = scan(&older_pending_path, async |p| match p {
        GrokUnified | Antigravity => Ok((pin_at(p, 1), fixture(p, 2))),
        _ => Ok((pin(p), fixture(p, 0))),
    })
    .await
    .unwrap();
    assert!(older_pending.errors.is_empty() && older_pending.releases.is_empty());
    assert_eq!(
        rerun(&older_pending_path, Antigravity).unwrap().releases[&Antigravity],
        Observation {
            last_good: pin_at(Antigravity, 1),
            seen: fixture(Antigravity, 2),
        }
    );

    // 5. Negative migration controls: rollback below saved unpinned baseline, same-version URL
    //    mismatch during SHA-512 -> SHA-256 migration (even when vendor advances), and corrupt
    //    legacy same-version SHA-512.
    let ahead_path = dir.path().join("unpinned-ahead");
    write_state(
        &ahead_path,
        PROVIDERS
            .map(|p| {
                let obs = match p {
                    GrokUnified | Antigravity => linux_only(Observation {
                        last_good: fixture(p, 1),
                        seen: fixture(p, 1),
                    }),
                    _ => Observation {
                        last_good: pin(p),
                        seen: fixture(p, 0),
                    },
                };
                (p, Some(obs))
            })
            .into(),
    );
    let before_ahead = fs::read(&ahead_path).unwrap();
    let rollback = scan(&ahead_path, async |p| match p {
        GrokUnified | Antigravity => Ok((pin(p), fixture(p, 1))),
        _ => Ok((pin(p), fixture(p, 0))),
    })
    .await
    .unwrap();
    assert!(rollback.releases.is_empty());
    assert_eq!(rollback.errors[&GrokUnified], "version downgrade");
    assert_eq!(rollback.errors[&Antigravity], "version downgrade");
    assert_eq!(fs::read(&ahead_path).unwrap(), before_ahead);

    let bad_url_mig_path = dir.path().join("unpinned-bad-url");
    write_state(
        &bad_url_mig_path,
        PROVIDERS
            .map(|p| {
                let obs = match p {
                    Antigravity => linux_only(Observation {
                        last_good: fixture(p, 0),
                        seen: fixture(p, 0),
                    }),
                    _ => Observation {
                        last_good: pin(p),
                        seen: fixture(p, 0),
                    },
                };
                (p, Some(obs))
            })
            .into(),
    );
    let before_bad_url = fs::read(&bad_url_mig_path).unwrap();
    let bad_url_mig = scan(&bad_url_mig_path, async |p| match p {
        Antigravity => Ok((other_build(pin(p), "999"), fixture(p, 1))),
        _ => Ok((pin(p), fixture(p, 0))),
    })
    .await
    .unwrap();
    assert_eq!(
        bad_url_mig.errors[&Antigravity],
        "integrity or URL changed at same version"
    );
    assert_eq!(fs::read(&bad_url_mig_path).unwrap(), before_bad_url);

    let bad_legacy_path = dir.path().join("unpinned-bad-sha512");
    write_state(
        &bad_legacy_path,
        PROVIDERS
            .map(|p| {
                let obs = match p {
                    Antigravity => linux_only(Observation {
                        last_good: fixture(p, 0),
                        seen: Release {
                            integrity: format!("sha512:{}", "c".repeat(128)),
                            ..fixture(p, 0)
                        },
                    }),
                    _ => Observation {
                        last_good: pin(p),
                        seen: fixture(p, 0),
                    },
                };
                (p, Some(obs))
            })
            .into(),
    );
    assert!(State::load(&bad_legacy_path).is_err());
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
            "  --state FILE --rerun claude-agent-sdk",
            "  --state FILE --rerun grok-unified",
            "  --state FILE --rerun antigravity"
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
        let current = if matches!(p, Codex | GrokUnified | Antigravity) {
            pin_at(p, 2)
        } else {
            pin(p)
        };
        Ok((current, fixture(p, 2)))
    })
    .await
    .unwrap();
    assert!(caught_up.errors.is_empty() && caught_up.releases.is_empty());
    assert!(rerun(&path, Codex).is_err());
    assert!(rerun(&path, GrokUnified).is_err());
    assert!(rerun(&path, Antigravity).is_err());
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

#[tokio::test]
async fn incomplete_pairs_leave_linux_history_replayable_and_do_not_block_the_sdk() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state");
    write_state(
        &path,
        PROVIDERS
            .map(|p| {
                (
                    p,
                    Some(linux_only(Observation {
                        last_good: pin(p),
                        seen: fixture(p, u64::from(p != ClaudeAgentSdk)),
                    })),
                )
            })
            .into(),
    );
    let saved = State::load(&path).unwrap();
    let partial = scan(&path, async |p| {
        let latest = p
            .latest(async |url| {
                if url.contains("claude-code-darwin") {
                    anyhow::bail!("synthetic-secret");
                }
                if url.ends_with("macos-aarch64.sha256") {
                    return metadata(
                        "https://x.ai/cli/unified/agent-host-1.0.1-linux-x86_64.sha256",
                    );
                }
                let bytes = metadata(url)?;
                if url.contains("github.com") || url.ends_with("darwin_arm64.json") {
                    let mut value: serde_json::Value = serde_json::from_slice(&bytes)?;
                    if url.contains("github.com") {
                        value["assets"].as_array_mut().unwrap().pop();
                    } else {
                        value["version"] = "1.0.2".into();
                    }
                    return Ok(serde_json::to_vec(&value)?);
                }
                Ok(bytes)
            })
            .await?;
        Ok((pin(p), latest))
    })
    .await
    .unwrap();
    assert_eq!(partial.errors.len(), 4);
    assert_eq!(
        partial.releases.keys().copied().collect::<Vec<_>>(),
        [ClaudeAgentSdk]
    );
    let mut output = Vec::new();
    partial.deliver(&mut output).unwrap();
    assert!(
        !String::from_utf8(output)
            .unwrap()
            .contains("synthetic-secret")
    );
    for (p, error) in partial.errors {
        assert!(error.contains("Darwin"), "{p:?}: {error}");
        let replay = rerun(&path, p).unwrap();
        assert_eq!(Some(&replay.releases[&p]), saved.linux_x86_64[&p].as_ref());
        assert!(replay.releases[&p].seen.darwin_arm64.is_none());
    }

    // The first complete observation enriches the existing pending comparison silently.
    let complete = scan(&path, async |p| {
        Ok((pin(p), p.latest(async |url| metadata(url)).await?))
    })
    .await
    .unwrap();
    let mut output = Vec::new();
    complete.deliver(&mut output).unwrap();
    assert_eq!(output, Vec::<u8>::new());
    for p in PROVIDERS {
        let replay = rerun(&path, p).unwrap();
        assert_eq!(
            replay.releases[&p],
            Observation {
                last_good: pin(p),
                seen: fixture(p, 1)
            }
        );
    }
}

#[tokio::test]
async fn darwin_integrity_changes_and_malformed_pairs_cannot_advance_state() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state");
    scan(&path, async |p| Ok((pin(p), fixture(p, 1))))
        .await
        .unwrap();
    let before = fs::read(&path).unwrap();
    let report = scan(&path, async |p| {
        let mut baseline = pin(p);
        let mut seen = fixture(p, 1);
        match p {
            Codex => {
                seen.darwin_arm64.as_mut().unwrap().integrity =
                    format!("sha256:{}", "9".repeat(64));
            }
            ClaudeCode => {
                seen.darwin_arm64.as_mut().unwrap().integrity =
                    format!("sha256:{}", "e".repeat(64));
            }
            Antigravity => {
                seen.darwin_arm64.as_mut().unwrap().url =
                    other_build(fixture(p, 1), "987").darwin_arm64.unwrap().url;
            }
            GrokUnified => {
                baseline.darwin_arm64.as_mut().unwrap().integrity =
                    format!("sha256:{}", "1".repeat(64));
            }
            ClaudeAgentSdk => return Ok((baseline, seen)),
        }
        Ok((baseline, seen))
    })
    .await
    .unwrap();
    assert_eq!(report.errors.len(), 4);
    assert!(report.releases.is_empty());
    assert_eq!(before, fs::read(&path).unwrap());
}

#[tokio::test]
async fn reject_wrong_npm_target_and_duplicate_or_redirected_codex_assets() {
    for case in ["cpu", "libc", "digest", "duplicate", "redirect"] {
        let provider = if matches!(case, "cpu" | "libc") {
            ClaudeCode
        } else {
            Codex
        };
        let result = provider
            .latest(async |url| {
                let bytes = metadata(url)?;
                if url.contains("linux-x64") {
                    return Ok(bytes);
                }
                let mut value: serde_json::Value = serde_json::from_slice(&bytes)?;
                match case {
                    "cpu" => value["cpu"] = serde_json::json!(["x64"]),
                    "libc" => value["libc"] = serde_json::json!(["glibc"]),
                    "digest" => {
                        value["assets"][1]["digest"] = fixture(Antigravity, 1).integrity.into();
                    }
                    "duplicate" => {
                        let assets = value["assets"].as_array_mut().unwrap();
                        assets.push(assets[1].clone());
                    }
                    _ => {
                        value["assets"][1]["browser_download_url"] =
                            "https://example.invalid/?key=synthetic-secret".into();
                    }
                }
                Ok(serde_json::to_vec(&value)?)
            })
            .await;
        assert!(
            !result.unwrap_err().to_string().contains("synthetic-secret"),
            "{case}"
        );
    }
}
