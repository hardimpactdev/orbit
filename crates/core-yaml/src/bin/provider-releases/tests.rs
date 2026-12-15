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

fn pin(provider: Provider) -> Release {
    pin_at(provider, 0)
}

fn pin_at(provider: Provider, patch: u64) -> Release {
    match provider {
        ClaudeCode | Antigravity => Release {
            integrity: fixture(Codex, patch).integrity,
            ..fixture(provider, patch)
        },
        _ => fixture(provider, patch),
    }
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

#[test]
fn checked_in_pins_validate_for_all_providers() {
    let recipe = orbit_core_yaml::Recipe::parse(orbit_core_yaml::SOURCE).unwrap();
    for provider in PROVIDERS {
        let current = provider.pin().unwrap();
        provider.validate(&current, Source::Pin).unwrap();
        provider.validate(&current, Source::Baseline).unwrap();
    }
    let grok = GrokUnified.pin().unwrap();
    let grok_pkg = &recipe.packages["grok"];
    assert_eq!(
        grok.version.to_string(),
        grok_pkg.version.as_deref().unwrap()
    );
    assert_eq!(grok.url, grok_pkg.artifacts["GROK"].url);
    assert_eq!(
        grok.integrity,
        format!("sha256:{}", grok_pkg.artifacts["GROK"].sha256)
    );

    let agy = Antigravity.pin().unwrap();
    let agy_pkg = &recipe.packages["agy"];
    assert_eq!(agy.version.to_string(), agy_pkg.version.as_deref().unwrap());
    assert_eq!(agy.url, agy_pkg.artifacts["AGY"].url);
    assert_eq!(
        agy.integrity,
        format!("sha256:{}", agy_pkg.artifacts["AGY"].sha256)
    );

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
        Antigravity => Ok((
            pin(p),
            Release {
                url: fixture(p, 0).url.replace("1.0.0-123", "1.0.0-456"),
                ..fixture(p, 0)
            },
        )),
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
                    GrokUnified | Antigravity => Observation {
                        last_good: fixture(p, 0),
                        seen: fixture(p, 0),
                    },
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
                    GrokUnified | Antigravity => Observation {
                        last_good: fixture(p, 0),
                        seen: fixture(p, 0),
                    },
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
                    GrokUnified | Antigravity => Observation {
                        last_good: fixture(p, 0),
                        seen: fixture(p, 1),
                    },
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
        fixture(Antigravity, 0)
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
        Antigravity => Ok((
            Release {
                url: pin_at(p, 1).url.replace("1.0.1-123", "1.0.1-999"),
                ..pin_at(p, 1)
            },
            fixture(p, 2),
        )),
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
                    GrokUnified | Antigravity => Observation {
                        last_good: fixture(p, 0),
                        seen: fixture(p, 0),
                    },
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
                    GrokUnified | Antigravity => Observation {
                        last_good: fixture(p, 0),
                        seen: fixture(p, 0),
                    },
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
                    GrokUnified | Antigravity => Observation {
                        last_good: fixture(p, 0),
                        seen: fixture(p, 2),
                    },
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
                    GrokUnified | Antigravity => Observation {
                        last_good: fixture(p, 1),
                        seen: fixture(p, 1),
                    },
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
                    Antigravity => Observation {
                        last_good: fixture(p, 0),
                        seen: fixture(p, 0),
                    },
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
        Antigravity => Ok((
            Release {
                url: pin(p).url.replace("1.0.0-123", "1.0.0-999"),
                ..pin(p)
            },
            fixture(p, 1),
        )),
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
                    Antigravity => Observation {
                        last_good: fixture(p, 0),
                        seen: Release {
                            integrity: format!("sha512:{}", "c".repeat(128)),
                            ..fixture(p, 0)
                        },
                    },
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
