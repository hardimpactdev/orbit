use std::fs::{self, Permissions};
use std::io::Write as _;
use std::os::unix::fs::symlink;
use std::path::Path;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};
use std::time::Duration;

use chrono::{TimeDelta, Utc};
use data_encoding::HEXLOWER;
use laravel::Application;
use orbit_gateway_core::db::{self, Status, activities, idempotency as idb, tools};
use orbit_gateway_core::macos_signing::{
    APPROVED_REPOSITORY, SignError, SignedCefRuntimeBinding, SigningTimeouts, error_code,
    hub_caller,
};
use orbit_proto::macos_signing::{
    AppSignReceipt, ApprovedBundle, ApprovedChromium, BinarySignReceipt, CEF_ASSET_NAME,
    CEF_FRAMEWORK_IDENTIFIER, CEF_FRAMEWORK_NAME, CEF_PACKAGE_ROOT_NAME, CEF_PLATFORM,
    CEF_RELEASE_TAG, CEF_UPSTREAM_BYTES, CEF_UPSTREAM_SHA256, CEF_VERSION,
    COMMANDER_FLAT_CEF_HELPERS, COMMANDER_FLAT_CEF_WITH_PANEL_SERVICE_HELPERS,
    COMMANDER_NESTED_CEF_HOST_HELPERS, COMMANDER_NESTED_CEF_HOST_WITH_PANEL_SERVICE_HELPERS,
    ChromiumSignReceipt, OutputObjectRef, SIGNING_HOST, Sha256Hex, SignOrder, TRUSTED_TEAM_ID,
};
use orbit_proto::{action, object};
use serde_json::json;
use sha2::Sha256;

use super::*;
use crate::api::tests::{GatewayRequests as _, SERVING_NODE, record_serving, state};
use crate::bus::{Bus, fake::Agent};
use crate::gateway_release::automation::{self, Change, change};
use crate::gateway_release::macos_signing::{APPROVED_STATION_PROOF, chromium};
use crate::gateway_release::records::{self, Admission, Trigger};
use crate::github::release::{
    DownloadedArtifactZip, Inspection, ProductDiscovery, SigningInspection, SigningProduct,
    SigningVerificationError, VerifiedCiSigningInput,
};

const COMMIT_1: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const COMMIT_2: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const COMMIT_3: &str = "cccccccccccccccccccccccccccccccccccccccc";
const OLD_AGENT: &str = "1111111111111111111111111111111111111111";
const BINARY_DIGEST_1: &str = "1010101010101010101010101010101010101010101010101010101010101010";
const BINARY_DIGEST_2: &str = "2020202020202020202020202020202020202020202020202020202020202020";
const BINARY_DIGEST_WRONG: &str =
    "9999999999999999999999999999999999999999999999999999999999999999";
const UNSIGNED_STATION_ZIP: &[u8] = b"PK\x03\x04unsigned-station-bundle-v1";
const UNSIGNED_STATION_ZIP_CHANGED: &[u8] = b"PK\x03\x04unsigned-station-bundle-v2-changed";
const SIGNED_STATION_ZIP: &[u8] = b"PK\x03\x04signed-station-bundle-ok";
const SIGNED_COMMANDER_ZIP: &[u8] = b"PK\x03\x04signed-commander-bundle-ok";
const SIGNED_REMOTE_CONTROL_ZIP: &[u8] = b"PK\x03\x04signed-remote-control";
const SIGNED_ORBIT_ZIP: &[u8] = b"PK\x03\x04signed-orbit-bundle-ok";
const CEF_ARCHIVE_SHA256_1: &str =
    "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
const CEF_ARCHIVE_SHA256_2: &str =
    "fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210";
const CEF_ARCHIVE_BYTES_1: u64 = 150_000_000;
const CEF_ARCHIVE_BYTES_2: u64 = 151_000_000;

fn sha256_hex(bytes: &[u8]) -> Sha256Hex {
    Sha256Hex::parse(&HEXLOWER.encode(&Sha256::digest(bytes))).expect("valid sha256")
}

fn make_ustar_tarball(
    entry_name: &str,
    mode: u32,
    payload: &[u8],
    extra: bool,
    gnu: bool,
) -> Vec<u8> {
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    {
        let mut tar = tar::Builder::new(&mut gz);
        let mut header = if gnu {
            tar::Header::new_gnu()
        } else {
            tar::Header::new_ustar()
        };
        header.set_entry_type(tar::EntryType::Regular);
        header.set_mode(mode);
        header.set_size(payload.len() as u64);
        header.set_cksum();
        tar.append_data(&mut header, entry_name, payload)
            .expect("append primary tar entry");
        if extra {
            let mut extra_hdr = tar::Header::new_ustar();
            extra_hdr.set_entry_type(tar::EntryType::Regular);
            extra_hdr.set_mode(0o644);
            extra_hdr.set_size(3);
            extra_hdr.set_cksum();
            tar.append_data(&mut extra_hdr, "extra.txt", b"abc".as_slice())
                .expect("append extra tar entry");
        }
        tar.finish().expect("finish tar");
    }
    gz.finish().expect("finish gzip")
}

fn make_outer_zip(entries: &[(&str, &[u8], Option<u32>)]) -> Vec<u8> {
    let cursor = std::io::Cursor::new(Vec::new());
    let mut writer = zip::ZipWriter::new(cursor);
    for &(name, data, unix_mode) in entries {
        let mut opts = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated);
        if let Some(mode) = unix_mode {
            opts = opts.unix_permissions(mode);
        }
        writer.start_file(name, opts).expect("start outer zip file");
        writer.write_all(data).expect("write outer zip data");
    }
    writer.finish().expect("finish outer zip").into_inner()
}

fn make_station_manifest(
    version: &str,
    commit: &str,
    run_id: i64,
    run_attempt: u32,
    zip_bytes: &[u8],
) -> Vec<u8> {
    let zip_name = format!("conn-server-{version}-macos-arm64-unsigned.zip");
    json!({
        "schema": 1,
        "kind": "conn-server-macos-arm64-unsigned",
        "version": version,
        "tag": null,
        "commit": commit,
        "repository": APPROVED_REPOSITORY,
        "run": {
            "id": run_id.to_string(),
            "attempt": run_attempt.to_string(),
        },
        "zip": {
            "name": zip_name,
            "sha256": sha256_hex(zip_bytes).as_str(),
            "bytes": zip_bytes.len(),
        },
        "bundle": {
            "identifier": "com.nckrtl.conn-server",
            "shortVersion": version,
            "build": "1",
            "commit": commit,
        },
        "entries": [
            {
                "path": "Conn Server.app/Contents/Info.plist",
                "type": "file",
                "mode": 0o644,
                "size": 128,
                "sha256": sha256_hex(b"plist").as_str(),
            },
            {
                "path": "Conn Server.app/Contents/Resources/AppIcon.icns",
                "type": "file",
                "mode": 0o644,
                "size": 64,
                "sha256": sha256_hex(b"icns-station").as_str(),
            },
            {
                "path": "Conn Server.app/Contents/Helpers/Factory Portal.app/Contents/MacOS/ConnScreen",
                "type": "file",
                "mode": 0o755,
                "size": 128,
                "sha256": sha256_hex(b"factory-portal").as_str(),
            }
        ],
    })
    .to_string()
    .into_bytes()
}

fn make_station_outer_zip(
    version: &str,
    commit: &str,
    run_id: i64,
    run_attempt: u32,
    zip_bytes: &[u8],
) -> Vec<u8> {
    let zip_name = format!("conn-server-{version}-macos-arm64-unsigned.zip");
    let manifest_name = format!("conn-server-{version}-macos-arm64-unsigned.json");
    let manifest = make_station_manifest(version, commit, run_id, run_attempt, zip_bytes);
    make_outer_zip(&[
        (&zip_name, zip_bytes, Some(0o100_644)),
        (&manifest_name, &manifest, Some(0o100_644)),
    ])
}

#[test]
fn station_manifest_binds_exact_layout_and_rejects_partial_or_unknown_helpers() {
    let dir = tempfile::tempdir().unwrap();
    let bind = |manifest: &Value| {
        let json = serde_json::to_vec(manifest).unwrap();
        let outer = make_outer_zip(&[
            (
                "conn-server-0.8.0-macos-arm64-unsigned.zip",
                UNSIGNED_STATION_ZIP,
                Some(0o100_644),
            ),
            (
                "conn-server-0.8.0-macos-arm64-unsigned.json",
                &json,
                Some(0o100_644),
            ),
        ]);
        let candidate = verified_candidate(
            SigningProduct::AgentStation,
            COMMIT_1,
            1001,
            1,
            9410,
            &outer,
        );
        let file = write_downloaded_zip(dir.path(), &outer);
        extract_and_bind_artifact_zip(&candidate, file.file.path(), None)
    };
    let original: Value = serde_json::from_slice(&make_station_manifest(
        "0.8.0",
        COMMIT_1,
        1001,
        1,
        UNSIGNED_STATION_ZIP,
    ))
    .unwrap();
    for id in ["com.nckrtl.conn-server", "dev.hardimpact.conn.server"] {
        let mut manifest = original.clone();
        manifest["bundle"]["identifier"] = json!(id);
        for &layout in ApprovedBundle::Station.helper_layouts() {
            if layout.is_empty() {
                manifest["entries"].as_array_mut().unwrap().pop();
            }
            let ApprovedArtifact::App(release) = bind(&manifest).unwrap().artifact else {
                panic!("expected Station release")
            };
            assert_eq!(release.helpers(), layout);
            assert_eq!(release.bundle_id(), id);
        }
    }
    for path in [
        "Factory Portal.app/Contents/Info.plist",
        "Other.app/Contents/MacOS/other",
    ] {
        let mut manifest = original.clone();
        manifest["entries"][2]["path"] = json!(format!("Conn Server.app/Contents/Helpers/{path}"));
        assert!(bind(&manifest).is_err());
    }
    let mut empty = original;
    empty["entries"][2]["size"] = json!(0);
    assert!(bind(&empty).is_err());
}

fn make_orbit_agent_inner_zip(
    version: &str,
    commit: &str,
    payload: &[u8],
    include_icon: bool,
    icon_bytes: &[u8],
    extra_plist: &str,
    extra_entries: &[(&str, &[u8], Option<u32>)],
) -> Vec<u8> {
    let plist = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleIdentifier</key>
  <string>dev.hardimpact.orbit-agent</string>
  <key>CFBundleName</key>
  <string>Orbit Agent</string>
  <key>CFBundleDisplayName</key>
  <string>Orbit Agent</string>
  <key>CFBundleExecutable</key>
  <string>orbit-agent</string>
  <key>CFBundleIconFile</key>
  <string>Orbit</string>
  <key>CFBundlePackageType</key>
  <string>APPL</string>
  <key>CFBundleShortVersionString</key>
  <string>{version}</string>
  <key>CFBundleVersion</key>
  <string>{version}</string>
  <key>LSUIElement</key>
  <true/>
  <key>OrbitAgentCommit</key>
  <string>{commit}</string>{extra_plist}
</dict>
</plist>
"#
    );
    let mut entries: Vec<(String, Vec<u8>, Option<u32>)> = vec![
        (
            "Orbit Agent.app/Contents/Info.plist".into(),
            plist.into_bytes(),
            Some(0o100_644),
        ),
        (
            "Orbit Agent.app/Contents/MacOS/orbit-agent".into(),
            payload.to_vec(),
            Some(0o100_755),
        ),
    ];
    if include_icon {
        entries.push((
            "Orbit Agent.app/Contents/Resources/Orbit.icns".into(),
            icon_bytes.to_vec(),
            Some(0o100_644),
        ));
    }
    for &(path, bytes, mode) in extra_entries {
        entries.push((path.to_owned(), bytes.to_vec(), mode));
    }
    let refs: Vec<(&str, &[u8], Option<u32>)> = entries
        .iter()
        .map(|(p, d, m)| (p.as_str(), d.as_slice(), *m))
        .collect();
    make_outer_zip(&refs)
}

fn make_technician_unsigned_zip(commit: &str, payload: &[u8]) -> Vec<u8> {
    make_orbit_agent_inner_zip(
        "0.1.0",
        commit,
        payload,
        true,
        b"icns\x00\x00\x00\x08",
        "",
        &[],
    )
}

fn make_technician_signed_zip(commit: &str, payload: &[u8]) -> Vec<u8> {
    make_orbit_agent_inner_zip(
        "0.1.0",
        commit,
        payload,
        true,
        b"icns\x00\x00\x00\x08",
        "",
        &[(
            "Orbit Agent.app/Contents/_CodeSignature/CodeResources",
            b"signed-code-resources",
            Some(0o100_644),
        )],
    )
}

fn make_technician_outer_zip(commit: &str, inner_zip_bytes: &[u8]) -> Vec<u8> {
    let archive_name = format!("orbit-agent-{commit}-darwin-arm64.zip");
    make_outer_zip(&[(&archive_name, inner_zip_bytes, Some(0o100_644))])
}

fn verified_candidate(
    product: SigningProduct,
    commit: &str,
    run_id: i64,
    run_attempt: u32,
    artifact_id: i64,
    outer_zip: &[u8],
) -> VerifiedCiSigningInput {
    let contract = product.contract();
    let now = Utc::now();
    VerifiedCiSigningInput {
        product,
        repository: APPROVED_REPOSITORY.into(),
        repository_id: 1_486_801_149,
        source_commit: commit.into(),
        workflow_path: ".github/workflows/ci.yml".into(),
        run_id,
        run_number: run_id,
        run_attempt,
        producer_job_id: run_id * 10 + 1,
        producer_job_name: contract.build_job.into(),
        attest_job_id: run_id * 10 + 2,
        attest_job_name: contract.attest_job.into(),
        verify_job_id: run_id * 10 + 3,
        verify_job_name: contract.verify_job.into(),
        checks_verdict_job_id: run_id * 10 + 4,
        required_checks_job_id: run_id * 10 + 5,
        artifact_id,
        artifact_name: contract.verified_artifact_name(run_id, run_attempt),
        artifact_size_bytes: outer_zip.len() as u64,
        artifact_digest_sha256: sha256_hex(outer_zip),
        artifact_created_at: now - TimeDelta::seconds(30),
        artifact_updated_at: now - TimeDelta::seconds(29),
    }
}

fn write_downloaded_zip(dir: &Path, bytes: &[u8]) -> DownloadedArtifactZip {
    let mut file = tempfile::NamedTempFile::new_in(dir).expect("create downloaded zip temp");
    file.write_all(bytes).expect("write downloaded zip bytes");
    file.as_file().sync_all().expect("sync temp zip");
    DownloadedArtifactZip {
        file,
        bytes: bytes.len() as u64,
        sha256: sha256_hex(bytes),
    }
}

fn make_signing_agent(calls: Arc<AtomicUsize>, signed_tarball: Arc<Vec<u8>>) -> Arc<Agent> {
    make_recording_signing_agent(calls, signed_tarball, Arc::default())
}

/// [`make_signing_agent`] that also records the helper set of every Commander signing order mini
/// receives (and echoes into its receipt).
fn make_recording_signing_agent(
    calls: Arc<AtomicUsize>,
    signed_tarball: Arc<Vec<u8>>,
    commander_helpers: Arc<Mutex<Vec<Vec<ApprovedHelper>>>>,
) -> Arc<Agent> {
    let slot: Arc<Mutex<Option<Arc<Agent>>>> = Arc::new(Mutex::new(None));
    let slot_cb = Arc::clone(&slot);
    let agent = Agent::new_with_node(move |node, kind, params| {
        assert_eq!(node, SIGNING_HOST);
        assert_eq!(kind, action::MACOS_APP_SIGN);
        calls.fetch_add(1, Ordering::SeqCst);
        let order: SignOrder = serde_json::from_value(params.clone()).expect("valid SignOrder");
        order.validate().expect("order validates");
        let agent = slot_cb
            .lock()
            .expect("agent slot lock")
            .clone()
            .expect("agent installed");
        let out_bucket = object::out_bucket("orbit", node);
        match order {
            SignOrder::App(app_order) => {
                if app_order.bundle == ApprovedBundle::ConnGpui {
                    commander_helpers
                        .lock()
                        .expect("commander helpers lock")
                        .push(app_order.helpers.clone());
                }
                let signed_bytes: &[u8] = match app_order.bundle {
                    ApprovedBundle::Station => SIGNED_STATION_ZIP,
                    ApprovedBundle::ConnGpui => SIGNED_COMMANDER_ZIP,
                    ApprovedBundle::OrbitAgent => &signed_tarball,
                    ApprovedBundle::Orbit => SIGNED_ORBIT_ZIP,
                    ApprovedBundle::RemoteControl => SIGNED_REMOTE_CONTROL_ZIP,
                    ApprovedBundle::Annotator
                    | ApprovedBundle::Operator
                    | ApprovedBundle::Vault => SIGNED_ORBIT_ZIP,
                };
                agent.put_object(
                    &out_bucket,
                    app_order.output_object.as_str(),
                    signed_bytes.to_vec(),
                );
                let receipt = AppSignReceipt {
                    bundle: app_order.bundle,
                    bundle_id: app_order.expected_bundle_id,
                    team_id: TRUSTED_TEAM_ID.into(),
                    signed_helpers: app_order.helpers,
                    signed_cef_runtime: app_order.signed_cef_runtime,
                    sha256: sha256_hex(signed_bytes),
                    bytes: signed_bytes.len() as u64,
                    output: OutputObjectRef {
                        bucket: out_bucket,
                        object: app_order.output_object,
                    },
                };
                Ok(serde_json::to_value(receipt).expect("serialize app receipt"))
            }
            SignOrder::Binary(bin_order) => {
                agent.put_object(
                    &out_bucket,
                    bin_order.output_object.as_str(),
                    (*signed_tarball).clone(),
                );
                let receipt = BinarySignReceipt {
                    binary: bin_order.binary,
                    binary_name: bin_order.binary.binary_name().into(),
                    identifier: bin_order.expected_identifier,
                    team_id: TRUSTED_TEAM_ID.into(),
                    source_commit: bin_order.source_commit,
                    binary_sha256: sha256_hex(b"signed-orbit-agent-macho"),
                    binary_bytes: b"signed-orbit-agent-macho".len() as u64,
                    sha256: sha256_hex(&signed_tarball),
                    bytes: signed_tarball.len() as u64,
                    output: OutputObjectRef {
                        bucket: out_bucket,
                        object: bin_order.output_object,
                    },
                };
                Ok(serde_json::to_value(receipt).expect("serialize binary receipt"))
            }
            SignOrder::Chromium(_) => {
                panic!("unexpected Chromium order in Station/Technician test")
            }
        }
    });
    *slot.lock().expect("agent slot lock") = Some(Arc::clone(&agent));
    agent
}

async fn register_mini(
    gateway: &AppState,
    online: bool,
    running_sha: Option<&str>,
    running_digest: Option<&str>,
    tool_sha: Option<&str>,
    confirmed_digest: Option<&str>,
) {
    let now = Utc::now();
    db::insert_node(SIGNING_HOST, "mini.local", &[], now)
        .await
        .expect("insert mini");
    db::sql("UPDATE nodes SET platform = 'macos', agent = 1, version = '0.1.0' WHERE name = ?1")
        .expect("update mini platform")
        .bind(SIGNING_HOST)
        .update()
        .await
        .expect("execute mini update");
    let seal_key = gateway
        .bus
        .agent()
        .map(|agent| agent.seal_key(SIGNING_HOST))
        .unwrap_or_else(|| "a".repeat(64));
    db::record_seal_key(SIGNING_HOST, &seal_key)
        .await
        .expect("record mini seal key");
    if online {
        let mut beat = crate::presence::test_beat(SIGNING_HOST);
        beat.version = "0.1.0".into();
        beat.seal_key = seal_key;
        beat.runtime_version = running_sha.map(str::to_owned);
        beat.sha256 = running_digest.map(str::to_owned);
        gateway.presence.test_put(beat, now);
    }
    if let Some(sha) = tool_sha {
        let release = tools::Release {
            url: format!(
                "https://gateway.orbit/api/v1/gateway/agent-assets/{sha}/download?platform=darwin-arm64"
            ),
            sha256: "a".repeat(64),
            source: "orbit-agent".into(),
            unit: None,
            manifest: None,
        };
        let tool = match tools::find(SIGNING_HOST, tools::AGENT_MANAGER, tools::AGENT_PACKAGE)
            .await
            .expect("find mini agent tool")
        {
            Some(existing) => existing,
            None => tools::insert(
                &tools::NewTool {
                    node: SIGNING_HOST,
                    manager: tools::AGENT_MANAGER,
                    package: tools::AGENT_PACKAGE,
                    desired_version: Some(sha),
                    version_constraint: None,
                    apt_repository_id: None,
                    release: Some(&release),
                    status: "installed",
                    installed_version: Some(sha),
                    owned: true,
                },
                now,
            )
            .await
            .expect("insert mini agent tool"),
        };
        tools::set_intent(tool.id, Some(sha), None, Some(&release), "installed", now)
            .await
            .expect("set mini agent intent");
        tools::set_installed(tool.id, Some(sha), confirmed_digest, now)
            .await
            .expect("mark mini agent installed");
    }
}

async fn register_mini_baseline(gateway: &AppState) {
    register_mini(
        gateway,
        true,
        Some(TRUSTED_BASELINE_SIGNER_COMMIT),
        Some(TRUSTED_BASELINE_SIGNER_BINARY_SHA256),
        Some(TRUSTED_BASELINE_SIGNER_COMMIT),
        Some(TRUSTED_BASELINE_SIGNER_BINARY_SHA256),
    )
    .await;
    let tool = tools::find(SIGNING_HOST, tools::AGENT_MANAGER, tools::AGENT_PACKAGE)
        .await
        .expect("find mini tool")
        .expect("mini tool registered");
    let release = tools::Release {
        url: format!(
            "https://gateway.orbit/api/v1/gateway/agent-assets/{TRUSTED_BASELINE_SIGNER_COMMIT}/download?platform=darwin-arm64"
        ),
        sha256: TRUSTED_BASELINE_SIGNER_TARBALL_SHA256.into(),
        source: "orbit-agent".into(),
        unit: None,
        manifest: None,
    };
    let now = Utc::now();
    tools::set_intent(
        tool.id,
        Some(TRUSTED_BASELINE_SIGNER_COMMIT),
        None,
        Some(&release),
        "installed",
        now,
    )
    .await
    .expect("pin baseline tarball");
    tools::set_installed(
        tool.id,
        Some(TRUSTED_BASELINE_SIGNER_COMMIT),
        Some(TRUSTED_BASELINE_SIGNER_BINARY_SHA256),
        now,
    )
    .await
    .expect("confirm baseline binary");
}

fn fast_timeouts() -> SigningTimeouts {
    SigningTimeouts {
        transfer: Duration::from_secs(5),
        operation: Duration::from_secs(10),
        cleanup: Duration::from_secs(2),
    }
}

fn private_test_db_dir() -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempfile::tempdir().expect("create private temp dir");
    fs::set_permissions(dir.path(), Permissions::from_mode(0o700)).expect("chmod 0700");
    let db_path = dir.path().join("orbit.db");
    (dir, db_path)
}

#[tokio::test]
async fn end_to_end_station_and_technician_sign_retain_replay_and_refuse_changed_bytes() {
    let (_dir, db_path) = private_test_db_dir();
    let app_key = laravel::crypt::Encrypter::generate_key(laravel::crypt::Cipher::Aes256Cbc);
    let mini_calls = Arc::new(AtomicUsize::new(0));
    let unsigned_tarball = make_technician_unsigned_zip(COMMIT_1, b"unsigned-orbit-agent-macho");
    let signed_tarball = Arc::new(make_technician_signed_zip(
        COMMIT_1,
        b"signed-orbit-agent-macho",
    ));
    let agent = make_signing_agent(Arc::clone(&mini_calls), Arc::clone(&signed_tarball));

    let station_zip_1 = make_station_outer_zip("0.8.0", COMMIT_1, 1001, 1, UNSIGNED_STATION_ZIP);
    let tech_zip_1 = make_technician_outer_zip(COMMIT_1, &unsigned_tarball);

    let station_cand_1 = verified_candidate(
        SigningProduct::AgentStation,
        COMMIT_1,
        1001,
        1,
        9001,
        &station_zip_1,
    );
    let tech_cand_1 = verified_candidate(
        SigningProduct::DarwinTechnician,
        COMMIT_1,
        1001,
        1,
        9002,
        &tech_zip_1,
    );

    // 1. First run: both Agent Station and Darwin Technician sign cleanly on mini and retain
    //    private owner-only outputs adjacent to ORBIT_DB.
    let app1 = crate::app::testing_on(&db_path, &app_key, Arc::clone(&agent));
    let (station_op_id, tech_op_id, station_retained_path) = app1
        .scope(async || {
            crate::app::migrate().await.expect("migrate");
            record_serving().await;
            let gateway = state(&app1).await;
            register_mini_baseline(&gateway).await;

            let inspection = SigningInspection {
                branch_head: COMMIT_1.into(),
                main_commits: vec![
                    COMMIT_1.into(),
                    TRUSTED_BASELINE_SIGNER_COMMIT.into(),
                    OLD_AGENT.into(),
                ],
                agent_station: ProductDiscovery::Candidate(station_cand_1.clone()),
                darwin_technician: ProductDiscovery::Candidate(tech_cand_1.clone()),
                commander: ProductDiscovery::None,
                orbit_app: ProductDiscovery::None,
                remote_control: ProductDiscovery::None,
                commander_ios: ProductDiscovery::None,
                annotator: ProductDiscovery::None,
                operator: ProductDiscovery::None,
                operator_ios: ProductDiscovery::None,
                vault: ProductDiscovery::None,
                vault_ios: ProductDiscovery::None,
            };
            let downloads = Arc::new(AtomicUsize::new(0));
            let downloads_cb = Arc::clone(&downloads);
            let outcome = reconcile(
                &gateway,
                &db_path,
                Some(TRUSTED_BASELINE_SIGNER_COMMIT),
                &inspection,
                fast_timeouts(),
                || async { Ok(true) },
                |cand, dir| {
                    downloads_cb.fetch_add(1, Ordering::SeqCst);
                    let bytes = match cand.product {
                        SigningProduct::AgentStation => station_zip_1.clone(),
                        SigningProduct::DarwinTechnician => tech_zip_1.clone(),
                        SigningProduct::Commander => unreachable!("no Commander in this test"),
                        SigningProduct::RemoteControl | SigningProduct::OrbitApp => {
                            unreachable!("no OrbitApp/RemoteControl in this test")
                        }
                        SigningProduct::CommanderIos
                        | SigningProduct::Annotator
                        | SigningProduct::Operator
                        | SigningProduct::OperatorIos
                        | SigningProduct::Vault
                        | SigningProduct::VaultIos => {
                            unreachable!(
                                "no CommanderIos/Annotator/Operator/OperatorIos/VaultIos in this test"
                            )
                        }
                    };
                    let dir = dir.to_path_buf();
                    async move { Ok(write_downloaded_zip(&dir, &bytes)) }
                },
            )
            .await
            .expect("reconcile first run");
            assert_eq!(outcome, ReconcileOutcome::RecheckFleet);
            assert_eq!(mini_calls.load(Ordering::SeqCst), 2);
            assert_eq!(downloads.load(Ordering::SeqCst), 2);

            // Exact replay key is strictly `(product, source_commit)` (run/attempt/artifact ID outside key).
            let hub = hub_caller(&gateway).await.expect("hub caller");
            let st_key = idempotency_key(SigningProduct::AgentStation, COMMIT_1);
            let dt_key = idempotency_key(SigningProduct::DarwinTechnician, COMMIT_1);
            assert_eq!(st_key, format!("auto:agent-station:{COMMIT_1}"));
            assert_eq!(dt_key, format!("auto:darwin-technician:{COMMIT_1}"));

            let st_rec = idb::find(&hub.idempotency_scope, action::MACOS_APP_SIGN, &st_key)
                .await
                .unwrap()
                .expect("station key stored");
            let dt_rec = idb::find(&hub.idempotency_scope, action::MACOS_APP_SIGN, &dt_key)
                .await
                .unwrap()
                .expect("technician key stored");

            let retained_root = retention_storage_root(&db_path).unwrap();
            let st_dir = retained_root.join(st_rec.operation_id.to_string());
            let dt_dir = retained_root.join(dt_rec.operation_id.to_string());
            assert_eq!(
                fs::read(st_dir.join("signed.zip")).unwrap(),
                SIGNED_STATION_ZIP
            );
            assert_eq!(
                fs::read(dt_dir.join("signed.zip")).unwrap(),
                *signed_tarball
            );
            let retained_tech =
                lookup_retained_darwin_technician(&gateway, &hub, COMMIT_1, &retained_root)
                    .await
                    .unwrap()
                    .expect("retained Orbit Agent.app found");
            assert!(retained_tech.is_app_bundle());
            assert_eq!(retained_tech.policy_id(), "orbit-agent");
            assert_eq!(
                retained_tech.release_source(),
                orbit_gateway_core::release_assets::DARWIN_APP_BUNDLE_SOURCE
            );
            assert_eq!(retained_tech.content_type(), "application/zip");
            assert_eq!(
                retained_tech.binary_sha256(),
                &sha256_hex(b"signed-orbit-agent-macho")
            );
            assert_ne!(
                retained_tech.binary_sha256(),
                retained_tech.archive_sha256()
            );
            assert_eq!(
                crate::gateway_release::release_storage::product_artifact(
                    SigningProduct::DarwinTechnician,
                    COMMIT_1
                ),
                Some((
                    orbit_gateway_core::release_storage::ArtifactKey::MacosTechnician,
                    format!("orbit-agent-{COMMIT_1}-darwin-arm64.zip"),
                ))
            );
            assert_eq!(fs::metadata(&st_dir).unwrap().mode() & 0o7777, 0o700);
            assert_eq!(
                fs::metadata(st_dir.join("signed.zip")).unwrap().mode() & 0o7777,
                0o600
            );

            // Verify CI evidence recorded in activities outside key.
            let rows = activities::list(
                &activities::Filter {
                    command: Some(AUDIT_COMMAND),
                    ..Default::default()
                },
                10,
            )
            .await
            .unwrap();
            assert_eq!(rows.len(), 2);
            let st_row = rows
                .iter()
                .find(|r| r.properties["product"] == "agent-station")
                .expect("station audit row");
            assert_eq!(st_row.properties["outcome"], "signed");
            assert_eq!(st_row.properties["run_id"], 1001);
            assert_eq!(st_row.properties["run_attempt"], 1);
            assert_eq!(st_row.properties["artifact_id"], 9001);
            assert_eq!(
                st_row.properties["input_sha256"],
                sha256_hex(UNSIGNED_STATION_ZIP).as_str()
            );

            // Steady-state tick with identical CI artifact skips download and never calls mini.
            reconcile(
                &gateway,
                &db_path,
                Some(TRUSTED_BASELINE_SIGNER_COMMIT),
                &inspection,
                fast_timeouts(),
                || async { Ok(true) },
                |_, _| async { panic!("steady-state tick must not re-download") },
            )
            .await
            .expect("steady-state reconcile");
            assert_eq!(mini_calls.load(Ordering::SeqCst), 2);

            // Rebuilt identical unsigned bytes in a NEW CI run/attempt/artifact ID replays verified
            // retained output without touching mini!
            let station_zip_rebuilt =
                make_station_outer_zip("0.8.0", COMMIT_1, 1002, 2, UNSIGNED_STATION_ZIP);
            let station_cand_rebuilt = verified_candidate(
                SigningProduct::AgentStation,
                COMMIT_1,
                1002,
                2,
                9101,
                &station_zip_rebuilt,
            );
            let rebuilt_inspection = SigningInspection {
                branch_head: COMMIT_1.into(),
                main_commits: vec![COMMIT_1.into(), OLD_AGENT.into()],
                agent_station: ProductDiscovery::Candidate(station_cand_rebuilt),
                darwin_technician: ProductDiscovery::None,
                commander: ProductDiscovery::None,
                orbit_app: ProductDiscovery::None,
                remote_control: ProductDiscovery::None,
                commander_ios: ProductDiscovery::None,
                annotator: ProductDiscovery::None,
                operator: ProductDiscovery::None,
                operator_ios: ProductDiscovery::None,
                vault: ProductDiscovery::None,
                vault_ios: ProductDiscovery::None,
            };
            reconcile(
                &gateway,
                &db_path,
                Some(TRUSTED_BASELINE_SIGNER_COMMIT),
                &rebuilt_inspection,
                fast_timeouts(),
                || async { Ok(true) },
                |_, dir| {
                    let bytes = station_zip_rebuilt.clone();
                    let dir = dir.to_path_buf();
                    async move { Ok(write_downloaded_zip(&dir, &bytes)) }
                },
            )
            .await
            .expect("rebuilt same-bytes replay");
            assert_eq!(
                mini_calls.load(Ordering::SeqCst),
                2,
                "same-bytes rebuild must replay without signing twice"
            );
            let rows = activities::list(
                &activities::Filter {
                    command: Some(AUDIT_COMMAND),
                    ..Default::default()
                },
                10,
            )
            .await
            .unwrap();
            assert!(
                rows.iter().any(|r| {
                    r.properties["outcome"] == "replayed"
                        && r.properties["run_id"] == 1002
                        && r.properties["run_attempt"] == 2
                        && r.properties["artifact_id"] == 9101
                }),
                "rebuilt same-bytes replay must record new CI evidence"
            );

            // Simulate lost reply before audit row was written, then restart Gateway below.
            db::sql("DELETE FROM activities WHERE command = ?1")
                .unwrap()
                .bind(AUDIT_COMMAND)
                .update()
                .await
                .unwrap();

            (
                st_rec.operation_id,
                dt_rec.operation_id,
                st_dir.join("signed.zip"),
            )
        })
        .await;
    drop(app1);

    // 2. Restart Gateway on the SAME SQLite file:
    //    - Lost reply replays verified retained output without calling mini.
    //    - Changed unsigned bytes for the SAME `(target, source_commit)` are refused with
    //      `operation.idempotency_conflict`, never call mini, and preserve original retained bytes!
    let app2 = crate::app::testing_on(&db_path, &app_key, Arc::clone(&agent));
    app2.scope(async || {
        let gateway = state(&app2).await;
        let beat = {
            let mut b = crate::presence::test_beat(SIGNING_HOST);
            b.seal_key = agent.seal_key(SIGNING_HOST);
            b.runtime_version = Some(COMMIT_1.into());
            b
        };
        gateway.presence.test_put(beat, Utc::now());

        // Lost-reply restart replay on original CI candidate:
        let restart_inspection = SigningInspection {
            branch_head: COMMIT_1.into(),
            main_commits: vec![COMMIT_1.into(), OLD_AGENT.into()],
            agent_station: ProductDiscovery::Candidate(station_cand_1.clone()),
            darwin_technician: ProductDiscovery::Candidate(tech_cand_1.clone()),
            commander: ProductDiscovery::None,
            orbit_app: ProductDiscovery::None,
            remote_control: ProductDiscovery::None,
            commander_ios: ProductDiscovery::None,
            annotator: ProductDiscovery::None,
            operator: ProductDiscovery::None,
            operator_ios: ProductDiscovery::None,
            vault: ProductDiscovery::None,
            vault_ios: ProductDiscovery::None,
        };
        reconcile(
            &gateway,
            &db_path,
            Some(COMMIT_1),
            &restart_inspection,
            fast_timeouts(),
            || async { Ok(true) },
            |cand, dir| {
                let bytes = match cand.product {
                    SigningProduct::AgentStation => station_zip_1.clone(),
                    SigningProduct::DarwinTechnician => tech_zip_1.clone(),
                    SigningProduct::Commander => unreachable!("no Commander in this test"),
                    SigningProduct::RemoteControl | SigningProduct::OrbitApp => {
                        unreachable!("no OrbitApp/RemoteControl in this test")
                    }
                    SigningProduct::CommanderIos
                    | SigningProduct::Annotator
                    | SigningProduct::Operator
                    | SigningProduct::OperatorIos
                    | SigningProduct::Vault
                    | SigningProduct::VaultIos => {
                        unreachable!(
                            "no CommanderIos/Annotator/Operator/OperatorIos/VaultIos in this test"
                        )
                    }
                };
                let dir = dir.to_path_buf();
                async move { Ok(write_downloaded_zip(&dir, &bytes)) }
            },
        )
        .await
        .expect("restart lost-reply replay");
        assert_eq!(
            mini_calls.load(Ordering::SeqCst),
            2,
            "restart after lost reply must never sign twice"
        );

        // Changed unsigned bytes for the SAME `(AgentStation, COMMIT_1)`:
        let station_zip_changed =
            make_station_outer_zip("0.8.0", COMMIT_1, 1003, 1, UNSIGNED_STATION_ZIP_CHANGED);
        let station_cand_changed = verified_candidate(
            SigningProduct::AgentStation,
            COMMIT_1,
            1003,
            1,
            9201,
            &station_zip_changed,
        );
        let conflict_inspection = SigningInspection {
            branch_head: COMMIT_1.into(),
            main_commits: vec![COMMIT_1.into(), OLD_AGENT.into()],
            agent_station: ProductDiscovery::Candidate(station_cand_changed),
            darwin_technician: ProductDiscovery::None,
            commander: ProductDiscovery::None,
            orbit_app: ProductDiscovery::None,
            remote_control: ProductDiscovery::None,
            commander_ios: ProductDiscovery::None,
            annotator: ProductDiscovery::None,
            operator: ProductDiscovery::None,
            operator_ios: ProductDiscovery::None,
            vault: ProductDiscovery::None,
            vault_ios: ProductDiscovery::None,
        };
        reconcile(
            &gateway,
            &db_path,
            Some(COMMIT_1),
            &conflict_inspection,
            fast_timeouts(),
            || async { Ok(true) },
            |_, dir| {
                let bytes = station_zip_changed.clone();
                let dir = dir.to_path_buf();
                async move { Ok(write_downloaded_zip(&dir, &bytes)) }
            },
        )
        .await
        .expect("changed-bytes conflict reconcile");
        assert_eq!(
            mini_calls.load(Ordering::SeqCst),
            2,
            "changed bytes for same (target, commit) must never dispatch a second time"
        );
        assert_eq!(
            fs::read(&station_retained_path).unwrap(),
            SIGNED_STATION_ZIP,
            "original retained output must remain untouched"
        );

        let rows = activities::list(
            &activities::Filter {
                command: Some(AUDIT_COMMAND),
                ..Default::default()
            },
            10,
        )
        .await
        .unwrap();
        assert!(
            rows.iter().any(|r| {
                r.properties["outcome"] == "conflict"
                    && r.error_code.as_deref() == Some("operation.idempotency_conflict")
                    && r.properties["run_id"] == 1003
                    && r.properties["artifact_id"] == 9201
            }),
            "changed bytes conflict must record truthful conflict activity: {rows:?}"
        );
        // Both original settled Operations remain Succeeded.
        assert_eq!(
            db::get_operation(station_op_id)
                .await
                .unwrap()
                .unwrap()
                .status,
            Status::Succeeded
        );
        assert_eq!(
            db::get_operation(tech_op_id).await.unwrap().unwrap().status,
            Status::Succeeded
        );
    })
    .await;
}

#[laravel::test(app = crate::app::testing)]
async fn fleet_readiness_defers_older_technician_without_spending_one_use_key_then_signs_after_update(
    app: Application,
) {
    // The test thread's runtime holds its future on the 2 MiB test stack; this one's state machine outgrows it
    // inside laravel-rust 0.4.0's application scope, so it runs from the heap.
    Box::pin(fleet_readiness_deferral_cases(app)).await;
}

async fn fleet_readiness_deferral_cases(app: Application) {
    record_serving().await;
    let (_dir, db_path) = private_test_db_dir();
    let mini_calls = Arc::new(AtomicUsize::new(0));
    let unsigned_tarball = make_technician_unsigned_zip(COMMIT_2, b"unsigned-agent-v2");
    let signed_tarball = Arc::new(make_technician_signed_zip(COMMIT_2, b"signed-agent-v2"));
    let agent = make_signing_agent(Arc::clone(&mini_calls), Arc::clone(&signed_tarball));

    let mut gateway = (*state(&app).await).clone();
    gateway.bus = Arc::new(
        Bus::new(gateway.nats.clone(), &gateway.subject_prefix).with_agent(Arc::clone(&agent)),
    );
    // 1. Mini is offline/unavailable -> WaitForMiniPresence, zero downloads, zero keys spent!
    register_mini(
        &gateway,
        false,
        None,
        None,
        Some(OLD_AGENT),
        Some(BINARY_DIGEST_1),
    )
    .await;

    let tech_zip = make_technician_outer_zip(COMMIT_2, &unsigned_tarball);
    let cand = verified_candidate(
        SigningProduct::DarwinTechnician,
        COMMIT_2,
        2001,
        1,
        9301,
        &tech_zip,
    );
    let inspection = SigningInspection {
        branch_head: COMMIT_3.into(),
        main_commits: vec![
            COMMIT_3.into(),
            COMMIT_2.into(),
            COMMIT_1.into(),
            OLD_AGENT.into(),
        ],
        agent_station: ProductDiscovery::None,
        darwin_technician: ProductDiscovery::Candidate(cand),
        commander: ProductDiscovery::None,
        orbit_app: ProductDiscovery::None,
        remote_control: ProductDiscovery::None,
        commander_ios: ProductDiscovery::None,
        annotator: ProductDiscovery::None,
        operator: ProductDiscovery::None,
        operator_ios: ProductDiscovery::None,
        vault: ProductDiscovery::None,
        vault_ios: ProductDiscovery::None,
    };

    let outcome = reconcile(
        &gateway,
        &db_path,
        Some(COMMIT_2),
        &inspection,
        fast_timeouts(),
        || async { Ok(true) },
        |_, _| async { panic!("must not download while mini is offline") },
    )
    .await
    .unwrap();
    assert!(
        matches!(outcome, ReconcileOutcome::WaitForMiniPresence(_)),
        "expected WaitForMiniPresence while mini runs old agent, got {outcome:?}"
    );
    assert_eq!(mini_calls.load(Ordering::SeqCst), 0);
    let hub = hub_caller(&gateway).await.unwrap();
    let key = idempotency_key(SigningProduct::DarwinTechnician, COMMIT_2);
    assert!(
        idb::find(&hub.idempotency_scope, action::MACOS_APP_SIGN, &key)
            .await
            .unwrap()
            .is_none(),
        "one-use key must NOT be spent while mini is offline"
    );

    // 2. Mini comes online reporting live `version = "0.1.0"` and `runtime_version = None`:
    //    - BOTH Darwin Technician and Agent Station MUST defer (`WaitForMiniPresence`), zero
    //      downloads, zero keys spent!
    let mut beat = crate::presence::test_beat(SIGNING_HOST);
    beat.version = "0.1.0".into();
    beat.seal_key = agent.seal_key(SIGNING_HOST);
    beat.runtime_version = None;
    beat.sha256 = None;
    gateway.presence.test_put(beat, Utc::now());

    let station_zip = make_station_outer_zip("0.8.1", COMMIT_2, 2001, 1, UNSIGNED_STATION_ZIP);
    let station_cand = verified_candidate(
        SigningProduct::AgentStation,
        COMMIT_2,
        2001,
        1,
        9300,
        &station_zip,
    );
    let mixed_inspection = SigningInspection {
        branch_head: COMMIT_3.into(),
        main_commits: vec![
            COMMIT_3.into(),
            COMMIT_2.into(),
            COMMIT_1.into(),
            OLD_AGENT.into(),
        ],
        agent_station: ProductDiscovery::Candidate(station_cand),
        darwin_technician: inspection.darwin_technician.clone(),
        commander: ProductDiscovery::None,
        orbit_app: ProductDiscovery::None,
        remote_control: ProductDiscovery::None,
        commander_ios: ProductDiscovery::None,
        annotator: ProductDiscovery::None,
        operator: ProductDiscovery::None,
        operator_ios: ProductDiscovery::None,
        vault: ProductDiscovery::None,
        vault_ios: ProductDiscovery::None,
    };
    let outcome = reconcile(
        &gateway,
        &db_path,
        Some(COMMIT_2),
        &mixed_inspection,
        fast_timeouts(),
        || async { Ok(true) },
        |cand, _| {
            let product = cand.product;
            async move {
                panic!(
                    "{product:?} must not download while mini only reports version 0.1.0/unversioned"
                )
            }
        },
    )
    .await
    .unwrap();
    assert!(
        matches!(outcome, ReconcileOutcome::WaitForMiniPresence(_)),
        "Station and Technician must wait on mini presence change"
    );
    assert_eq!(
        mini_calls.load(Ordering::SeqCst),
        0,
        "neither Station nor Technician may dispatch while mini is unversioned"
    );
    let station_key = idempotency_key(SigningProduct::AgentStation, COMMIT_2);
    assert!(
        idb::find(&hub.idempotency_scope, action::MACOS_APP_SIGN, &station_key)
            .await
            .unwrap()
            .is_none(),
        "Agent Station key must NOT be spent when mini only reports version 0.1.0"
    );
    assert!(
        idb::find(&hub.idempotency_scope, action::MACOS_APP_SIGN, &key)
            .await
            .unwrap()
            .is_none(),
        "Darwin Technician key must STILL not be spent when mini only reports version 0.1.0"
    );

    // 3. Mini reports old commit `OLD_AGENT` -> WaitForMiniPresence, zero keys spent!
    let mut beat = crate::presence::test_beat(SIGNING_HOST);
    beat.version = "0.1.0".into();
    beat.seal_key = agent.seal_key(SIGNING_HOST);
    beat.runtime_version = Some(OLD_AGENT.into());
    beat.sha256 = Some(BINARY_DIGEST_1.into());
    gateway.presence.test_put(beat, Utc::now());

    let outcome = reconcile(
        &gateway,
        &db_path,
        Some(COMMIT_2),
        &mixed_inspection,
        fast_timeouts(),
        || async { Ok(true) },
        |_, _| async { panic!("must not download while mini runs older Technician commit") },
    )
    .await
    .unwrap();
    assert!(
        matches!(outcome, ReconcileOutcome::WaitForMiniPresence(_)),
        "expected WaitForMiniPresence while mini runs old agent, got {outcome:?}"
    );
    assert_eq!(mini_calls.load(Ordering::SeqCst), 0);

    // 4. While mini holds the `Node` lock for `tool.update` (just like `fleet::update_macos`):
    //    returns WaitForMiniNode and spends no key!
    let node_claim = gateway
        .locks
        .try_claim([Key::new(ResourceKind::Node, SIGNING_HOST)])
        .expect("claim mini node lock");
    let outcome = reconcile(
        &gateway,
        &db_path,
        Some(COMMIT_2),
        &inspection,
        fast_timeouts(),
        || async { Ok(true) },
        |_, _| async { panic!("must not download while mini has active node operation") },
    )
    .await
    .unwrap();
    assert_eq!(outcome, ReconcileOutcome::WaitForMiniNode);
    assert_eq!(mini_calls.load(Ordering::SeqCst), 0);
    drop(node_claim);

    // 5. Pin Tool to the approved initial baseline (`13e0444d`) with exact tarball & binary
    //    digests, and verify active swap + digest mismatch are refused before final ready wake.
    let tool = tools::find(SIGNING_HOST, tools::AGENT_MANAGER, tools::AGENT_PACKAGE)
        .await
        .unwrap()
        .unwrap();
    let release = tools::Release {
        url: format!(
            "https://gateway.orbit/api/v1/gateway/agent-assets/{TRUSTED_BASELINE_SIGNER_COMMIT}/download?platform=darwin-arm64"
        ),
        sha256: TRUSTED_BASELINE_SIGNER_TARBALL_SHA256.into(),
        source: "orbit-agent".into(),
        unit: None,
        manifest: None,
    };
    tools::set_intent(
        tool.id,
        Some(TRUSTED_BASELINE_SIGNER_COMMIT),
        None,
        Some(&release),
        "installed",
        Utc::now(),
    )
    .await
    .unwrap();
    tools::set_installed(
        tool.id,
        Some(TRUSTED_BASELINE_SIGNER_COMMIT),
        Some(TRUSTED_BASELINE_SIGNER_BINARY_SHA256),
        Utc::now(),
    )
    .await
    .unwrap();

    // 5a. Active swap (`InstallOutcome::Swapping`) -> WaitForMiniPresence, zero keys spent!
    let mut beat = crate::presence::test_beat(SIGNING_HOST);
    beat.version = "0.1.0".into();
    beat.seal_key = agent.seal_key(SIGNING_HOST);
    beat.runtime_version = Some(TRUSTED_BASELINE_SIGNER_COMMIT.into());
    beat.sha256 = Some(TRUSTED_BASELINE_SIGNER_BINARY_SHA256.into());
    beat.install = Some(orbit_proto::InstallRecord {
        id: Uuid::new_v4(),
        version: TRUSTED_BASELINE_SIGNER_COMMIT.into(),
        previous: OLD_AGENT.into(),
        outcome: orbit_proto::InstallOutcome::Swapping,
        error: None,
        error_code: None,
        busy_reason: None,
        at: Utc::now(),
    });
    gateway.presence.test_put(beat, Utc::now());
    let outcome = reconcile(
        &gateway,
        &db_path,
        Some(COMMIT_2),
        &inspection,
        fast_timeouts(),
        || async { Ok(true) },
        |_, _| async { panic!("must not download while mini is actively swapping") },
    )
    .await
    .unwrap();
    assert!(
        matches!(outcome, ReconcileOutcome::WaitForMiniPresence(_)),
        "expected WaitForMiniPresence while mini is swapping, got {outcome:?}"
    );
    assert_eq!(mini_calls.load(Ordering::SeqCst), 0);

    // 5b. Wrong running binary digest despite matching baseline commit -> refused!
    let mut beat = crate::presence::test_beat(SIGNING_HOST);
    beat.version = "0.1.0".into();
    beat.seal_key = agent.seal_key(SIGNING_HOST);
    beat.runtime_version = Some(TRUSTED_BASELINE_SIGNER_COMMIT.into());
    beat.sha256 = Some(BINARY_DIGEST_WRONG.into());
    gateway.presence.test_put(beat, Utc::now());

    let outcome = reconcile(
        &gateway,
        &db_path,
        Some(COMMIT_2),
        &inspection,
        fast_timeouts(),
        || async { Ok(true) },
        |_, _| async {
            panic!("must not download when heartbeat digest mismatches confirmed binary")
        },
    )
    .await
    .unwrap();
    assert!(
        matches!(outcome, ReconcileOutcome::WaitForMiniPresence(_)),
        "expected WaitForMiniPresence while mini digest mismatches, got {outcome:?}"
    );
    assert_eq!(mini_calls.load(Ordering::SeqCst), 0);
    assert!(
        idb::find(&hub.idempotency_scope, action::MACOS_APP_SIGN, &key)
            .await
            .unwrap()
            .is_none()
    );

    // 5c. Matching approved initial baseline commit AND exact observed/confirmed digests -> signs cleanly!
    let mut beat = crate::presence::test_beat(SIGNING_HOST);
    beat.version = "0.1.0".into();
    beat.seal_key = agent.seal_key(SIGNING_HOST);
    beat.runtime_version = Some(TRUSTED_BASELINE_SIGNER_COMMIT.into());
    beat.sha256 = Some(TRUSTED_BASELINE_SIGNER_BINARY_SHA256.into());
    gateway.presence.test_put(beat, Utc::now());

    let outcome = reconcile(
        &gateway,
        &db_path,
        Some(COMMIT_2),
        &inspection,
        fast_timeouts(),
        || async { Ok(true) },
        |_, dir| {
            let bytes = tech_zip.clone();
            let dir = dir.to_path_buf();
            async move { Ok(write_downloaded_zip(&dir, &bytes)) }
        },
    )
    .await
    .unwrap();
    assert_eq!(outcome, ReconcileOutcome::RecheckFleet);
    assert_eq!(mini_calls.load(Ordering::SeqCst), 1);
    assert!(
        idb::find(&hub.idempotency_scope, action::MACOS_APP_SIGN, &key)
            .await
            .unwrap()
            .is_some()
    );
}

#[laravel::test(app = crate::app::testing)]
async fn automation_gating_blocks_when_disabled_paused_unadopted_or_during_self_update_and_never_pauses_main_releases(
    app: Application,
) {
    record_serving().await;
    let gateway = state(&app).await;
    let (_dir, db_path) = private_test_db_dir();

    // 1. Disabled -> signing never runs.
    let called = Arc::new(AtomicUsize::new(0));
    let called_cb = Arc::clone(&called);
    automation::tick_for_signing_test(
        &gateway,
        || Some(COMMIT_1.into()),
        async |_, _| {
            Ok(Inspection {
                head: COMMIT_1.into(),
                green: None,
            })
        },
        async |_| Ok(None),
        async |_, _| unreachable!(),
        async move |_, _| {
            called_cb.fetch_add(1, Ordering::SeqCst);
            Ok(ReconcileOutcome::Idle)
        },
    )
    .await
    .unwrap();
    assert_eq!(called.load(Ordering::SeqCst), 0);

    // Enable automation.
    change(Change::Enable).await.unwrap();

    // 2. Unadopted (`current() == None`) -> signing never runs.
    let called_cb = Arc::clone(&called);
    automation::tick_for_signing_test(
        &gateway,
        || None,
        async |_, _| unreachable!(),
        async |_| unreachable!(),
        async |_, _| unreachable!(),
        async move |_, _| {
            called_cb.fetch_add(1, Ordering::SeqCst);
            Ok(ReconcileOutcome::Idle)
        },
    )
    .await
    .unwrap();
    assert_eq!(called.load(Ordering::SeqCst), 0);

    // 3. New Gateway release admitted on this tick -> NO parallel signing dispatch during self-update!
    let called_cb = Arc::clone(&called);
    let admitted = automation::tick_for_signing_test(
        &gateway,
        || Some(COMMIT_1.into()),
        async |_, _| {
            Ok(Inspection {
                head: COMMIT_2.into(),
                green: Some(COMMIT_2.into()),
            })
        },
        async |_| unreachable!(),
        async |_, _| unreachable!(),
        async move |_, _| {
            called_cb.fetch_add(1, Ordering::SeqCst);
            Ok(ReconcileOutcome::Idle)
        },
    )
    .await
    .unwrap();
    assert!(admitted, "Gateway self-update should be admitted");
    assert_eq!(
        called.load(Ordering::SeqCst),
        0,
        "must not dispatch signing in parallel with Gateway self-update"
    );

    // Mark the Gateway self-update as verified so automation is idle again.
    let rec = records::list().await.unwrap().pop().unwrap();
    db::transaction(async |_| {
        let res = crate::gateway_release::ResultRecord {
            outcome: crate::gateway_release::Outcome::Verified,
            error_code: None,
            message: None,
            snapshot: Some("/tmp/snap".into()),
        };
        records::finish(rec.operation_id, &res, Utc::now()).await?;
        let mut op = db::get_operation(rec.operation_id).await?.unwrap();
        op.status = Status::Succeeded;
        op.finished_at = Some(Utc::now());
        db::finish_operation(&op).await
    })
    .await
    .unwrap();

    // 4. Signing failure (rejected CI candidate + offline mini) records truthful error AND NEVER
    //    pauses main Gateway release automation!
    let rejected_inspection = SigningInspection {
        branch_head: COMMIT_2.into(),
        main_commits: vec![COMMIT_2.into(), COMMIT_1.into()],
        agent_station: ProductDiscovery::Rejected(SigningVerificationError {
            code: "macos_signing.ci_post_verify_substitution",
            source_commit: Some(COMMIT_2.into()),
            run_id: Some(7001),
            run_attempt: Some(1),
            artifact_id: Some(8001),
            message: "artifact modified after verification".into(),
        }),
        darwin_technician: ProductDiscovery::None,
        commander: ProductDiscovery::None,
        orbit_app: ProductDiscovery::None,
        remote_control: ProductDiscovery::None,
        commander_ios: ProductDiscovery::None,
        annotator: ProductDiscovery::None,
        operator: ProductDiscovery::None,
        operator_ios: ProductDiscovery::None,
        vault: ProductDiscovery::None,
        vault_ios: ProductDiscovery::None,
    };
    let gateway_ref = gateway.clone();
    let db_path_ref = db_path.clone();
    let called_cb = Arc::clone(&called);
    automation::tick_for_signing_test(
        &gateway,
        || Some(COMMIT_2.into()),
        async |_, _| {
            Ok(Inspection {
                head: COMMIT_2.into(),
                green: None,
            })
        },
        async |_| Ok(None),
        async |_, _| unreachable!(),
        async move |agent_sha, gate| {
            called_cb.fetch_add(1, Ordering::SeqCst);
            reconcile(
                &gateway_ref,
                &db_path_ref,
                agent_sha.as_deref(),
                &rejected_inspection,
                fast_timeouts(),
                || gate.open(Some(COMMIT_2)),
                |_, _| async { unreachable!() },
            )
            .await
        },
    )
    .await
    .unwrap();
    assert_eq!(called.load(Ordering::SeqCst), 1);
    assert!(
        !automation::is_paused().await.unwrap(),
        "signing errors must NEVER pause main Gateway release automation"
    );

    // 5. Paused automation (e.g. rollback pause) -> signing never runs!
    db::transaction(async |_| {
        records::admit(
            SERVING_NODE,
            Admission {
                commit: COMMIT_1,
                trigger: Trigger::Rollback,
                previous: COMMIT_2,
                restore_from: None,
            },
        )
        .await
    })
    .await
    .unwrap();
    // Finish rollback record so `records::active()` is false while `pause` stays set!
    let rb = records::list().await.unwrap().into_iter().next().unwrap();
    db::transaction(async |_| {
        let res = crate::gateway_release::ResultRecord {
            outcome: crate::gateway_release::Outcome::Verified,
            error_code: None,
            message: None,
            snapshot: None,
        };
        records::finish(rb.operation_id, &res, Utc::now()).await
    })
    .await
    .unwrap();
    assert!(automation::is_paused().await.unwrap());

    let called_cb = Arc::clone(&called);
    automation::tick_for_signing_test(
        &gateway,
        || Some(COMMIT_1.into()),
        async |_, _| unreachable!(),
        async |_| unreachable!(),
        async |_, _| unreachable!(),
        async move |_, _| {
            called_cb.fetch_add(1, Ordering::SeqCst);
            Ok(ReconcileOutcome::Idle)
        },
    )
    .await
    .unwrap();
    assert_eq!(
        called.load(Ordering::SeqCst),
        1,
        "paused automation must not sign"
    );
}

#[test]
fn rejects_prior_proof_bad_outer_zip_bad_manifest_and_non_ustar_or_non_0755_technician() {
    let dir = tempfile::tempdir().unwrap();

    // 1. Prior 0.7.7 proof commit must be refused.
    let proof_zip = make_station_outer_zip(
        "0.7.7",
        APPROVED_STATION_PROOF.source_commit,
        3001,
        1,
        UNSIGNED_STATION_ZIP,
    );
    let proof_cand = verified_candidate(
        SigningProduct::AgentStation,
        APPROVED_STATION_PROOF.source_commit,
        3001,
        1,
        9401,
        &proof_zip,
    );
    let proof_file = write_downloaded_zip(dir.path(), &proof_zip);
    assert!(matches!(
        extract_and_bind_artifact_zip(&proof_cand, proof_file.file.path(), None),
        Err(SignError::PolicyViolation(_))
    ));

    // 2. Station manifest with non-null tag or mismatched run_id must be refused.
    let bad_manifest = json!({
        "schema": 1,
        "kind": "conn-server-macos-arm64-unsigned",
        "version": "0.8.0",
        "tag": "conn-server-v0.8.0",
        "commit": COMMIT_1,
        "repository": APPROVED_REPOSITORY,
        "run": {"id": "3002", "attempt": "1"},
        "zip": {
            "name": "conn-server-0.8.0-macos-arm64-unsigned.zip",
            "sha256": sha256_hex(UNSIGNED_STATION_ZIP).as_str(),
            "bytes": UNSIGNED_STATION_ZIP.len(),
        },
        "bundle": {
            "identifier": "com.nckrtl.conn-server",
            "shortVersion": "0.8.0",
            "build": "1",
            "commit": COMMIT_1,
        },
        "entries": [{"path": "Conn Server.app/Contents/Info.plist", "type": "file", "mode": 420, "size": 10, "sha256": null}],
    })
    .to_string()
    .into_bytes();
    let tag_zip = make_outer_zip(&[
        (
            "conn-server-0.8.0-macos-arm64-unsigned.zip",
            UNSIGNED_STATION_ZIP,
            Some(0o100_644),
        ),
        (
            "conn-server-0.8.0-macos-arm64-unsigned.json",
            &bad_manifest,
            Some(0o100_644),
        ),
    ]);
    let tag_cand = verified_candidate(
        SigningProduct::AgentStation,
        COMMIT_1,
        3002,
        1,
        9402,
        &tag_zip,
    );
    let tag_file = write_downloaded_zip(dir.path(), &tag_zip);
    assert!(matches!(
        extract_and_bind_artifact_zip(&tag_cand, tag_file.file.path(), None),
        Err(SignError::PolicyViolation(_))
    ));

    // 3. Outer ZIP with path traversal or symlink unix mode must be refused.
    let traversal_zip = make_outer_zip(&[("../evil.tar.gz", b"bad", Some(0o100_644))]);
    let traversal_cand = verified_candidate(
        SigningProduct::DarwinTechnician,
        COMMIT_1,
        3003,
        1,
        9403,
        &traversal_zip,
    );
    let traversal_file = write_downloaded_zip(dir.path(), &traversal_zip);
    assert!(matches!(
        extract_and_bind_artifact_zip(&traversal_cand, traversal_file.file.path(), None),
        Err(SignError::ArchiveInvalid(_))
    ));

    let symlink_zip = make_outer_zip(&[(
        &format!("orbit-agent-{COMMIT_1}-darwin-arm64.zip"),
        b"target",
        Some(0o120_777),
    )]);
    let symlink_cand = verified_candidate(
        SigningProduct::DarwinTechnician,
        COMMIT_1,
        3004,
        1,
        9404,
        &symlink_zip,
    );
    let symlink_file = write_downloaded_zip(dir.path(), &symlink_zip);
    assert!(matches!(
        extract_and_bind_artifact_zip(&symlink_cand, symlink_file.file.path(), None),
        Err(SignError::ArchiveInvalid(_))
    ));

    // 4. Darwin Technician unsigned ZIP: non-ZIP (tar.gz) rejected cleanly.
    let legacy_tarball = make_ustar_tarball("orbit-agent", 0o755, b"macho", false, false);
    let legacy_outer = make_technician_outer_zip(COMMIT_1, &legacy_tarball);
    let legacy_cand = verified_candidate(
        SigningProduct::DarwinTechnician,
        COMMIT_1,
        3005,
        1,
        9405,
        &legacy_outer,
    );
    let legacy_file = write_downloaded_zip(dir.path(), &legacy_outer);
    assert!(matches!(
        extract_and_bind_artifact_zip(&legacy_cand, legacy_file.file.path(), None),
        Err(SignError::ArchiveInvalid(_))
    ));
}

#[test]
fn storage_root_protects_all_ancestor_parents_and_leaf_permissions() {
    let base = tempfile::tempdir().unwrap();
    fs::set_permissions(base.path(), Permissions::from_mode(0o700)).unwrap();

    // 1. Safe private parent -> creates 0700 leaf cleanly.
    let good_parent = base.path().join("private");
    fs::create_dir(&good_parent).unwrap();
    fs::set_permissions(&good_parent, Permissions::from_mode(0o700)).unwrap();
    let good_leaf = good_parent.join("macos-signing-retained");
    ensure_protected_private_dir(&good_leaf).unwrap();
    assert_eq!(fs::metadata(&good_leaf).unwrap().mode() & 0o7777, 0o700);

    // 2. Group-writable ancestor directory -> refused!
    let group_writable = base.path().join("group-writable");
    fs::create_dir(&group_writable).unwrap();
    fs::set_permissions(&group_writable, Permissions::from_mode(0o770)).unwrap();
    assert!(matches!(
        ensure_protected_private_dir(&group_writable.join("macos-signing-retained")),
        Err(SignError::TransferFailed {
            code: error_code::OUTPUT_MISMATCH,
            ..
        })
    ));

    // 3. Symlinked ancestor directory -> refused!
    let sym_parent = base.path().join("sym-parent");
    symlink(&good_parent, &sym_parent).unwrap();
    assert!(matches!(
        ensure_protected_private_dir(&sym_parent.join("macos-signing-retained")),
        Err(SignError::TransferFailed {
            code: error_code::OUTPUT_MISMATCH,
            ..
        })
    ));

    // 4. Existing leaf with loose permissions (0755) -> refused!
    let loose_leaf = good_parent.join("loose-leaf");
    fs::create_dir(&loose_leaf).unwrap();
    fs::set_permissions(&loose_leaf, Permissions::from_mode(0o755)).unwrap();
    assert!(matches!(
        ensure_protected_private_dir(&loose_leaf),
        Err(SignError::TransferFailed {
            code: error_code::OUTPUT_MISMATCH,
            ..
        })
    ));
}

#[laravel::test(app = crate::app::testing)]
async fn recovers_from_offline_login_and_locked_keychain_without_double_signing_or_bypassing_conflict(
    app: Application,
) {
    // The test thread's runtime holds its future on the 2 MiB test stack; this one's state machine outgrows it
    // inside laravel-rust 0.4.0's application scope, so it runs from the heap.
    Box::pin(offline_login_and_locked_keychain_cases(app)).await;
}

async fn offline_login_and_locked_keychain_cases(app: Application) {
    record_serving().await;
    let (_dir, db_path) = private_test_db_dir();
    let mini_calls = Arc::new(AtomicUsize::new(0));
    let calls_cb = Arc::clone(&mini_calls);
    let slot: Arc<Mutex<Option<Arc<Agent>>>> = Arc::new(Mutex::new(None));
    let slot_cb = Arc::clone(&slot);

    // Call 1: offline GUI login (`session_unavailable`)
    // Call 2: locked keychain (`identity_unavailable`)
    // Call 3+: succeeds cleanly!
    let agent = Agent::new_with_node(move |node, kind, params| {
        assert_eq!(node, SIGNING_HOST);
        assert_eq!(kind, action::MACOS_APP_SIGN);
        let attempt = calls_cb.fetch_add(1, Ordering::SeqCst);
        if attempt == 0 {
            return Err(orbit_proto::ActionError::coded(
                error_code::SESSION_UNAVAILABLE,
                "primary_user is not logged into the macOS GUI console",
            ));
        }
        if attempt == 1 {
            return Err(orbit_proto::ActionError::coded(
                error_code::IDENTITY_UNAVAILABLE,
                "Developer ID Application keychain is locked",
            ));
        }
        let order: SignOrder = serde_json::from_value(params.clone()).expect("valid SignOrder");
        let SignOrder::App(app_order) = order else {
            panic!("expected Station AppSignOrder");
        };
        let agent = slot_cb
            .lock()
            .expect("agent slot")
            .clone()
            .expect("agent installed");
        let out_bucket = object::out_bucket("orbit", node);
        agent.put_object(
            &out_bucket,
            app_order.output_object.as_str(),
            SIGNED_STATION_ZIP.to_vec(),
        );
        let receipt = AppSignReceipt {
            bundle: app_order.bundle,
            bundle_id: app_order.expected_bundle_id,
            team_id: TRUSTED_TEAM_ID.into(),
            signed_helpers: app_order.helpers,
            signed_cef_runtime: app_order.signed_cef_runtime,
            sha256: sha256_hex(SIGNED_STATION_ZIP),
            bytes: SIGNED_STATION_ZIP.len() as u64,
            output: OutputObjectRef {
                bucket: out_bucket,
                object: app_order.output_object,
            },
        };
        Ok(serde_json::to_value(receipt).expect("serialize receipt"))
    });
    *slot.lock().expect("agent slot") = Some(Arc::clone(&agent));

    let mut gateway = (*state(&app).await).clone();
    gateway.bus = Arc::new(
        Bus::new(gateway.nats.clone(), &gateway.subject_prefix).with_agent(Arc::clone(&agent)),
    );
    register_mini(
        &gateway,
        true,
        Some(COMMIT_1),
        Some(BINARY_DIGEST_1),
        Some(COMMIT_1),
        Some(BINARY_DIGEST_1),
    )
    .await;

    let station_zip = make_station_outer_zip("0.8.2", COMMIT_1, 4001, 1, UNSIGNED_STATION_ZIP);
    let cand = verified_candidate(
        SigningProduct::AgentStation,
        COMMIT_1,
        4001,
        1,
        9501,
        &station_zip,
    );
    let inspection = SigningInspection {
        branch_head: COMMIT_1.into(),
        main_commits: vec![COMMIT_1.into()],
        agent_station: ProductDiscovery::Candidate(cand),
        darwin_technician: ProductDiscovery::None,
        commander: ProductDiscovery::None,
        orbit_app: ProductDiscovery::None,
        remote_control: ProductDiscovery::None,
        commander_ios: ProductDiscovery::None,
        annotator: ProductDiscovery::None,
        operator: ProductDiscovery::None,
        operator_ios: ProductDiscovery::None,
        vault: ProductDiscovery::None,
        vault_ios: ProductDiscovery::None,
    };
    const TEST_SCHEDULE: &[Duration] = &[Duration::from_secs(60)];
    let policy = RecoveryPolicy {
        max_recovery_attempts: 4,
        schedule: TEST_SCHEDULE,
        cap: Duration::from_secs(60),
    };

    // 1. Primary attempt hits `session_unavailable` -> returns `RetryAfter` + truthful `recoverable` activity.
    let outcome = reconcile_with_policy(
        &gateway,
        &db_path,
        Some(COMMIT_1),
        &inspection,
        fast_timeouts(),
        policy,
        || async { Ok(true) },
        |_, dir| {
            let bytes = station_zip.clone();
            let dir = dir.to_path_buf();
            async move { Ok(write_downloaded_zip(&dir, &bytes)) }
        },
    )
    .await
    .unwrap();
    assert!(matches!(outcome, ReconcileOutcome::RetryAfter { .. }));
    assert_eq!(mini_calls.load(Ordering::SeqCst), 1);

    // 2. Immediate re-tick during cooldown returns `RetryAfter` WITHOUT downloading or calling `mini`.
    let outcome = reconcile_with_policy(
        &gateway,
        &db_path,
        Some(COMMIT_1),
        &inspection,
        fast_timeouts(),
        policy,
        || async { Ok(true) },
        |_, _| async { panic!("must not download during recovery cooldown") },
    )
    .await
    .unwrap();
    assert!(matches!(outcome, ReconcileOutcome::RetryAfter { .. }));
    assert_eq!(mini_calls.load(Ordering::SeqCst), 1);

    // Backdate `operations.finished_at` past the 60s cooldown deterministically (no sleep).
    let past = (Utc::now() - TimeDelta::seconds(120)).to_rfc3339();
    db::sql("UPDATE operations SET finished_at = ?1")
        .unwrap()
        .bind(&past)
        .update()
        .await
        .unwrap();

    // 3. After cooldown, `:r1` hits `identity_unavailable` -> returns `RetryAfter`.
    let outcome = reconcile_with_policy(
        &gateway,
        &db_path,
        Some(COMMIT_1),
        &inspection,
        fast_timeouts(),
        policy,
        || async { Ok(true) },
        |_, dir| {
            let bytes = station_zip.clone();
            let dir = dir.to_path_buf();
            async move { Ok(write_downloaded_zip(&dir, &bytes)) }
        },
    )
    .await
    .unwrap();
    assert!(matches!(outcome, ReconcileOutcome::RetryAfter { .. }));
    assert_eq!(mini_calls.load(Ordering::SeqCst), 2);

    // Backdate past cooldown again.
    db::sql("UPDATE operations SET finished_at = ?1")
        .unwrap()
        .bind(&past)
        .update()
        .await
        .unwrap();

    // 4. Changed unsigned bytes for the SAME `(AgentStation, COMMIT_1)` during recovery MUST fail
    //    closed with `operation.idempotency_conflict` and NEVER spend `:r2`!
    let changed_zip =
        make_station_outer_zip("0.8.2", COMMIT_1, 4002, 1, UNSIGNED_STATION_ZIP_CHANGED);
    let changed_cand = verified_candidate(
        SigningProduct::AgentStation,
        COMMIT_1,
        4002,
        1,
        9502,
        &changed_zip,
    );
    let changed_inspection = SigningInspection {
        branch_head: COMMIT_1.into(),
        main_commits: vec![COMMIT_1.into()],
        agent_station: ProductDiscovery::Candidate(changed_cand),
        darwin_technician: ProductDiscovery::None,
        commander: ProductDiscovery::None,
        orbit_app: ProductDiscovery::None,
        remote_control: ProductDiscovery::None,
        commander_ios: ProductDiscovery::None,
        annotator: ProductDiscovery::None,
        operator: ProductDiscovery::None,
        operator_ios: ProductDiscovery::None,
        vault: ProductDiscovery::None,
        vault_ios: ProductDiscovery::None,
    };
    let outcome = reconcile_with_policy(
        &gateway,
        &db_path,
        Some(COMMIT_1),
        &changed_inspection,
        fast_timeouts(),
        policy,
        || async { Ok(true) },
        |_, dir| {
            let bytes = changed_zip.clone();
            let dir = dir.to_path_buf();
            async move { Ok(write_downloaded_zip(&dir, &bytes)) }
        },
    )
    .await
    .unwrap();
    assert_eq!(outcome, ReconcileOutcome::Idle);
    assert_eq!(
        mini_calls.load(Ordering::SeqCst),
        2,
        "changed bytes during recovery must never dispatch :r2"
    );

    // 5. Original unsigned bytes after cooldown -> `:r2` SUCCEEDS and retains output!
    let outcome = reconcile_with_policy(
        &gateway,
        &db_path,
        Some(COMMIT_1),
        &inspection,
        fast_timeouts(),
        policy,
        || async { Ok(true) },
        |_, dir| {
            let bytes = station_zip.clone();
            let dir = dir.to_path_buf();
            async move { Ok(write_downloaded_zip(&dir, &bytes)) }
        },
    )
    .await
    .unwrap();
    assert_eq!(outcome, ReconcileOutcome::Idle);
    assert_eq!(mini_calls.load(Ordering::SeqCst), 3);

    // 6. Steady-state tick skips download; rebuilt same-bytes run replays `:r2` without calling mini!
    reconcile_with_policy(
        &gateway,
        &db_path,
        Some(COMMIT_1),
        &inspection,
        fast_timeouts(),
        policy,
        || async { Ok(true) },
        |_, _| async { panic!("steady-state after :r2 success must not re-download") },
    )
    .await
    .unwrap();

    let rebuilt_zip = make_station_outer_zip("0.8.2", COMMIT_1, 4003, 1, UNSIGNED_STATION_ZIP);
    let rebuilt_cand = verified_candidate(
        SigningProduct::AgentStation,
        COMMIT_1,
        4003,
        1,
        9503,
        &rebuilt_zip,
    );
    let rebuilt_inspection = SigningInspection {
        branch_head: COMMIT_1.into(),
        main_commits: vec![COMMIT_1.into()],
        agent_station: ProductDiscovery::Candidate(rebuilt_cand),
        darwin_technician: ProductDiscovery::None,
        commander: ProductDiscovery::None,
        orbit_app: ProductDiscovery::None,
        remote_control: ProductDiscovery::None,
        commander_ios: ProductDiscovery::None,
        annotator: ProductDiscovery::None,
        operator: ProductDiscovery::None,
        operator_ios: ProductDiscovery::None,
        vault: ProductDiscovery::None,
        vault_ios: ProductDiscovery::None,
    };
    reconcile_with_policy(
        &gateway,
        &db_path,
        Some(COMMIT_1),
        &rebuilt_inspection,
        fast_timeouts(),
        policy,
        || async { Ok(true) },
        |_, dir| {
            let bytes = rebuilt_zip.clone();
            let dir = dir.to_path_buf();
            async move { Ok(write_downloaded_zip(&dir, &bytes)) }
        },
    )
    .await
    .unwrap();
    assert_eq!(
        mini_calls.load(Ordering::SeqCst),
        3,
        "same-bytes rebuild after :r2 success must replay without signing twice"
    );
    let rows = activities::list(
        &activities::Filter {
            command: Some(AUDIT_COMMAND),
            ..Default::default()
        },
        20,
    )
    .await
    .unwrap();
    assert!(rows.iter().any(|r| r.properties["outcome"] == "recoverable"
        && r.error_code.as_deref() == Some(error_code::SESSION_UNAVAILABLE)));
    assert!(rows.iter().any(|r| r.properties["outcome"] == "recoverable"
        && r.error_code.as_deref() == Some(error_code::IDENTITY_UNAVAILABLE)));
    assert!(rows.iter().any(|r| r.properties["outcome"] == "conflict"
        && r.error_code.as_deref() == Some("operation.idempotency_conflict")));
    assert!(rows.iter().any(|r| r.properties["outcome"] == "signed"
        && r.properties["idempotency_key"] == format!("auto:agent-station:{COMMIT_1}:r2")));
    assert!(rows.iter().any(|r| r.properties["outcome"] == "replayed"
        && r.properties["run_id"] == 4003
        && r.properties["idempotency_key"] == format!("auto:agent-station:{COMMIT_1}:r2")));
}

#[laravel::test(app = crate::app::testing)]
async fn non_recoverable_failure_never_allocates_recovery_slot_and_exhausted_budget_settles_truthfully(
    app: Application,
) {
    record_serving().await;
    let (_dir, db_path) = private_test_db_dir();
    let mini_calls = Arc::new(AtomicUsize::new(0));
    let calls_cb = Arc::clone(&mini_calls);

    // Return `sign_failed` for COMMIT_1 (non-recoverable!) and `session_unavailable` for COMMIT_2 (recoverable!).
    let agent = Agent::new_with_node(move |_node, _kind, params| {
        calls_cb.fetch_add(1, Ordering::SeqCst);
        let order: SignOrder = serde_json::from_value(params.clone()).expect("valid SignOrder");
        let SignOrder::App(app_order) = order else {
            panic!("expected Station AppSignOrder");
        };
        if app_order.source_commit == COMMIT_1 {
            Err(orbit_proto::ActionError::coded(
                error_code::SIGN_FAILED,
                "codesign exited non-zero",
            ))
        } else {
            Err(orbit_proto::ActionError::coded(
                error_code::SESSION_UNAVAILABLE,
                "console logged out",
            ))
        }
    });

    let mut gateway = (*state(&app).await).clone();
    gateway.bus = Arc::new(
        Bus::new(gateway.nats.clone(), &gateway.subject_prefix).with_agent(Arc::clone(&agent)),
    );
    register_mini(
        &gateway,
        true,
        Some(COMMIT_2),
        Some(BINARY_DIGEST_2),
        Some(COMMIT_2),
        Some(BINARY_DIGEST_2),
    )
    .await;

    const ZERO_SCHEDULE: &[Duration] = &[Duration::from_secs(0)];
    let policy = RecoveryPolicy {
        max_recovery_attempts: 1,
        schedule: ZERO_SCHEDULE,
        cap: Duration::from_secs(0),
    };

    // 1. Non-recoverable `sign_failed` on COMMIT_1 -> strictly terminal, NEVER allocates `:r1`!
    let zip_1 = make_station_outer_zip("0.8.3", COMMIT_1, 5001, 1, UNSIGNED_STATION_ZIP);
    let cand_1 = verified_candidate(
        SigningProduct::AgentStation,
        COMMIT_1,
        5001,
        1,
        9601,
        &zip_1,
    );
    let insp_1 = SigningInspection {
        branch_head: COMMIT_1.into(),
        main_commits: vec![COMMIT_1.into()],
        agent_station: ProductDiscovery::Candidate(cand_1),
        darwin_technician: ProductDiscovery::None,
        commander: ProductDiscovery::None,
        orbit_app: ProductDiscovery::None,
        remote_control: ProductDiscovery::None,
        commander_ios: ProductDiscovery::None,
        annotator: ProductDiscovery::None,
        operator: ProductDiscovery::None,
        operator_ios: ProductDiscovery::None,
        vault: ProductDiscovery::None,
        vault_ios: ProductDiscovery::None,
    };
    let outcome = reconcile_with_policy(
        &gateway,
        &db_path,
        Some(COMMIT_2),
        &insp_1,
        fast_timeouts(),
        policy,
        || async { Ok(true) },
        |_, dir| {
            let bytes = zip_1.clone();
            let dir = dir.to_path_buf();
            async move { Ok(write_downloaded_zip(&dir, &bytes)) }
        },
    )
    .await
    .unwrap();
    assert_eq!(outcome, ReconcileOutcome::Idle);
    assert_eq!(mini_calls.load(Ordering::SeqCst), 1);

    // Even a new CI run for COMMIT_1 with identical bytes must NOT allocate `:r1` or call mini again!
    let zip_1_rerun = make_station_outer_zip("0.8.3", COMMIT_1, 5002, 1, UNSIGNED_STATION_ZIP);
    let cand_1_rerun = verified_candidate(
        SigningProduct::AgentStation,
        COMMIT_1,
        5002,
        1,
        9602,
        &zip_1_rerun,
    );
    let insp_1_rerun = SigningInspection {
        branch_head: COMMIT_1.into(),
        main_commits: vec![COMMIT_1.into()],
        agent_station: ProductDiscovery::Candidate(cand_1_rerun),
        darwin_technician: ProductDiscovery::None,
        commander: ProductDiscovery::None,
        orbit_app: ProductDiscovery::None,
        remote_control: ProductDiscovery::None,
        commander_ios: ProductDiscovery::None,
        annotator: ProductDiscovery::None,
        operator: ProductDiscovery::None,
        operator_ios: ProductDiscovery::None,
        vault: ProductDiscovery::None,
        vault_ios: ProductDiscovery::None,
    };
    let outcome = reconcile_with_policy(
        &gateway,
        &db_path,
        Some(COMMIT_2),
        &insp_1_rerun,
        fast_timeouts(),
        policy,
        || async { Ok(true) },
        |_, dir| {
            let bytes = zip_1_rerun.clone();
            let dir = dir.to_path_buf();
            async move { Ok(write_downloaded_zip(&dir, &bytes)) }
        },
    )
    .await
    .unwrap();
    assert_eq!(outcome, ReconcileOutcome::Idle);
    assert_eq!(
        mini_calls.load(Ordering::SeqCst),
        1,
        "non-recoverable sign_failed must NEVER allocate recovery slot or call mini twice"
    );

    // 2. Recoverable `session_unavailable` on COMMIT_2 with `max_recovery_attempts = 1`:
    //    slot 0 -> RetryAfter, slot :r1 -> exhausts budget -> settles truthfully as `failed` (`Idle`)!
    let zip_2 = make_station_outer_zip("0.8.4", COMMIT_2, 5003, 1, UNSIGNED_STATION_ZIP);
    let cand_2 = verified_candidate(
        SigningProduct::AgentStation,
        COMMIT_2,
        5003,
        1,
        9603,
        &zip_2,
    );
    let insp_2 = SigningInspection {
        branch_head: COMMIT_2.into(),
        main_commits: vec![COMMIT_2.into(), COMMIT_1.into()],
        agent_station: ProductDiscovery::Candidate(cand_2),
        darwin_technician: ProductDiscovery::None,
        commander: ProductDiscovery::None,
        orbit_app: ProductDiscovery::None,
        remote_control: ProductDiscovery::None,
        commander_ios: ProductDiscovery::None,
        annotator: ProductDiscovery::None,
        operator: ProductDiscovery::None,
        operator_ios: ProductDiscovery::None,
        vault: ProductDiscovery::None,
        vault_ios: ProductDiscovery::None,
    };
    let outcome_0 = reconcile_with_policy(
        &gateway,
        &db_path,
        Some(COMMIT_2),
        &insp_2,
        fast_timeouts(),
        policy,
        || async { Ok(true) },
        |_, dir| {
            let bytes = zip_2.clone();
            let dir = dir.to_path_buf();
            async move { Ok(write_downloaded_zip(&dir, &bytes)) }
        },
    )
    .await
    .unwrap();
    assert!(matches!(outcome_0, ReconcileOutcome::RetryAfter { .. }));
    assert_eq!(mini_calls.load(Ordering::SeqCst), 2);

    let outcome_1 = reconcile_with_policy(
        &gateway,
        &db_path,
        Some(COMMIT_2),
        &insp_2,
        fast_timeouts(),
        policy,
        || async { Ok(true) },
        |_, dir| {
            let bytes = zip_2.clone();
            let dir = dir.to_path_buf();
            async move { Ok(write_downloaded_zip(&dir, &bytes)) }
        },
    )
    .await
    .unwrap();
    assert_eq!(outcome_1, ReconcileOutcome::Idle);
    assert_eq!(mini_calls.load(Ordering::SeqCst), 3);

    let rows = activities::list(
        &activities::Filter {
            command: Some(AUDIT_COMMAND),
            ..Default::default()
        },
        20,
    )
    .await
    .unwrap();
    assert!(
        rows.iter().any(|r| {
            r.properties["source_commit"] == COMMIT_2
                && r.properties["outcome"] == "failed"
                && r.properties["recovery_exhausted"] == true
                && r.error_code.as_deref() == Some(error_code::SESSION_UNAVAILABLE)
        }),
        "exhausted recovery budget must record truthful terminal failure: {rows:?}"
    );
}

#[laravel::test(app = crate::app::testing)]
async fn pre_admission_transient_failure_recovers_with_same_key_while_post_admission_timeout_stays_terminal(
    app: Application,
) {
    record_serving().await;
    let (_dir, db_path) = private_test_db_dir();

    // 1. Gateway with no NATS object store attached: staging `put_verified_for_node` fails with
    //    `SignError::TransferFailed { code: INPUT_UNAVAILABLE }` strictly BEFORE any keyed
    //    Operation is admitted in SQLite.
    let gateway_no_store = (*state(&app).await).clone();
    register_mini(
        &gateway_no_store,
        true,
        Some(COMMIT_1),
        Some(BINARY_DIGEST_1),
        Some(COMMIT_1),
        Some(BINARY_DIGEST_1),
    )
    .await;

    let station_zip = make_station_outer_zip("0.8.5", COMMIT_1, 6001, 1, UNSIGNED_STATION_ZIP);
    let cand = verified_candidate(
        SigningProduct::AgentStation,
        COMMIT_1,
        6001,
        1,
        9701,
        &station_zip,
    );
    let inspection = SigningInspection {
        branch_head: COMMIT_1.into(),
        main_commits: vec![COMMIT_1.into()],
        agent_station: ProductDiscovery::Candidate(cand.clone()),
        darwin_technician: ProductDiscovery::None,
        commander: ProductDiscovery::None,
        orbit_app: ProductDiscovery::None,
        remote_control: ProductDiscovery::None,
        commander_ios: ProductDiscovery::None,
        annotator: ProductDiscovery::None,
        operator: ProductDiscovery::None,
        operator_ios: ProductDiscovery::None,
        vault: ProductDiscovery::None,
        vault_ios: ProductDiscovery::None,
    };
    const TEST_SCHEDULE: &[Duration] = &[Duration::from_secs(60)];
    let policy = RecoveryPolicy {
        max_recovery_attempts: 3,
        schedule: TEST_SCHEDULE,
        cap: Duration::from_secs(60),
    };

    let fast_stage_timeout = SigningTimeouts {
        transfer: Duration::from_millis(50),
        operation: Duration::from_secs(10),
        cleanup: Duration::from_millis(50),
    };
    let outcome = reconcile_with_policy(
        &gateway_no_store,
        &db_path,
        Some(COMMIT_1),
        &inspection,
        fast_stage_timeout,
        policy,
        || async { Ok(true) },
        |_, dir| {
            let bytes = station_zip.clone();
            let dir = dir.to_path_buf();
            async move { Ok(write_downloaded_zip(&dir, &bytes)) }
        },
    )
    .await
    .unwrap();
    assert!(
        matches!(outcome, ReconcileOutcome::RetryAfter { .. }),
        "pre-admission object-store failure must return RetryAfter, got {outcome:?}"
    );

    let hub = hub_caller(&gateway_no_store).await.unwrap();
    let primary_key = idempotency_key(SigningProduct::AgentStation, COMMIT_1);
    assert!(
        idb::find(&hub.idempotency_scope, action::MACOS_APP_SIGN, &primary_key)
            .await
            .unwrap()
            .is_none(),
        "pre-admission failure must not have admitted a keyed Operation"
    );
    assert_eq!(
        settled_watermarks(&gateway_no_store)
            .await
            .unwrap()
            .agent_station,
        None,
        "pre-admission recoverable failure must not advance settled watermark"
    );

    // 2. Immediate re-tick during pre-admission cooldown honors RetryAfter WITHOUT re-downloading.
    let during_cooldown = reconcile_with_policy(
        &gateway_no_store,
        &db_path,
        None,
        &inspection,
        fast_timeouts(),
        policy,
        || async { Ok(true) },
        |_, _| async { panic!("must not re-download during pre-admission backoff cooldown") },
    )
    .await
    .unwrap();
    assert!(matches!(
        during_cooldown,
        ReconcileOutcome::RetryAfter { .. }
    ));

    // 3. Even if a legacy pre-admission `failed` audit row (operation_id IS NULL,
    //    error_code = output_unavailable) exists with no keyed Operation, `already_handled_exact_artifact`
    //    must NOT permanently lock out recovery.
    let past_retry = (Utc::now() - TimeDelta::seconds(120)).to_rfc3339();
    db::sql(
        "UPDATE activities
         SET properties = json_set(properties, '$.next_retry_at', ?1)
         WHERE command = ?2",
    )
    .unwrap()
    .bind(&past_retry)
    .bind(AUDIT_COMMAND)
    .update()
    .await
    .unwrap();
    record_audit_if_new(
        &cand,
        &primary_key,
        "failed",
        "failed",
        Some(error_code::OUTPUT_UNAVAILABLE),
        Some("transient ensure_out_bucket failure"),
        None,
        None,
    )
    .await
    .unwrap();
    assert!(
        !already_handled_exact_artifact(&hub.idempotency_scope, &cand)
            .await
            .unwrap(),
        "pre-admission transient failed audit without keyed Operation must remain recoverable"
    );

    // 4. Once NATS/object store recovers, retry succeeds using the EXACT SAME primary key (no :r1).
    let mini_calls = Arc::new(AtomicUsize::new(0));
    let calls_cb = Arc::clone(&mini_calls);
    let slot: Arc<Mutex<Option<Arc<Agent>>>> = Arc::new(Mutex::new(None));
    let slot_cb = Arc::clone(&slot);
    let agent = Agent::new_with_node(move |node, kind, params| {
        assert_eq!(node, SIGNING_HOST);
        assert_eq!(kind, action::MACOS_APP_SIGN);
        calls_cb.fetch_add(1, Ordering::SeqCst);
        let order: SignOrder = serde_json::from_value(params.clone()).expect("valid SignOrder");
        let SignOrder::App(app_order) = order else {
            panic!("expected Station AppSignOrder");
        };
        if app_order.source_commit == COMMIT_2 {
            // Simulate a post-admission ambiguous signing timeout / failure on COMMIT_2.
            return Err(orbit_proto::ActionError::coded(
                "operation.timed_out",
                "codesign reply lost after dispatch",
            ));
        }
        let agent = slot_cb
            .lock()
            .expect("agent slot")
            .clone()
            .expect("agent installed");
        let out_bucket = object::out_bucket("orbit", node);
        agent.put_object(
            &out_bucket,
            app_order.output_object.as_str(),
            SIGNED_STATION_ZIP.to_vec(),
        );
        let receipt = AppSignReceipt {
            bundle: app_order.bundle,
            bundle_id: app_order.expected_bundle_id,
            team_id: TRUSTED_TEAM_ID.into(),
            signed_helpers: app_order.helpers,
            signed_cef_runtime: app_order.signed_cef_runtime,
            sha256: sha256_hex(SIGNED_STATION_ZIP),
            bytes: SIGNED_STATION_ZIP.len() as u64,
            output: OutputObjectRef {
                bucket: out_bucket,
                object: app_order.output_object,
            },
        };
        Ok(serde_json::to_value(receipt).expect("serialize receipt"))
    });
    *slot.lock().expect("agent slot") = Some(Arc::clone(&agent));

    let mut gateway = gateway_no_store.clone();
    gateway.bus = Arc::new(
        Bus::new(gateway.nats.clone(), &gateway.subject_prefix).with_agent(Arc::clone(&agent)),
    );
    let seal_key = agent.seal_key(SIGNING_HOST);
    db::sql("UPDATE nodes SET seal_key = ?1 WHERE name = ?2")
        .unwrap()
        .bind(&seal_key)
        .bind(SIGNING_HOST)
        .update()
        .await
        .unwrap();
    let mut beat = crate::presence::test_beat(SIGNING_HOST);
    beat.version = "0.1.0".into();
    beat.seal_key = seal_key;
    beat.runtime_version = Some(COMMIT_1.into());
    beat.sha256 = Some(BINARY_DIGEST_1.into());
    gateway.presence.test_put(beat, Utc::now());

    let recovered = reconcile_with_policy(
        &gateway,
        &db_path,
        Some(COMMIT_1),
        &inspection,
        fast_timeouts(),
        policy,
        || async { Ok(true) },
        |_, dir| {
            let bytes = station_zip.clone();
            let dir = dir.to_path_buf();
            async move { Ok(write_downloaded_zip(&dir, &bytes)) }
        },
    )
    .await
    .unwrap();
    assert_eq!(recovered, ReconcileOutcome::Idle);
    assert_eq!(mini_calls.load(Ordering::SeqCst), 1);

    // Identical primary key succeeded; `:r1` was NEVER created!
    let primary_rec = idb::find(&hub.idempotency_scope, action::MACOS_APP_SIGN, &primary_key)
        .await
        .unwrap()
        .expect("primary key must be recorded after recovery");
    assert_eq!(
        db::get_operation(primary_rec.operation_id)
            .await
            .unwrap()
            .unwrap()
            .status,
        Status::Succeeded
    );
    let r1_key = slot_idempotency_key(SigningProduct::AgentStation, COMMIT_1, 1);
    assert!(
        idb::find(&hub.idempotency_scope, action::MACOS_APP_SIGN, &r1_key)
            .await
            .unwrap()
            .is_none(),
        "pre-admission retry must preserve identical primary key and never allocate :r1"
    );

    // Settled watermark now records COMMIT_1 (run 6001, attempt 1).
    let wm = settled_watermarks(&gateway)
        .await
        .unwrap()
        .agent_station
        .expect("settled Station watermark expected after signing");
    assert_eq!(wm.source_commit, COMMIT_1);
    assert_eq!(wm.run_id, 6001);
    assert_eq!(wm.run_attempt, 1);

    // 5. Post-admission ambiguous failure (`operation.timed_out` after keyed Operation admitted) on
    //    COMMIT_2 MUST be strictly terminal and NEVER re-dispatch!
    let zip_2 = make_station_outer_zip("0.8.6", COMMIT_2, 6002, 1, UNSIGNED_STATION_ZIP);
    let cand_2 = verified_candidate(
        SigningProduct::AgentStation,
        COMMIT_2,
        6002,
        1,
        9702,
        &zip_2,
    );
    let insp_2 = SigningInspection {
        branch_head: COMMIT_2.into(),
        main_commits: vec![COMMIT_2.into(), COMMIT_1.into()],
        agent_station: ProductDiscovery::Candidate(cand_2.clone()),
        darwin_technician: ProductDiscovery::None,
        commander: ProductDiscovery::None,
        orbit_app: ProductDiscovery::None,
        remote_control: ProductDiscovery::None,
        commander_ios: ProductDiscovery::None,
        annotator: ProductDiscovery::None,
        operator: ProductDiscovery::None,
        operator_ios: ProductDiscovery::None,
        vault: ProductDiscovery::None,
        vault_ios: ProductDiscovery::None,
    };
    let post_outcome = reconcile_with_policy(
        &gateway,
        &db_path,
        Some(COMMIT_1),
        &insp_2,
        fast_timeouts(),
        policy,
        || async { Ok(true) },
        |_, dir| {
            let bytes = zip_2.clone();
            let dir = dir.to_path_buf();
            async move { Ok(write_downloaded_zip(&dir, &bytes)) }
        },
    )
    .await
    .unwrap();
    assert_eq!(
        post_outcome,
        ReconcileOutcome::Idle,
        "post-admission operation.timed_out must be terminal (Idle), never RetryAfter"
    );
    assert_eq!(mini_calls.load(Ordering::SeqCst), 2);
    assert!(
        already_handled_exact_artifact(&hub.idempotency_scope, &cand_2)
            .await
            .unwrap(),
        "post-admission operation.timed_out must be treated as permanently handled"
    );

    // Subsequent wake MUST NOT re-download or re-dispatch COMMIT_2!
    let repeat_post = reconcile_with_policy(
        &gateway,
        &db_path,
        Some(COMMIT_1),
        &insp_2,
        fast_timeouts(),
        policy,
        || async { Ok(true) },
        |_, _| async { panic!("must never re-download or re-dispatch post-admission failure") },
    )
    .await
    .unwrap();
    assert_eq!(repeat_post, ReconcileOutcome::Idle);
    assert_eq!(mini_calls.load(Ordering::SeqCst), 2);
}

#[derive(Default)]
struct CommanderBundleOpts {
    omit_cef_bytes_key: bool,
    different_cef_renderer: bool,
    extra_macos_binary: bool,
    include_code_signature: bool,
    omit_icon_plist_key: bool,
    icon_plist_override: Option<String>,
    omit_icon_file: bool,
    empty_icon_file: bool,
    harmonized: bool,
    legacy_host_path: bool,
    /// Replaces the `.app` root directory name (default `Commander.app`).
    bundle_name_override: Option<&'static str>,
    /// Replaces the `CFBundleName` value (default `Commander`).
    cf_bundle_name_override: Option<&'static str>,
    /// Replaces the `CFBundleDisplayName` value (default `Commander`).
    cf_bundle_display_name_override: Option<&'static str>,
    /// Ships the CEF helpers inside the nested `Contents/Helpers/Commander CEF Host.app` with
    /// `conn-cef-host` instead of flat under `Contents/MacOS/`.
    nested_cef_host: bool,
    /// With `nested_cef_host`, also keeps the flat CEF helpers (a mixed layout).
    mixed_flat_cef_helpers: bool,
    /// With `nested_cef_host`, omits `conn-cef-host` from the nested bundle.
    omit_cef_host_executable: bool,
    /// With `nested_cef_host`, adds an unexpected executable inside the nested bundle.
    extra_cef_host_binary: bool,
    /// With `nested_cef_host`, replaces the nested `CFBundleIdentifier`.
    cef_host_identifier_override: Option<&'static str>,
    /// Adds an unexpected nested `.app` under `Contents/Helpers/`.
    extra_helpers_bundle: bool,
    /// Adds the optional outer `Contents/MacOS/conn-panel-service` daemon.
    panel_service: bool,
    /// With `panel_service`, ships it as an empty file.
    empty_panel_service: bool,
    /// Ships `conn-panel-service` inside the nested CEF host's `Contents/MacOS/` instead of the
    /// outer `Contents/MacOS/` (requires `nested_cef_host`).
    panel_service_in_cef_host: bool,
    /// Ships `Contents/MacOS/conn-panel-service/` as a directory instead of an executable.
    panel_service_directory: bool,
}

fn make_commander_inner_zip(
    version: &str,
    commit: &str,
    cef_pin: Option<(&str, &str, u64)>,
    opts: CommanderBundleOpts,
) -> Vec<u8> {
    let (name, id, exe) = if opts.harmonized {
        ("Conn", "dev.hardimpact.conn", "conn")
    } else {
        ("Commander", "com.nckrtl.conn", "conn-app")
    };
    let mut plist = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleIdentifier</key>
    <string>{id}</string>
    <key>CFBundleExecutable</key>
    <string>{exe}</string>
    <key>CFBundleName</key>
    <string>{cf_bundle_name}</string>
    <key>CFBundleDisplayName</key>
    <string>{cf_bundle_display_name}</string>
    <key>CFBundlePackageType</key>
    <string>APPL</string>
    <key>CFBundleShortVersionString</key>
    <string>{version}</string>
    <key>CFBundleVersion</key>
    <string>1</string>
    <key>OrbitSourceCommit</key>
    <string>{commit}</string>
"#,
        cf_bundle_name = opts.cf_bundle_name_override.unwrap_or(name),
        cf_bundle_display_name = opts.cf_bundle_display_name_override.unwrap_or(name),
    );
    let app = opts.bundle_name_override.unwrap_or(if opts.harmonized {
        "Conn.app"
    } else {
        "Commander.app"
    });
    if !opts.omit_icon_plist_key {
        let icon_value = opts.icon_plist_override.as_deref().unwrap_or("Conn");
        plist.push_str(&format!(
            "    <key>CFBundleIconFile</key>\n    <string>{icon_value}</string>\n"
        ));
    }
    if let Some((cef_ver, cef_sha, cef_bytes)) = cef_pin {
        plist.push_str(&format!(
            "    <key>OrbitCefVersion</key>\n    <string>{cef_ver}</string>\n"
        ));
        plist.push_str(&format!(
            "    <key>OrbitCefArchiveSha256</key>\n    <string>{cef_sha}</string>\n"
        ));
        if !opts.omit_cef_bytes_key {
            plist.push_str(&format!(
                "    <key>OrbitCefArchiveBytes</key>\n    <integer>{cef_bytes}</integer>\n"
            ));
        }
    }
    plist.push_str("</dict>\n</plist>\n");
    let plist_bytes = plist.into_bytes();

    let helper_bin = b"\xcf\xfa\xed\xfe-cef-helper-macho".to_vec();
    let renderer_bin = if opts.different_cef_renderer {
        b"\xcf\xfa\xed\xfe-cef-renderer-DIFFERENT".to_vec()
    } else {
        helper_bin.clone()
    };

    let host_name = if opts.legacy_host_path {
        "Commander"
    } else {
        name
    };
    let host = format!("{app}/Contents/Helpers/{host_name} CEF Host.app");
    let cef_dir = if opts.nested_cef_host {
        format!("{host}/Contents/MacOS")
    } else {
        format!("{app}/Contents/MacOS")
    };
    let mut entries: Vec<(String, Vec<u8>, Option<u32>)> = vec![
        (
            format!("{app}/Contents/Info.plist"),
            plist_bytes,
            Some(0o100_644),
        ),
        (
            format!("{app}/Contents/MacOS/{exe}"),
            b"\xcf\xfa\xed\xfe-conn-app-macho".to_vec(),
            Some(0o100_755),
        ),
        (
            format!("{app}/Contents/MacOS/conn-browser-panel"),
            b"\xcf\xfa\xed\xfe-browser-panel-macho".to_vec(),
            Some(0o100_755),
        ),
        (
            format!("{app}/Contents/MacOS/conn-database-helper"),
            b"\xcf\xfa\xed\xfe-database-helper-macho".to_vec(),
            Some(0o100_755),
        ),
        (
            format!("{cef_dir}/conn-cef-helper"),
            helper_bin.clone(),
            Some(0o100_755),
        ),
        (
            format!("{cef_dir}/conn-cef-renderer"),
            renderer_bin,
            Some(0o100_755),
        ),
    ];
    if opts.nested_cef_host {
        let host_plist = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleIdentifier</key>
    <string>{}</string>
    <key>CFBundleExecutable</key>
    <string>conn-cef-host</string>
    <key>CFBundlePackageType</key>
    <string>APPL</string>
</dict>
</plist>
"#,
            opts.cef_host_identifier_override
                .unwrap_or(if opts.harmonized {
                    "dev.hardimpact.conn.cef-host"
                } else {
                    "com.nckrtl.conn.cef-host"
                })
        );
        entries.push((
            format!("{host}/Contents/Info.plist"),
            host_plist.into_bytes(),
            Some(0o100_644),
        ));
        if !opts.omit_cef_host_executable {
            entries.push((
                format!("{host}/Contents/MacOS/conn-cef-host"),
                b"\xcf\xfa\xed\xfe-cef-host-macho".to_vec(),
                Some(0o100_755),
            ));
        }
        if opts.extra_cef_host_binary {
            entries.push((
                format!("{host}/Contents/MacOS/conn-cef-gpu"),
                b"\xcf\xfa\xed\xfe-unexpected".to_vec(),
                Some(0o100_755),
            ));
        }
        if opts.mixed_flat_cef_helpers {
            for name in ["conn-cef-helper", "conn-cef-renderer"] {
                entries.push((
                    format!("{app}/Contents/MacOS/{name}"),
                    helper_bin.clone(),
                    Some(0o100_755),
                ));
            }
        }
    }
    if opts.panel_service || opts.panel_service_in_cef_host {
        let dir = if opts.panel_service_in_cef_host {
            format!("{host}/Contents/MacOS")
        } else {
            format!("{app}/Contents/MacOS")
        };
        let bytes = if opts.empty_panel_service {
            Vec::new()
        } else {
            b"\xcf\xfa\xed\xfe-panel-service-macho".to_vec()
        };
        entries.push((format!("{dir}/conn-panel-service"), bytes, Some(0o100_755)));
    }
    if opts.panel_service_directory {
        entries.push((
            format!("{app}/Contents/MacOS/conn-panel-service/"),
            Vec::new(),
            Some(0o040_755),
        ));
    }
    if opts.extra_helpers_bundle {
        entries.push((
            format!("{app}/Contents/Helpers/Other.app/Contents/MacOS/other"),
            b"\xcf\xfa\xed\xfe-unexpected".to_vec(),
            Some(0o100_755),
        ));
    }
    if !opts.omit_icon_file {
        let icon_bytes = if opts.empty_icon_file {
            Vec::new()
        } else {
            b"icns-conn-fixture".to_vec()
        };
        entries.push((
            format!("{app}/Contents/Resources/Conn.icns"),
            icon_bytes,
            Some(0o100_644),
        ));
    }
    if opts.extra_macos_binary {
        entries.push((
            format!("{app}/Contents/MacOS/unexpected-helper"),
            b"\xcf\xfa\xed\xfe-unexpected".to_vec(),
            Some(0o100_755),
        ));
    }
    if opts.include_code_signature {
        entries.push((
            format!("{app}/Contents/_CodeSignature/CodeResources"),
            b"<plist/>".to_vec(),
            Some(0o100_644),
        ));
    }

    let borrowed: Vec<(&str, &[u8], Option<u32>)> = entries
        .iter()
        .map(|(name, data, mode)| (name.as_str(), data.as_slice(), *mode))
        .collect();
    make_outer_zip(&borrowed)
}

fn make_commander_outer_zip(version: &str, inner_zip_bytes: &[u8]) -> Vec<u8> {
    let zip_name = format!("conn-gpui-{version}-macos-arm64-unsigned.zip");
    make_outer_zip(&[(&zip_name, inner_zip_bytes, Some(0o100_644))])
}

struct SeedCefOpts<'a> {
    archive_sha256: &'a str,
    archive_bytes: u64,
    receipt_team_id: &'a str,
    receipt_upstream_sha256: &'a str,
    retained: bool,
    meta_sha256_override: Option<&'a str>,
    meta_bytes_override: Option<u64>,
    slot_attempt: u32,
}

impl<'a> SeedCefOpts<'a> {
    fn valid(archive_sha256: &'a str, archive_bytes: u64) -> Self {
        Self {
            archive_sha256,
            archive_bytes,
            receipt_team_id: TRUSTED_TEAM_ID,
            receipt_upstream_sha256: CEF_UPSTREAM_SHA256,
            retained: true,
            meta_sha256_override: None,
            meta_bytes_override: None,
            slot_attempt: 0,
        }
    }
}

async fn seed_published_cef_runtime(
    gateway: &AppState,
    db_path: &Path,
    opts: SeedCefOpts<'_>,
) -> Uuid {
    let policy = chromium::compiled_policy();
    let hub = hub_caller(gateway).await.expect("hub caller");
    let op_id = Uuid::new_v4();
    let now = Utc::now();
    let slot_key = chromium::slot_idempotency_key(&policy, opts.slot_attempt);

    let receipt = ChromiumSignReceipt {
        chromium: ApprovedChromium::CefFrameworkArm64,
        cef_version: CEF_VERSION.into(),
        platform: CEF_PLATFORM.into(),
        package_root_name: CEF_PACKAGE_ROOT_NAME.into(),
        framework_name: CEF_FRAMEWORK_NAME.into(),
        identifier: CEF_FRAMEWORK_IDENTIFIER.into(),
        team_id: opts.receipt_team_id.into(),
        signed_identifiers: vec![CEF_FRAMEWORK_IDENTIFIER.into()],
        upstream_sha256: Sha256Hex::parse(opts.receipt_upstream_sha256).expect("upstream sha"),
        sha256: Sha256Hex::parse(opts.archive_sha256).expect("archive sha"),
        bytes: opts.archive_bytes,
        output: OutputObjectRef {
            bucket: object::out_bucket("orbit", SIGNING_HOST),
            object: orbit_proto::macos_signing::ObjectKey::parse("chromium-test-out-zip")
                .expect("object key"),
        },
    };

    let chromium_policy_id = orbit_gateway_core::macos_signing::ChromiumTarget::CefFrameworkArm64
        .policy()
        .id;
    let op = db::Operation {
        id: op_id,
        node: SIGNING_HOST.into(),
        kind: action::MACOS_APP_SIGN.into(),
        input: json!({
            "policy": chromium_policy_id,
            "chromium": ApprovedChromium::CefFrameworkArm64,
            "cef_version": CEF_VERSION,
            "platform": CEF_PLATFORM,
            "package_root_name": CEF_PACKAGE_ROOT_NAME,
            "framework_name": CEF_FRAMEWORK_NAME,
            "identifier": CEF_FRAMEWORK_IDENTIFIER,
            "team_id": TRUSTED_TEAM_ID,
            "repository": APPROVED_REPOSITORY,
            "source_commit": COMMIT_1,
            "retained": opts.retained,
            "input": {
                "object": "macos-signing/in/chromium-test.tar.bz2",
                "sha256": CEF_UPSTREAM_SHA256,
                "bytes": CEF_UPSTREAM_BYTES,
            },
            "output_object": "chromium-test-out-zip",
        }),
        status: Status::Succeeded,
        result: Some(json!({
            "policy": chromium_policy_id,
            "chromium": ApprovedChromium::CefFrameworkArm64,
            "cef_version": CEF_VERSION,
            "platform": CEF_PLATFORM,
            "package_root_name": CEF_PACKAGE_ROOT_NAME,
            "framework_name": CEF_FRAMEWORK_NAME,
            "identifier": CEF_FRAMEWORK_IDENTIFIER,
            "repository": APPROVED_REPOSITORY,
            "source_commit": COMMIT_1,
            "input_sha256": CEF_UPSTREAM_SHA256,
            "input_bytes": CEF_UPSTREAM_BYTES,
            "retained": opts.retained,
            "retained_artifact": "signed.zip",
            "receipt": receipt,
        })),
        error: None,
        error_code: None,
        created_at: now,
        finished_at: Some(now),
    };
    db::insert_operation(&op)
        .await
        .expect("insert chromium operation");
    db::finish_operation(&op)
        .await
        .expect("finish chromium operation");

    idb::store(
        &idb::NewRecord {
            caller: &hub.idempotency_scope,
            scope: action::MACOS_APP_SIGN,
            key: &slot_key,
            fingerprint: "test-chromium-fingerprint",
            secret_verifier: None,
            operation_id: op_id,
        },
        now,
    )
    .await
    .expect("store chromium idempotency record");

    let meta_sha = opts.meta_sha256_override.unwrap_or(opts.archive_sha256);
    let meta_bytes = opts.meta_bytes_override.unwrap_or(opts.archive_bytes);
    let pin_key = policy.idempotency_key();
    activities::insert(&activities::NewActivity {
        request_id: Uuid::new_v4().to_string(),
        command: chromium::AUDIT_COMMAND.into(),
        method: "SYSTEM".into(),
        path: "/api/v1/gateway/release-automation".into(),
        status: "succeeded",
        http_status: Some(200),
        error_code: None,
        message: Some("signed and verified published Chromium runtime".into()),
        caller_node: None,
        caller_ip: None,
        target_node: Some(SIGNING_HOST.into()),
        target_type: Some("macos_signing".into()),
        target_id: Some(pin_key.clone()),
        operation_id: Some(op_id.to_string()),
        duration_ms: 0,
        properties: json!({
            "outcome": "published",
            "idempotency_key": slot_key,
            "cef_version": CEF_VERSION,
            "platform": CEF_PLATFORM,
            "release_tag": CEF_RELEASE_TAG,
            "asset_name": CEF_ASSET_NAME,
            "public_url": policy.public_download_url(),
            "signed_sha256": meta_sha,
            "signed_bytes": meta_bytes,
            "source_commit": COMMIT_1,
        }),
        created_at: now,
    })
    .await
    .expect("record chromium published activity");

    let root = retention_storage_root(db_path).expect("retention root");
    ensure_protected_private_dir(&root).expect("ensure private retention root");
    let meta_path = chromium::metadata_path(db_path, &policy).expect("metadata path");
    let meta_doc = chromium::VerifiedChromiumMetadata {
        schema: 1,
        cef_version: CEF_VERSION.into(),
        platform: CEF_PLATFORM.into(),
        pin_key,
        upstream_sha256: CEF_UPSTREAM_SHA256.into(),
        upstream_bytes: CEF_UPSTREAM_BYTES,
        release_tag: CEF_RELEASE_TAG.into(),
        asset_name: CEF_ASSET_NAME.into(),
        public_url: policy.public_download_url(),
        signed_sha256: meta_sha.into(),
        signed_bytes: meta_bytes,
        operation_id: op_id,
        source_commit: COMMIT_1.into(),
        verified_at: now,
    };
    let json_bytes = serde_json::to_vec_pretty(&meta_doc).expect("serialize metadata");
    fs::write(&meta_path, &json_bytes).expect("write chromium metadata");
    fs::set_permissions(&meta_path, Permissions::from_mode(0o600)).expect("chmod 0600");
    op_id
}

#[tokio::test]
async fn commander_end_to_end_sign_retain_replay_restart_and_conflict_on_changed_bytes_or_cef_binding()
 {
    let (_dir, db_path) = private_test_db_dir();
    let app_key = laravel::crypt::Encrypter::generate_key(laravel::crypt::Cipher::Aes256Cbc);
    let mini_calls = Arc::new(AtomicUsize::new(0));
    let signed_tarball = Arc::new(make_ustar_tarball(
        "orbit-agent",
        0o755,
        b"signed-orbit-agent-macho",
        false,
        false,
    ));
    let commander_helpers: Arc<Mutex<Vec<Vec<ApprovedHelper>>>> = Arc::default();
    let agent = make_recording_signing_agent(
        Arc::clone(&mini_calls),
        Arc::clone(&signed_tarball),
        Arc::clone(&commander_helpers),
    );

    let inner_zip_1 = make_commander_inner_zip(
        "0.9.0",
        COMMIT_1,
        Some((CEF_VERSION, CEF_ARCHIVE_SHA256_1, CEF_ARCHIVE_BYTES_1)),
        // The future CEF Host 4 layout: nested host plus the optional outer conn-panel-service.
        CommanderBundleOpts {
            nested_cef_host: true,
            panel_service: true,
            ..Default::default()
        },
    );
    let outer_zip_1 = make_commander_outer_zip("0.9.0", &inner_zip_1);
    let cmd_cand_1 = verified_candidate(
        SigningProduct::Commander,
        COMMIT_1,
        8001,
        1,
        9801,
        &outer_zip_1,
    );

    let app1 = crate::app::testing_on(&db_path, &app_key, Arc::clone(&agent));
    let (cmd_op_id, cmd_retained_path) = app1
        .scope(async || {
            crate::app::migrate().await.expect("migrate");
            record_serving().await;
            let gateway = state(&app1).await;
            register_mini(
                &gateway,
                true,
                Some(COMMIT_1),
                Some(BINARY_DIGEST_1),
                Some(COMMIT_1),
                Some(BINARY_DIGEST_1),
            )
            .await;
            seed_published_cef_runtime(
                &gateway,
                &db_path,
                SeedCefOpts::valid(CEF_ARCHIVE_SHA256_1, CEF_ARCHIVE_BYTES_1),
            )
            .await;

            let inspection = SigningInspection {
                branch_head: COMMIT_1.into(),
                main_commits: vec![COMMIT_1.into(), OLD_AGENT.into()],
                agent_station: ProductDiscovery::None,
                darwin_technician: ProductDiscovery::None,
                commander: ProductDiscovery::Candidate(cmd_cand_1.clone()),
                orbit_app: ProductDiscovery::None,
                remote_control: ProductDiscovery::None,
                commander_ios: ProductDiscovery::None,
                annotator: ProductDiscovery::None,
                operator: ProductDiscovery::None,
                operator_ios: ProductDiscovery::None,
                vault: ProductDiscovery::None,
                vault_ios: ProductDiscovery::None,
            };
            let downloads = Arc::new(AtomicUsize::new(0));
            let downloads_cb = Arc::clone(&downloads);
            let outcome = reconcile_products(
                &gateway,
                &db_path,
                Some(COMMIT_1),
                &inspection,
                &[SigningProduct::Commander],
                fast_timeouts(),
                || async { Ok(true) },
                |cand, dir| {
                    assert_eq!(cand.product, SigningProduct::Commander);
                    downloads_cb.fetch_add(1, Ordering::SeqCst);
                    let bytes = outer_zip_1.clone();
                    let dir = dir.to_path_buf();
                    async move { Ok(write_downloaded_zip(&dir, &bytes)) }
                },
            )
            .await
            .expect("commander first reconcile");
            assert_eq!(outcome, ReconcileOutcome::Idle);
            assert_eq!(mini_calls.load(Ordering::SeqCst), 1);
            assert_eq!(downloads.load(Ordering::SeqCst), 1);
            // The exact verified layout reaches mini's order and its echoed receipt.
            assert_eq!(
                *commander_helpers.lock().expect("commander helpers lock"),
                vec![COMMANDER_NESTED_CEF_HOST_WITH_PANEL_SERVICE_HELPERS.to_vec()]
            );

            let hub = hub_caller(&gateway).await.unwrap();
            let cmd_key = idempotency_key(SigningProduct::Commander, COMMIT_1);
            assert_eq!(cmd_key, format!("auto:commander:{COMMIT_1}"));
            let cmd_rec = idb::find(&hub.idempotency_scope, action::MACOS_APP_SIGN, &cmd_key)
                .await
                .unwrap()
                .expect("commander key stored");

            let retained_root = retention_storage_root(&db_path).unwrap();
            let cmd_dir = retained_root.join(cmd_rec.operation_id.to_string());
            assert_eq!(
                fs::read(cmd_dir.join("signed.zip")).unwrap(),
                SIGNED_COMMANDER_ZIP
            );
            assert_eq!(fs::metadata(&cmd_dir).unwrap().mode() & 0o7777, 0o700);
            assert_eq!(
                fs::metadata(cmd_dir.join("signed.zip")).unwrap().mode() & 0o7777,
                0o600
            );

            // Watermark advances ONLY for Commander, leaving Station and Technician independent.
            let watermarks = settled_watermarks(&gateway).await.unwrap();
            assert_eq!(watermarks.agent_station, None);
            assert_eq!(watermarks.darwin_technician, None);
            let wm = watermarks.commander.expect("commander watermark set");
            assert_eq!(wm.source_commit, COMMIT_1);
            assert_eq!(wm.run_id, 8001);
            assert_eq!(wm.run_attempt, 1);

            // Steady-state tick skips download and never calls mini.
            reconcile_products(
                &gateway,
                &db_path,
                Some(COMMIT_1),
                &inspection,
                &[SigningProduct::Commander],
                fast_timeouts(),
                || async { Ok(true) },
                |_, _| async { panic!("commander steady-state must not re-download") },
            )
            .await
            .expect("commander steady-state");
            assert_eq!(mini_calls.load(Ordering::SeqCst), 1);

            // Rebuilt identical unsigned bytes in a new CI run/attempt/artifact ID replays
            // without touching mini!
            let outer_zip_rebuilt = make_commander_outer_zip("0.9.0", &inner_zip_1);
            let cmd_cand_rebuilt = verified_candidate(
                SigningProduct::Commander,
                COMMIT_1,
                8002,
                2,
                9802,
                &outer_zip_rebuilt,
            );
            let rebuilt_inspection = SigningInspection {
                branch_head: COMMIT_1.into(),
                main_commits: vec![COMMIT_1.into(), OLD_AGENT.into()],
                agent_station: ProductDiscovery::None,
                darwin_technician: ProductDiscovery::None,
                commander: ProductDiscovery::Candidate(cmd_cand_rebuilt),
                orbit_app: ProductDiscovery::None,
                remote_control: ProductDiscovery::None,
                commander_ios: ProductDiscovery::None,
                annotator: ProductDiscovery::None,
                operator: ProductDiscovery::None,
                operator_ios: ProductDiscovery::None,
                vault: ProductDiscovery::None,
                vault_ios: ProductDiscovery::None,
            };
            reconcile_products(
                &gateway,
                &db_path,
                Some(COMMIT_1),
                &rebuilt_inspection,
                &[SigningProduct::Commander],
                fast_timeouts(),
                || async { Ok(true) },
                |_, dir| {
                    let bytes = outer_zip_rebuilt.clone();
                    let dir = dir.to_path_buf();
                    async move { Ok(write_downloaded_zip(&dir, &bytes)) }
                },
            )
            .await
            .expect("commander rebuilt replay");
            assert_eq!(
                mini_calls.load(Ordering::SeqCst),
                1,
                "commander rebuilt same-bytes must replay without re-signing"
            );

            // Simulate lost reply before audit row persisted, then restart Gateway below.
            db::sql("DELETE FROM activities WHERE command = ?1")
                .unwrap()
                .bind(AUDIT_COMMAND)
                .update()
                .await
                .unwrap();

            (cmd_rec.operation_id, cmd_dir.join("signed.zip"))
        })
        .await;
    drop(app1);

    let app2 = crate::app::testing_on(&db_path, &app_key, Arc::clone(&agent));
    app2.scope(async || {
        let gateway = state(&app2).await;
        let mut beat = crate::presence::test_beat(SIGNING_HOST);
        beat.version = "0.1.0".into();
        beat.seal_key = agent.seal_key(SIGNING_HOST);
        beat.runtime_version = Some(COMMIT_1.into());
        beat.sha256 = Some(BINARY_DIGEST_1.into());
        gateway.presence.test_put(beat, Utc::now());

        // 1. Restart replay on lost reply never calls mini.
        let restart_inspection = SigningInspection {
            branch_head: COMMIT_1.into(),
            main_commits: vec![COMMIT_1.into(), OLD_AGENT.into()],
            agent_station: ProductDiscovery::None,
            darwin_technician: ProductDiscovery::None,
            commander: ProductDiscovery::Candidate(cmd_cand_1.clone()),
            orbit_app: ProductDiscovery::None,
            remote_control: ProductDiscovery::None,
            commander_ios: ProductDiscovery::None,
            annotator: ProductDiscovery::None,
            operator: ProductDiscovery::None,
            operator_ios: ProductDiscovery::None,
            vault: ProductDiscovery::None,
            vault_ios: ProductDiscovery::None,
        };
        reconcile_products(
            &gateway,
            &db_path,
            Some(COMMIT_1),
            &restart_inspection,
            &[SigningProduct::Commander],
            fast_timeouts(),
            || async { Ok(true) },
            |_, dir| {
                let bytes = outer_zip_1.clone();
                let dir = dir.to_path_buf();
                async move { Ok(write_downloaded_zip(&dir, &bytes)) }
            },
        )
        .await
        .expect("commander restart replay");
        assert_eq!(mini_calls.load(Ordering::SeqCst), 1);

        // 2. Changed unsigned bytes (different version string) for SAME `(Commander, COMMIT_1)` ->
        //    refused with `operation.idempotency_conflict`, never calls mini, keeps retained bytes.
        let inner_zip_changed = make_commander_inner_zip(
            "0.9.1",
            COMMIT_1,
            Some((CEF_VERSION, CEF_ARCHIVE_SHA256_1, CEF_ARCHIVE_BYTES_1)),
            CommanderBundleOpts::default(),
        );
        let outer_zip_changed = make_commander_outer_zip("0.9.1", &inner_zip_changed);
        let cmd_cand_changed = verified_candidate(
            SigningProduct::Commander,
            COMMIT_1,
            8003,
            1,
            9803,
            &outer_zip_changed,
        );
        let conflict_inspection = SigningInspection {
            branch_head: COMMIT_1.into(),
            main_commits: vec![COMMIT_1.into(), OLD_AGENT.into()],
            agent_station: ProductDiscovery::None,
            darwin_technician: ProductDiscovery::None,
            commander: ProductDiscovery::Candidate(cmd_cand_changed),
            orbit_app: ProductDiscovery::None,
            remote_control: ProductDiscovery::None,
            commander_ios: ProductDiscovery::None,
            annotator: ProductDiscovery::None,
            operator: ProductDiscovery::None,
            operator_ios: ProductDiscovery::None,
            vault: ProductDiscovery::None,
            vault_ios: ProductDiscovery::None,
        };
        reconcile_products(
            &gateway,
            &db_path,
            Some(COMMIT_1),
            &conflict_inspection,
            &[SigningProduct::Commander],
            fast_timeouts(),
            || async { Ok(true) },
            |_, dir| {
                let bytes = outer_zip_changed.clone();
                let dir = dir.to_path_buf();
                async move { Ok(write_downloaded_zip(&dir, &bytes)) }
            },
        )
        .await
        .expect("commander changed-bytes conflict");
        assert_eq!(mini_calls.load(Ordering::SeqCst), 1);
        assert_eq!(fs::read(&cmd_retained_path).unwrap(), SIGNED_COMMANDER_ZIP);

        let rows = activities::list(
            &activities::Filter {
                command: Some(AUDIT_COMMAND),
                ..Default::default()
            },
            20,
        )
        .await
        .unwrap();
        assert!(rows.iter().any(|r| {
            r.properties["product"] == "commander"
                && r.properties["outcome"] == "conflict"
                && r.properties["run_id"] == 8003
                && r.error_code.as_deref() == Some("operation.idempotency_conflict")
        }));

        // 3. Verify `operation_matches_bound_input` ALSO detects a changed `signed_cef_runtime`
        //    on the same `(Commander, COMMIT_1)` operation!
        let op = db::get_operation(cmd_op_id).await.unwrap().unwrap();
        let diff_cef = SignedCefRuntimeBinding::for_pinned(
            Sha256Hex::parse(CEF_ARCHIVE_SHA256_2).unwrap(),
            CEF_ARCHIVE_BYTES_2,
        )
        .unwrap();
        let diff_release = orbit_gateway_core::macos_signing::ApprovedRelease::new_commander(
            APPROVED_REPOSITORY,
            "0.9.0",
            COMMIT_1,
            sha256_hex(&inner_zip_1),
            diff_cef,
            orbit_proto::macos_signing::COMMANDER_FLAT_CEF_HELPERS,
        )
        .unwrap();
        let diff_bound = BoundSigningInput {
            artifact: ApprovedArtifact::App(diff_release),
            input_sha256: sha256_hex(&inner_zip_1),
            input_bytes: inner_zip_1.len() as u64,
            payload_bytes: inner_zip_1.clone(),
        };
        assert!(
            !operation_matches_bound_input(&op, &diff_bound),
            "operation_matches_bound_input must reject a different signed_cef_runtime binding"
        );
    })
    .await;
}

#[laravel::test(app = crate::app::testing)]
async fn commander_missing_or_corrupt_published_cef_runtime_never_downloads_never_calls_mini_and_never_blocks_station_or_technician(
    app: Application,
) {
    record_serving().await;
    let (_dir, db_path) = private_test_db_dir();
    let mini_calls = Arc::new(AtomicUsize::new(0));
    let unsigned_tarball = make_technician_unsigned_zip(COMMIT_1, b"unsigned-orbit-agent-macho");
    let signed_tarball = Arc::new(make_technician_signed_zip(
        COMMIT_1,
        b"signed-orbit-agent-macho",
    ));
    let agent = make_signing_agent(Arc::clone(&mini_calls), Arc::clone(&signed_tarball));

    let mut gateway = (*state(&app).await).clone();
    gateway.bus = Arc::new(
        Bus::new(gateway.nats.clone(), &gateway.subject_prefix).with_agent(Arc::clone(&agent)),
    );
    register_mini_baseline(&gateway).await;

    let station_zip = make_station_outer_zip("0.9.0", COMMIT_1, 8101, 1, UNSIGNED_STATION_ZIP);
    let tech_zip = make_technician_outer_zip(COMMIT_1, &unsigned_tarball);
    let cmd_inner = make_commander_inner_zip(
        "0.9.0",
        COMMIT_1,
        Some((CEF_VERSION, CEF_ARCHIVE_SHA256_1, CEF_ARCHIVE_BYTES_1)),
        CommanderBundleOpts::default(),
    );
    let cmd_outer = make_commander_outer_zip("0.9.0", &cmd_inner);

    let inspection = SigningInspection {
        branch_head: COMMIT_1.into(),
        main_commits: vec![
            COMMIT_1.into(),
            TRUSTED_BASELINE_SIGNER_COMMIT.into(),
            OLD_AGENT.into(),
        ],
        agent_station: ProductDiscovery::Candidate(verified_candidate(
            SigningProduct::AgentStation,
            COMMIT_1,
            8101,
            1,
            9811,
            &station_zip,
        )),
        darwin_technician: ProductDiscovery::Candidate(verified_candidate(
            SigningProduct::DarwinTechnician,
            COMMIT_1,
            8101,
            1,
            9812,
            &tech_zip,
        )),
        commander: ProductDiscovery::Candidate(verified_candidate(
            SigningProduct::Commander,
            COMMIT_1,
            8101,
            1,
            9813,
            &cmd_outer,
        )),
        orbit_app: ProductDiscovery::None,
        remote_control: ProductDiscovery::None,
        commander_ios: ProductDiscovery::None,
        annotator: ProductDiscovery::None,
        operator: ProductDiscovery::None,
        operator_ios: ProductDiscovery::None,
        vault: ProductDiscovery::None,
        vault_ios: ProductDiscovery::None,
    };

    // 1. No published Chromium record yet:
    //    - Station and Technician sign cleanly!
    //    - Commander defers cleanly with ZERO downloads, ZERO mini calls, ZERO keys spent!
    let outcome = reconcile(
        &gateway,
        &db_path,
        Some(TRUSTED_BASELINE_SIGNER_COMMIT),
        &inspection,
        fast_timeouts(),
        || async { Ok(true) },
        |cand, dir| {
            assert_ne!(
                cand.product,
                SigningProduct::Commander,
                "Commander must NOT download when published Chromium runtime is absent"
            );
            let bytes = match cand.product {
                SigningProduct::AgentStation => station_zip.clone(),
                SigningProduct::DarwinTechnician => tech_zip.clone(),
                SigningProduct::Commander
                | SigningProduct::OrbitApp
                | SigningProduct::RemoteControl
                | SigningProduct::CommanderIos
                | SigningProduct::Annotator
                | SigningProduct::Operator
                | SigningProduct::OperatorIos
                | SigningProduct::Vault
                | SigningProduct::VaultIos => unreachable!(),
            };
            let dir = dir.to_path_buf();
            async move { Ok(write_downloaded_zip(&dir, &bytes)) }
        },
    )
    .await
    .expect("reconcile with missing CEF runtime");
    assert_eq!(outcome, ReconcileOutcome::RecheckFleet);
    assert_eq!(
        mini_calls.load(Ordering::SeqCst),
        2,
        "Station and Technician both signed cleanly while Commander deferred"
    );

    let hub = hub_caller(&gateway).await.unwrap();
    let cmd_key = idempotency_key(SigningProduct::Commander, COMMIT_1);
    assert!(
        idb::find(&hub.idempotency_scope, action::MACOS_APP_SIGN, &cmd_key)
            .await
            .unwrap()
            .is_none(),
        "Commander must NOT spend its idempotency key when CEF runtime is absent"
    );
    let wms = settled_watermarks(&gateway).await.unwrap();
    assert!(wms.agent_station.is_some());
    assert!(wms.darwin_technician.is_some());
    assert_eq!(wms.commander, None);

    // 2. Corrupt/tampered Chromium records fail closed on Commander without downloading or calling mini:
    //    (a) Wrong team_id in ChromiumSignReceipt
    //    (b) Non-retained Chromium Operation (`retained: false`)
    //    (c) Mismatched `signed_sha256` between private metadata and Chromium Operation receipt
    //    (d) Wrong `upstream_sha256` in ChromiumSignReceipt
    let corrupt_cases = [
        SeedCefOpts {
            receipt_team_id: "BADTEAM999",
            ..SeedCefOpts::valid(CEF_ARCHIVE_SHA256_1, CEF_ARCHIVE_BYTES_1)
        },
        SeedCefOpts {
            retained: false,
            slot_attempt: 1,
            ..SeedCefOpts::valid(CEF_ARCHIVE_SHA256_1, CEF_ARCHIVE_BYTES_1)
        },
        SeedCefOpts {
            meta_sha256_override: Some(CEF_ARCHIVE_SHA256_2),
            slot_attempt: 2,
            ..SeedCefOpts::valid(CEF_ARCHIVE_SHA256_1, CEF_ARCHIVE_BYTES_1)
        },
        SeedCefOpts {
            receipt_upstream_sha256: CEF_ARCHIVE_SHA256_2,
            slot_attempt: 3,
            ..SeedCefOpts::valid(CEF_ARCHIVE_SHA256_1, CEF_ARCHIVE_BYTES_1)
        },
    ];
    for (idx, opts) in corrupt_cases.into_iter().enumerate() {
        // Clear prior activities so each corrupt case records fresh evidence cleanly.
        db::sql("DELETE FROM activities WHERE command IN (?1, ?2)")
            .unwrap()
            .bind(AUDIT_COMMAND)
            .bind(chromium::AUDIT_COMMAND)
            .update()
            .await
            .unwrap();
        seed_published_cef_runtime(&gateway, &db_path, opts).await;

        let cmd_only = SigningInspection {
            branch_head: COMMIT_1.into(),
            main_commits: vec![COMMIT_1.into()],
            agent_station: ProductDiscovery::None,
            darwin_technician: ProductDiscovery::None,
            commander: inspection.commander.clone(),
            orbit_app: ProductDiscovery::None,
            remote_control: ProductDiscovery::None,
            commander_ios: ProductDiscovery::None,
            annotator: ProductDiscovery::None,
            operator: ProductDiscovery::None,
            operator_ios: ProductDiscovery::None,
            vault: ProductDiscovery::None,
            vault_ios: ProductDiscovery::None,
        };
        let res = reconcile_products(
            &gateway,
            &db_path,
            Some(COMMIT_1),
            &cmd_only,
            &[SigningProduct::Commander],
            fast_timeouts(),
            || async { Ok(true) },
            |_, _| async {
                panic!("corrupt Chromium runtime case {idx} must fail closed before downloading")
            },
        )
        .await
        .expect("corrupt CEF runtime reconcile");
        assert_eq!(res, ReconcileOutcome::Idle);
        assert_eq!(
            mini_calls.load(Ordering::SeqCst),
            2,
            "corrupt Chromium runtime case {idx} must never call mini"
        );
        let rows = activities::list(
            &activities::Filter {
                command: Some(AUDIT_COMMAND),
                ..Default::default()
            },
            10,
        )
        .await
        .unwrap();
        assert!(
            rows.iter()
                .any(|r| r.properties["product"] == "commander"
                    && r.properties["outcome"] == "failed"),
            "corrupt Chromium runtime case {idx} must record truthful failed audit: {rows:?}"
        );
    }
}

#[test]
fn commander_rejects_unpinned_bootstrap_mismatched_cef_pin_non_identical_helpers_extra_binary_and_existing_signature()
 {
    let dir = tempfile::tempdir().unwrap();
    let expected_cef = SignedCefRuntimeBinding::for_pinned(
        Sha256Hex::parse(CEF_ARCHIVE_SHA256_1).unwrap(),
        CEF_ARCHIVE_BYTES_1,
    )
    .unwrap();

    // 1. Valid pinned Commander bundle binds cleanly with exact SignedCefRuntimeBinding!
    let valid_inner = make_commander_inner_zip(
        "0.9.0",
        COMMIT_1,
        Some((CEF_VERSION, CEF_ARCHIVE_SHA256_1, CEF_ARCHIVE_BYTES_1)),
        CommanderBundleOpts::default(),
    );
    let valid_outer = make_commander_outer_zip("0.9.0", &valid_inner);
    let valid_cand = verified_candidate(
        SigningProduct::Commander,
        COMMIT_1,
        8201,
        1,
        9821,
        &valid_outer,
    );
    let valid_file = write_downloaded_zip(dir.path(), &valid_outer);
    let bound =
        extract_and_bind_artifact_zip(&valid_cand, valid_file.file.path(), Some(&expected_cef))
            .expect("valid pinned Commander must bind cleanly");
    assert_eq!(bound.artifact.signed_cef_runtime(), Some(&expected_cef));
    let ApprovedArtifact::App(legacy_release) = &bound.artifact else {
        panic!("Commander binds an app release");
    };
    assert_eq!(legacy_release.helpers(), COMMANDER_FLAT_CEF_HELPERS);

    // 1b. The nested `Commander CEF Host.app` layout binds with its exact helper layout.
    let nested_inner = make_commander_inner_zip(
        "0.9.0",
        COMMIT_1,
        Some((CEF_VERSION, CEF_ARCHIVE_SHA256_1, CEF_ARCHIVE_BYTES_1)),
        CommanderBundleOpts {
            nested_cef_host: true,
            ..Default::default()
        },
    );
    let nested_outer = make_commander_outer_zip("0.9.0", &nested_inner);
    let nested_cand = verified_candidate(
        SigningProduct::Commander,
        COMMIT_1,
        8203,
        1,
        9823,
        &nested_outer,
    );
    let nested_file = write_downloaded_zip(dir.path(), &nested_outer);
    let nested_bound =
        extract_and_bind_artifact_zip(&nested_cand, nested_file.file.path(), Some(&expected_cef))
            .expect("valid nested CEF host Commander must bind cleanly");
    let ApprovedArtifact::App(nested_release) = &nested_bound.artifact else {
        panic!("Commander binds an app release");
    };
    assert_eq!(nested_release.helpers(), COMMANDER_NESTED_CEF_HOST_HELPERS);
    assert_eq!(nested_release.signed_cef_runtime(), Some(&expected_cef));

    // 1c. Both layouts also bind with the optional non-empty outer `conn-panel-service`, each to
    // its own exact layout carried into the release (and so the signing order and receipt).
    for (nested_cef_host, expected_layout, run_id) in [
        (false, COMMANDER_FLAT_CEF_WITH_PANEL_SERVICE_HELPERS, 8204),
        (
            true,
            COMMANDER_NESTED_CEF_HOST_WITH_PANEL_SERVICE_HELPERS,
            8205,
        ),
    ] {
        let inner = make_commander_inner_zip(
            "0.9.0",
            COMMIT_1,
            Some((CEF_VERSION, CEF_ARCHIVE_SHA256_1, CEF_ARCHIVE_BYTES_1)),
            CommanderBundleOpts {
                nested_cef_host,
                panel_service: true,
                ..Default::default()
            },
        );
        let outer = make_commander_outer_zip("0.9.0", &inner);
        let cand = verified_candidate(
            SigningProduct::Commander,
            COMMIT_1,
            run_id,
            1,
            run_id + 1620,
            &outer,
        );
        let file = write_downloaded_zip(dir.path(), &outer);
        let bound = extract_and_bind_artifact_zip(&cand, file.file.path(), Some(&expected_cef))
            .expect("Commander with optional conn-panel-service must bind cleanly");
        let ApprovedArtifact::App(release) = &bound.artifact else {
            panic!("Commander binds an app release");
        };
        assert_eq!(release.helpers(), expected_layout);
        assert_eq!(release.signed_cef_runtime(), Some(&expected_cef));
        assert_eq!(
            verify_commander_unsigned_zip(&inner, "0.9.0", COMMIT_1, &expected_cef)
                .expect("direct ZIP validation")
                .1,
            expected_layout
        );
    }

    // 1d. An empty `conn-panel-service` fails its bounded non-empty read in either layout.
    for nested_cef_host in [false, true] {
        let inner = make_commander_inner_zip(
            "0.9.0",
            COMMIT_1,
            Some((CEF_VERSION, CEF_ARCHIVE_SHA256_1, CEF_ARCHIVE_BYTES_1)),
            CommanderBundleOpts {
                nested_cef_host,
                panel_service: true,
                empty_panel_service: true,
                ..Default::default()
            },
        );
        let err = verify_commander_unsigned_zip(&inner, "0.9.0", COMMIT_1, &expected_cef)
            .expect_err("empty conn-panel-service must be refused");
        assert!(
            matches!(&err, SignError::ArchiveInvalid(msg) if msg.contains("conn-panel-service")),
            "nested={nested_cef_host}: {err:?}"
        );
    }

    // 2. Calling without `expected_cef` (`None`) fails closed.
    assert!(matches!(
        extract_and_bind_artifact_zip(&valid_cand, valid_file.file.path(), None),
        Err(SignError::PolicyViolation(_))
    ));

    // 3. Negative bundle cases that MUST fail closed with PolicyViolation:
    let bad_bundles: Vec<(&str, Vec<u8>)> = vec![
        (
            "unpinned-bootstrap (missing OrbitCef* keys)",
            make_commander_inner_zip("0.9.0", COMMIT_1, None, CommanderBundleOpts::default()),
        ),
        (
            "partial OrbitCef* keys (missing OrbitCefArchiveBytes)",
            make_commander_inner_zip(
                "0.9.0",
                COMMIT_1,
                Some((CEF_VERSION, CEF_ARCHIVE_SHA256_1, CEF_ARCHIVE_BYTES_1)),
                CommanderBundleOpts {
                    omit_cef_bytes_key: true,
                    ..Default::default()
                },
            ),
        ),
        (
            "mismatched OrbitCefVersion",
            make_commander_inner_zip(
                "0.9.0",
                COMMIT_1,
                Some((
                    "999.0.0+g0000000+chromium-999.0.0.0",
                    CEF_ARCHIVE_SHA256_1,
                    CEF_ARCHIVE_BYTES_1,
                )),
                CommanderBundleOpts::default(),
            ),
        ),
        (
            "mismatched OrbitCefArchiveSha256",
            make_commander_inner_zip(
                "0.9.0",
                COMMIT_1,
                Some((CEF_VERSION, CEF_ARCHIVE_SHA256_2, CEF_ARCHIVE_BYTES_1)),
                CommanderBundleOpts::default(),
            ),
        ),
        (
            "mismatched OrbitCefArchiveBytes",
            make_commander_inner_zip(
                "0.9.0",
                COMMIT_1,
                Some((CEF_VERSION, CEF_ARCHIVE_SHA256_1, CEF_ARCHIVE_BYTES_2)),
                CommanderBundleOpts::default(),
            ),
        ),
        (
            "non-identical conn-cef-helper and conn-cef-renderer",
            make_commander_inner_zip(
                "0.9.0",
                COMMIT_1,
                Some((CEF_VERSION, CEF_ARCHIVE_SHA256_1, CEF_ARCHIVE_BYTES_1)),
                CommanderBundleOpts {
                    different_cef_renderer: true,
                    ..Default::default()
                },
            ),
        ),
        (
            "unexpected extra binary under Contents/MacOS/",
            make_commander_inner_zip(
                "0.9.0",
                COMMIT_1,
                Some((CEF_VERSION, CEF_ARCHIVE_SHA256_1, CEF_ARCHIVE_BYTES_1)),
                CommanderBundleOpts {
                    extra_macos_binary: true,
                    ..Default::default()
                },
            ),
        ),
        (
            "mixed flat CEF helpers and nested Commander CEF Host.app",
            make_commander_inner_zip(
                "0.9.0",
                COMMIT_1,
                Some((CEF_VERSION, CEF_ARCHIVE_SHA256_1, CEF_ARCHIVE_BYTES_1)),
                CommanderBundleOpts {
                    nested_cef_host: true,
                    mixed_flat_cef_helpers: true,
                    ..Default::default()
                },
            ),
        ),
        (
            "nested CEF host missing conn-cef-host",
            make_commander_inner_zip(
                "0.9.0",
                COMMIT_1,
                Some((CEF_VERSION, CEF_ARCHIVE_SHA256_1, CEF_ARCHIVE_BYTES_1)),
                CommanderBundleOpts {
                    nested_cef_host: true,
                    omit_cef_host_executable: true,
                    ..Default::default()
                },
            ),
        ),
        (
            "nested CEF host with an unexpected executable",
            make_commander_inner_zip(
                "0.9.0",
                COMMIT_1,
                Some((CEF_VERSION, CEF_ARCHIVE_SHA256_1, CEF_ARCHIVE_BYTES_1)),
                CommanderBundleOpts {
                    nested_cef_host: true,
                    extra_cef_host_binary: true,
                    ..Default::default()
                },
            ),
        ),
        (
            "nested CEF host with non-identical conn-cef-helper and conn-cef-renderer",
            make_commander_inner_zip(
                "0.9.0",
                COMMIT_1,
                Some((CEF_VERSION, CEF_ARCHIVE_SHA256_1, CEF_ARCHIVE_BYTES_1)),
                CommanderBundleOpts {
                    nested_cef_host: true,
                    different_cef_renderer: true,
                    ..Default::default()
                },
            ),
        ),
        (
            "nested CEF host with wrong CFBundleIdentifier",
            make_commander_inner_zip(
                "0.9.0",
                COMMIT_1,
                Some((CEF_VERSION, CEF_ARCHIVE_SHA256_1, CEF_ARCHIVE_BYTES_1)),
                CommanderBundleOpts {
                    nested_cef_host: true,
                    cef_host_identifier_override: Some("com.nckrtl.conn"),
                    ..Default::default()
                },
            ),
        ),
        (
            "nested CEF host with an extra flat binary under Contents/MacOS/",
            make_commander_inner_zip(
                "0.9.0",
                COMMIT_1,
                Some((CEF_VERSION, CEF_ARCHIVE_SHA256_1, CEF_ARCHIVE_BYTES_1)),
                CommanderBundleOpts {
                    nested_cef_host: true,
                    extra_macos_binary: true,
                    ..Default::default()
                },
            ),
        ),
        (
            "conn-panel-service misplaced inside nested Commander CEF Host.app",
            make_commander_inner_zip(
                "0.9.0",
                COMMIT_1,
                Some((CEF_VERSION, CEF_ARCHIVE_SHA256_1, CEF_ARCHIVE_BYTES_1)),
                CommanderBundleOpts {
                    nested_cef_host: true,
                    panel_service_in_cef_host: true,
                    ..Default::default()
                },
            ),
        ),
        (
            "conn-panel-service in both outer and nested Commander CEF Host.app",
            make_commander_inner_zip(
                "0.9.0",
                COMMIT_1,
                Some((CEF_VERSION, CEF_ARCHIVE_SHA256_1, CEF_ARCHIVE_BYTES_1)),
                CommanderBundleOpts {
                    nested_cef_host: true,
                    panel_service: true,
                    panel_service_in_cef_host: true,
                    ..Default::default()
                },
            ),
        ),
        (
            "conn-panel-service shipped as a directory",
            make_commander_inner_zip(
                "0.9.0",
                COMMIT_1,
                Some((CEF_VERSION, CEF_ARCHIVE_SHA256_1, CEF_ARCHIVE_BYTES_1)),
                CommanderBundleOpts {
                    panel_service_directory: true,
                    ..Default::default()
                },
            ),
        ),
        (
            "mixed flat and nested CEF layouts with conn-panel-service",
            make_commander_inner_zip(
                "0.9.0",
                COMMIT_1,
                Some((CEF_VERSION, CEF_ARCHIVE_SHA256_1, CEF_ARCHIVE_BYTES_1)),
                CommanderBundleOpts {
                    nested_cef_host: true,
                    mixed_flat_cef_helpers: true,
                    panel_service: true,
                    ..Default::default()
                },
            ),
        ),
        (
            "flat layout with conn-panel-service and an unexpected extra binary",
            make_commander_inner_zip(
                "0.9.0",
                COMMIT_1,
                Some((CEF_VERSION, CEF_ARCHIVE_SHA256_1, CEF_ARCHIVE_BYTES_1)),
                CommanderBundleOpts {
                    panel_service: true,
                    extra_macos_binary: true,
                    ..Default::default()
                },
            ),
        ),
        (
            "nested layout with conn-panel-service and an unexpected extra binary",
            make_commander_inner_zip(
                "0.9.0",
                COMMIT_1,
                Some((CEF_VERSION, CEF_ARCHIVE_SHA256_1, CEF_ARCHIVE_BYTES_1)),
                CommanderBundleOpts {
                    nested_cef_host: true,
                    panel_service: true,
                    extra_macos_binary: true,
                    ..Default::default()
                },
            ),
        ),
        (
            "nested layout with conn-panel-service and an unexpected nested host executable",
            make_commander_inner_zip(
                "0.9.0",
                COMMIT_1,
                Some((CEF_VERSION, CEF_ARCHIVE_SHA256_1, CEF_ARCHIVE_BYTES_1)),
                CommanderBundleOpts {
                    nested_cef_host: true,
                    panel_service: true,
                    extra_cef_host_binary: true,
                    ..Default::default()
                },
            ),
        ),
        (
            "unexpected nested app under Contents/Helpers/",
            make_commander_inner_zip(
                "0.9.0",
                COMMIT_1,
                Some((CEF_VERSION, CEF_ARCHIVE_SHA256_1, CEF_ARCHIVE_BYTES_1)),
                CommanderBundleOpts {
                    extra_helpers_bundle: true,
                    ..Default::default()
                },
            ),
        ),
        (
            "pre-existing _CodeSignature",
            make_commander_inner_zip(
                "0.9.0",
                COMMIT_1,
                Some((CEF_VERSION, CEF_ARCHIVE_SHA256_1, CEF_ARCHIVE_BYTES_1)),
                CommanderBundleOpts {
                    include_code_signature: true,
                    ..Default::default()
                },
            ),
        ),
    ];

    for (label, inner) in bad_bundles {
        let outer = make_commander_outer_zip("0.9.0", &inner);
        let cand = verified_candidate(SigningProduct::Commander, COMMIT_1, 8202, 1, 9822, &outer);
        let file = write_downloaded_zip(dir.path(), &outer);
        let res = extract_and_bind_artifact_zip(&cand, file.file.path(), Some(&expected_cef));
        assert!(
            matches!(res, Err(SignError::PolicyViolation(_))),
            "expected PolicyViolation for {label}, got {res:?}"
        );
    }
}

#[laravel::test(app = crate::app::testing)]
async fn commander_fleet_readiness_and_independent_recovery_preserve_key_until_mini_ready_and_recover_session_unavailable(
    app: Application,
) {
    record_serving().await;
    let (_dir, db_path) = private_test_db_dir();
    let mini_calls = Arc::new(AtomicUsize::new(0));
    let calls_cb = Arc::clone(&mini_calls);
    let slot: Arc<Mutex<Option<Arc<Agent>>>> = Arc::new(Mutex::new(None));
    let slot_cb = Arc::clone(&slot);

    // Agent signs Station normally, fails Commander attempt 1 with `session_unavailable`,
    // then signs Commander attempt 2 (`:r1`) cleanly!
    let agent = Agent::new_with_node(move |node, kind, params| {
        assert_eq!(node, SIGNING_HOST);
        assert_eq!(kind, action::MACOS_APP_SIGN);
        let call_num = calls_cb.fetch_add(1, Ordering::SeqCst);
        let order: SignOrder = serde_json::from_value(params.clone()).expect("valid SignOrder");
        order.validate().expect("order validates");
        let SignOrder::App(app_order) = order else {
            panic!("expected AppSignOrder");
        };
        if app_order.bundle == ApprovedBundle::ConnGpui && call_num == 1 {
            return Err(orbit_proto::ActionError::coded(
                error_code::SESSION_UNAVAILABLE,
                "primary_user console logged out on mini",
            ));
        }
        let signed_bytes = match app_order.bundle {
            ApprovedBundle::Station => SIGNED_STATION_ZIP,
            ApprovedBundle::ConnGpui => SIGNED_COMMANDER_ZIP,
            ApprovedBundle::OrbitAgent => {
                unreachable!("OrbitAgent bundle signing is not triggered by Hub tests yet")
            }
            ApprovedBundle::Orbit
            | ApprovedBundle::Annotator
            | ApprovedBundle::Operator
            | ApprovedBundle::Vault => SIGNED_ORBIT_ZIP,
            ApprovedBundle::RemoteControl => SIGNED_REMOTE_CONTROL_ZIP,
        };
        let agent = slot_cb
            .lock()
            .expect("agent slot")
            .clone()
            .expect("agent installed");
        let out_bucket = object::out_bucket("orbit", node);
        agent.put_object(
            &out_bucket,
            app_order.output_object.as_str(),
            signed_bytes.to_vec(),
        );
        let receipt = AppSignReceipt {
            bundle: app_order.bundle,
            bundle_id: app_order.expected_bundle_id,
            team_id: TRUSTED_TEAM_ID.into(),
            signed_helpers: app_order.helpers,
            signed_cef_runtime: app_order.signed_cef_runtime,
            sha256: sha256_hex(signed_bytes),
            bytes: signed_bytes.len() as u64,
            output: OutputObjectRef {
                bucket: out_bucket,
                object: app_order.output_object,
            },
        };
        Ok(serde_json::to_value(receipt).expect("serialize app receipt"))
    });
    *slot.lock().expect("agent slot") = Some(Arc::clone(&agent));

    let mut gateway = (*state(&app).await).clone();
    gateway.bus = Arc::new(
        Bus::new(gateway.nats.clone(), &gateway.subject_prefix).with_agent(Arc::clone(&agent)),
    );
    // Mini online reporting only `version = "0.1.0"` and `runtime_version = None` (old agent!).
    register_mini(
        &gateway,
        true,
        None,
        None,
        Some(OLD_AGENT),
        Some(BINARY_DIGEST_1),
    )
    .await;
    seed_published_cef_runtime(
        &gateway,
        &db_path,
        SeedCefOpts::valid(CEF_ARCHIVE_SHA256_1, CEF_ARCHIVE_BYTES_1),
    )
    .await;

    let station_zip = make_station_outer_zip("0.9.1", COMMIT_2, 8301, 1, UNSIGNED_STATION_ZIP);
    let cmd_inner = make_commander_inner_zip(
        "0.9.1",
        COMMIT_2,
        Some((CEF_VERSION, CEF_ARCHIVE_SHA256_1, CEF_ARCHIVE_BYTES_1)),
        CommanderBundleOpts::default(),
    );
    let cmd_outer = make_commander_outer_zip("0.9.1", &cmd_inner);
    let inspection = SigningInspection {
        branch_head: COMMIT_3.into(),
        main_commits: vec![
            COMMIT_3.into(),
            COMMIT_2.into(),
            COMMIT_1.into(),
            OLD_AGENT.into(),
        ],
        agent_station: ProductDiscovery::Candidate(verified_candidate(
            SigningProduct::AgentStation,
            COMMIT_2,
            8301,
            1,
            9831,
            &station_zip,
        )),
        darwin_technician: ProductDiscovery::None,
        commander: ProductDiscovery::Candidate(verified_candidate(
            SigningProduct::Commander,
            COMMIT_2,
            8301,
            1,
            9832,
            &cmd_outer,
        )),
        orbit_app: ProductDiscovery::None,
        remote_control: ProductDiscovery::None,
        commander_ios: ProductDiscovery::None,
        annotator: ProductDiscovery::None,
        operator: ProductDiscovery::None,
        operator_ios: ProductDiscovery::None,
        vault: ProductDiscovery::None,
        vault_ios: ProductDiscovery::None,
    };

    const ZERO_SCHEDULE: &[Duration] = &[Duration::from_secs(0)];
    let policy = RecoveryPolicy {
        max_recovery_attempts: 3,
        schedule: ZERO_SCHEDULE,
        cap: Duration::from_secs(0),
    };

    // 1. Old mini (`version = "0.1.0"`, `runtime_version = None`):
    //    - BOTH Station and Commander defer (`WaitForMiniPresence`), zero downloads, zero keys spent!
    let outcome = reconcile_with_policy(
        &gateway,
        &db_path,
        Some(COMMIT_2),
        &inspection,
        fast_timeouts(),
        policy,
        || async { Ok(true) },
        |cand, _| {
            let product = cand.product;
            async move { panic!("{product:?} must not download while mini runs old agent") }
        },
    )
    .await
    .unwrap();
    assert!(
        matches!(outcome, ReconcileOutcome::WaitForMiniPresence(_)),
        "expected WaitForMiniPresence while mini runs old agent, got {outcome:?}"
    );
    assert_eq!(mini_calls.load(Ordering::SeqCst), 0);

    let hub = hub_caller(&gateway).await.unwrap();
    let station_key = idempotency_key(SigningProduct::AgentStation, COMMIT_2);
    assert!(
        idb::find(&hub.idempotency_scope, action::MACOS_APP_SIGN, &station_key)
            .await
            .unwrap()
            .is_none(),
        "Station primary key must NOT be spent while mini is unready"
    );
    let cmd_key = idempotency_key(SigningProduct::Commander, COMMIT_2);
    assert!(
        idb::find(&hub.idempotency_scope, action::MACOS_APP_SIGN, &cmd_key)
            .await
            .unwrap()
            .is_none(),
        "Commander primary key must NOT be spent while mini is unready"
    );

    // 2. Update mini to safe descendant `COMMIT_3` with confirmed digest `BINARY_DIGEST_2`.
    let tool = tools::find(SIGNING_HOST, tools::AGENT_MANAGER, tools::AGENT_PACKAGE)
        .await
        .unwrap()
        .unwrap();
    let release = tools::Release {
        url: format!(
            "https://gateway.orbit/api/v1/gateway/agent-assets/{COMMIT_3}/download?platform=darwin-arm64"
        ),
        sha256: "b".repeat(64),
        source: "orbit-agent".into(),
        unit: None,
        manifest: None,
    };
    tools::set_intent(
        tool.id,
        Some(COMMIT_3),
        None,
        Some(&release),
        "installed",
        Utc::now(),
    )
    .await
    .unwrap();
    tools::set_installed(tool.id, Some(COMMIT_3), Some(BINARY_DIGEST_2), Utc::now())
        .await
        .unwrap();
    let mut beat = crate::presence::test_beat(SIGNING_HOST);
    beat.version = "0.1.0".into();
    beat.seal_key = agent.seal_key(SIGNING_HOST);
    beat.runtime_version = Some(COMMIT_3.into());
    beat.sha256 = Some(BINARY_DIGEST_2.into());
    gateway.presence.test_put(beat, Utc::now());

    // 3. Now mini descends from `COMMIT_2`: Station signs cleanly (`call_num == 0`) and first
    //    Commander attempt hits `session_unavailable` (`call_num == 1`) -> RetryAfter!
    let outcome_1 = reconcile_with_policy(
        &gateway,
        &db_path,
        Some(COMMIT_2),
        &inspection,
        fast_timeouts(),
        policy,
        || async { Ok(true) },
        |cand, dir| {
            let bytes = match cand.product {
                SigningProduct::AgentStation => station_zip.clone(),
                SigningProduct::Commander => cmd_outer.clone(),
                other => panic!("unexpected product download {other:?}"),
            };
            let dir = dir.to_path_buf();
            async move { Ok(write_downloaded_zip(&dir, &bytes)) }
        },
    )
    .await
    .unwrap();
    assert!(matches!(outcome_1, ReconcileOutcome::RetryAfter { .. }));
    assert_eq!(mini_calls.load(Ordering::SeqCst), 2);

    // 4. Recovery slot `:r1` signs Commander cleanly and advances Commander watermark!
    let outcome_2 = reconcile_with_policy(
        &gateway,
        &db_path,
        Some(COMMIT_2),
        &inspection,
        fast_timeouts(),
        policy,
        || async { Ok(true) },
        |cand, dir| {
            assert_eq!(cand.product, SigningProduct::Commander);
            let bytes = cmd_outer.clone();
            let dir = dir.to_path_buf();
            async move { Ok(write_downloaded_zip(&dir, &bytes)) }
        },
    )
    .await
    .unwrap();
    assert_eq!(outcome_2, ReconcileOutcome::Idle);
    assert_eq!(mini_calls.load(Ordering::SeqCst), 3);

    let r1_key = slot_idempotency_key(SigningProduct::Commander, COMMIT_2, 1);
    assert!(
        idb::find(&hub.idempotency_scope, action::MACOS_APP_SIGN, &r1_key)
            .await
            .unwrap()
            .is_some(),
        "Commander recovery slot :r1 must be stored after succeeding"
    );
    let wms = settled_watermarks(&gateway).await.unwrap();
    assert_eq!(wms.agent_station.unwrap().source_commit, COMMIT_2);
    assert_eq!(wms.darwin_technician, None);
    assert_eq!(wms.commander.unwrap().source_commit, COMMIT_2);
}

#[laravel::test(app = crate::app::testing)]
async fn commander_fleet_readiness_is_independent_of_app_commit_for_newer_gpui_and_older_proof_inputs(
    app: Application,
) {
    // The test thread's runtime holds its future on the 2 MiB test stack; this one's state machine outgrows it
    // inside laravel-rust 0.4.0's application scope, so it runs from the heap.
    Box::pin(commander_fleet_readiness_app_commit_cases(app)).await;
}

async fn commander_fleet_readiness_app_commit_cases(app: Application) {
    const PROOF_OLD: &str = "0000000000000000000000000000000000000001";
    const AGENT_PRE_ACTIVATION: &str = "1111111111111111111111111111111111111112";
    const AGENT_COMPATIBLE: &str = "2222222222222222222222222222222222222223";
    const GPUI_ONLY_NEW: &str = "3333333333333333333333333333333333333334";

    record_serving().await;
    let (_dir, db_path) = private_test_db_dir();
    let mini_calls = Arc::new(AtomicUsize::new(0));
    let signed_tarball = Arc::new(make_ustar_tarball(
        "orbit-agent",
        0o755,
        b"signed-orbit-agent-macho",
        false,
        false,
    ));
    let agent = make_signing_agent(Arc::clone(&mini_calls), Arc::clone(&signed_tarball));

    let mut gateway = (*state(&app).await).clone();
    gateway.bus = Arc::new(
        Bus::new(gateway.nats.clone(), &gateway.subject_prefix).with_agent(Arc::clone(&agent)),
    );
    seed_published_cef_runtime(
        &gateway,
        &db_path,
        SeedCefOpts::valid(CEF_ARCHIVE_SHA256_1, CEF_ARCHIVE_BYTES_1),
    )
    .await;

    // 1. Direction A — GPUI-only Commander commit AHEAD of the compatible deployed agent:
    //    `mini` is converged on `AGENT_COMPATIBLE`, which is NOT even inside `main_commits`
    //    (simulating >300 GPUI-only commits since the last agent release). Commander MUST sign
    //    immediately without stalling or waiting for an unrelated future agent release!
    register_mini(
        &gateway,
        true,
        Some(AGENT_COMPATIBLE),
        Some(BINARY_DIGEST_1),
        Some(AGENT_COMPATIBLE),
        Some(BINARY_DIGEST_1),
    )
    .await;

    let gpui_new_inner = make_commander_inner_zip(
        "0.9.5",
        GPUI_ONLY_NEW,
        Some((CEF_VERSION, CEF_ARCHIVE_SHA256_1, CEF_ARCHIVE_BYTES_1)),
        CommanderBundleOpts::default(),
    );
    let gpui_new_outer = make_commander_outer_zip("0.9.5", &gpui_new_inner);
    let gpui_new_insp = SigningInspection {
        branch_head: GPUI_ONLY_NEW.into(),
        // Deliberately omit `AGENT_COMPATIBLE` from `main_commits` to prove equality with the
        // fleet-selected `target_agent_sha` works even after >300 GPUI-only commits.
        main_commits: vec![GPUI_ONLY_NEW.into()],
        agent_station: ProductDiscovery::None,
        darwin_technician: ProductDiscovery::None,
        commander: ProductDiscovery::Candidate(verified_candidate(
            SigningProduct::Commander,
            GPUI_ONLY_NEW,
            8401,
            1,
            9841,
            &gpui_new_outer,
        )),
        orbit_app: ProductDiscovery::None,
        remote_control: ProductDiscovery::None,
        commander_ios: ProductDiscovery::None,
        annotator: ProductDiscovery::None,
        operator: ProductDiscovery::None,
        operator_ios: ProductDiscovery::None,
        vault: ProductDiscovery::None,
        vault_ios: ProductDiscovery::None,
    };

    let outcome = reconcile_products(
        &gateway,
        &db_path,
        Some(AGENT_COMPATIBLE),
        &gpui_new_insp,
        &[SigningProduct::Commander],
        fast_timeouts(),
        || async { Ok(true) },
        |cand, dir| {
            assert_eq!(cand.product, SigningProduct::Commander);
            let bytes = gpui_new_outer.clone();
            let dir = dir.to_path_buf();
            async move { Ok(write_downloaded_zip(&dir, &bytes)) }
        },
    )
    .await
    .unwrap();
    assert_eq!(
        outcome,
        ReconcileOutcome::Idle,
        "GPUI-only build ahead of compatible deployed agent must sign without stalling"
    );
    assert_eq!(mini_calls.load(Ordering::SeqCst), 1);

    // 2. Direction B — Older first proof input `PROOF_OLD` predating worker rollout
    //    (`PROOF_OLD < AGENT_PRE_ACTIVATION < AGENT_COMPATIBLE`):
    //    MUST NOT dispatch to pre-activation `mini`, missing `target_agent_sha`, unconverged Tool,
    //    digest mismatch, or offline/missing heartbeat; MUST sign cleanly once converged on
    //    `AGENT_COMPATIBLE`!
    let proof_old_inner = make_commander_inner_zip(
        "0.9.0",
        PROOF_OLD,
        Some((CEF_VERSION, CEF_ARCHIVE_SHA256_1, CEF_ARCHIVE_BYTES_1)),
        CommanderBundleOpts::default(),
    );
    let proof_old_outer = make_commander_outer_zip("0.9.0", &proof_old_inner);
    let proof_old_insp = SigningInspection {
        branch_head: GPUI_ONLY_NEW.into(),
        main_commits: vec![
            GPUI_ONLY_NEW.into(),
            AGENT_COMPATIBLE.into(),
            AGENT_PRE_ACTIVATION.into(),
            PROOF_OLD.into(),
        ],
        agent_station: ProductDiscovery::None,
        darwin_technician: ProductDiscovery::None,
        commander: ProductDiscovery::Candidate(verified_candidate(
            SigningProduct::Commander,
            PROOF_OLD,
            8402,
            1,
            9842,
            &proof_old_outer,
        )),
        orbit_app: ProductDiscovery::None,
        remote_control: ProductDiscovery::None,
        commander_ios: ProductDiscovery::None,
        annotator: ProductDiscovery::None,
        operator: ProductDiscovery::None,
        operator_ios: ProductDiscovery::None,
        vault: ProductDiscovery::None,
        vault_ios: ProductDiscovery::None,
    };
    let hub = hub_caller(&gateway).await.unwrap();
    let proof_old_key = idempotency_key(SigningProduct::Commander, PROOF_OLD);

    // 2a. Pre-activation `mini` converged on `AGENT_PRE_ACTIVATION` (even though `AGENT_PRE_ACTIVATION`
    //     is a descendant of `PROOF_OLD`!), while Hub fleet rollout selected `AGENT_COMPATIBLE`:
    let tool = tools::find(SIGNING_HOST, tools::AGENT_MANAGER, tools::AGENT_PACKAGE)
        .await
        .unwrap()
        .unwrap();
    let pre_release = tools::Release {
        url: format!(
            "https://gateway.orbit/api/v1/gateway/agent-assets/{AGENT_PRE_ACTIVATION}/download?platform=darwin-arm64"
        ),
        sha256: "c".repeat(64),
        source: "orbit-agent".into(),
        unit: None,
        manifest: None,
    };
    tools::set_intent(
        tool.id,
        Some(AGENT_PRE_ACTIVATION),
        None,
        Some(&pre_release),
        "installed",
        Utc::now(),
    )
    .await
    .unwrap();
    tools::set_installed(
        tool.id,
        Some(AGENT_PRE_ACTIVATION),
        Some(BINARY_DIGEST_1),
        Utc::now(),
    )
    .await
    .unwrap();
    let mut beat = crate::presence::test_beat(SIGNING_HOST);
    beat.version = "0.1.0".into();
    beat.seal_key = agent.seal_key(SIGNING_HOST);
    beat.runtime_version = Some(AGENT_PRE_ACTIVATION.into());
    beat.sha256 = Some(BINARY_DIGEST_1.into());
    gateway.presence.test_put(beat, Utc::now());

    let pre_out = reconcile_products(
        &gateway,
        &db_path,
        Some(AGENT_COMPATIBLE),
        &proof_old_insp,
        &[SigningProduct::Commander],
        fast_timeouts(),
        || async { Ok(true) },
        |_, _| async { panic!("must never download or dispatch to pre-activation mini") },
    )
    .await
    .unwrap();
    assert!(
        matches!(pre_out, ReconcileOutcome::WaitForMiniPresence(_)),
        "pre-activation mini must defer even for older proof input, got {pre_out:?}"
    );
    assert_eq!(mini_calls.load(Ordering::SeqCst), 1);

    // 2b. Missing `target_agent_sha` (`None`) fails closed without spending key:
    let no_target_out = reconcile_products(
        &gateway,
        &db_path,
        None,
        &proof_old_insp,
        &[SigningProduct::Commander],
        fast_timeouts(),
        || async { Ok(true) },
        |_, _| async { panic!("must never dispatch without fleet-selected target_agent_sha") },
    )
    .await
    .unwrap();
    assert!(matches!(
        no_target_out,
        ReconcileOutcome::WaitForMiniPresence(_)
    ));

    // 2c. Unconverged Tool (`desired_version = AGENT_COMPATIBLE`, `installed_version = AGENT_PRE_ACTIVATION`,
    //     heartbeat claiming `AGENT_COMPATIBLE`) MUST defer until Tool is converged:
    let compat_release = tools::Release {
        url: format!(
            "https://gateway.orbit/api/v1/gateway/agent-assets/{AGENT_COMPATIBLE}/download?platform=darwin-arm64"
        ),
        sha256: "d".repeat(64),
        source: "orbit-agent".into(),
        unit: None,
        manifest: None,
    };
    tools::set_intent(
        tool.id,
        Some(AGENT_COMPATIBLE),
        None,
        Some(&compat_release),
        "installed",
        Utc::now(),
    )
    .await
    .unwrap();
    let mut beat = crate::presence::test_beat(SIGNING_HOST);
    beat.version = "0.1.0".into();
    beat.seal_key = agent.seal_key(SIGNING_HOST);
    beat.runtime_version = Some(AGENT_COMPATIBLE.into());
    beat.sha256 = Some(BINARY_DIGEST_2.into());
    gateway.presence.test_put(beat, Utc::now());

    let unconverged_out = reconcile_products(
        &gateway,
        &db_path,
        Some(AGENT_COMPATIBLE),
        &proof_old_insp,
        &[SigningProduct::Commander],
        fast_timeouts(),
        || async { Ok(true) },
        |_, _| async { panic!("must not dispatch while orbit-agent Tool is unconverged") },
    )
    .await
    .unwrap();
    assert!(matches!(
        unconverged_out,
        ReconcileOutcome::WaitForMiniPresence(_)
    ));

    // 2d. Converged Tool with mismatched running binary digest MUST defer:
    tools::set_installed(
        tool.id,
        Some(AGENT_COMPATIBLE),
        Some(BINARY_DIGEST_2),
        Utc::now(),
    )
    .await
    .unwrap();
    let mut bad_digest_beat = crate::presence::test_beat(SIGNING_HOST);
    bad_digest_beat.version = "0.1.0".into();
    bad_digest_beat.seal_key = agent.seal_key(SIGNING_HOST);
    bad_digest_beat.runtime_version = Some(AGENT_COMPATIBLE.into());
    bad_digest_beat.sha256 = Some(BINARY_DIGEST_WRONG.into());
    gateway.presence.test_put(bad_digest_beat, Utc::now());

    let bad_digest_out = reconcile_products(
        &gateway,
        &db_path,
        Some(AGENT_COMPATIBLE),
        &proof_old_insp,
        &[SigningProduct::Commander],
        fast_timeouts(),
        || async { Ok(true) },
        |_, _| async { panic!("must not dispatch on confirmed binary digest mismatch") },
    )
    .await
    .unwrap();
    assert!(matches!(
        bad_digest_out,
        ReconcileOutcome::WaitForMiniPresence(_)
    ));
    assert!(
        idb::find(
            &hub.idempotency_scope,
            action::MACOS_APP_SIGN,
            &proof_old_key
        )
        .await
        .unwrap()
        .is_none(),
        "proof_old key must remain unspent across all readiness deferrals"
    );

    // 2e. Converged healthy `mini` on `AGENT_COMPATIBLE` with matching confirmed digest signs
    //     the older first proof input `PROOF_OLD` cleanly!
    let mut good_beat = crate::presence::test_beat(SIGNING_HOST);
    good_beat.version = "0.1.0".into();
    good_beat.seal_key = agent.seal_key(SIGNING_HOST);
    good_beat.runtime_version = Some(AGENT_COMPATIBLE.into());
    good_beat.sha256 = Some(BINARY_DIGEST_2.into());
    gateway.presence.test_put(good_beat, Utc::now());

    let ready_out = reconcile_products(
        &gateway,
        &db_path,
        Some(AGENT_COMPATIBLE),
        &proof_old_insp,
        &[SigningProduct::Commander],
        fast_timeouts(),
        || async { Ok(true) },
        |cand, dir| {
            assert_eq!(cand.product, SigningProduct::Commander);
            let bytes = proof_old_outer.clone();
            let dir = dir.to_path_buf();
            async move { Ok(write_downloaded_zip(&dir, &bytes)) }
        },
    )
    .await
    .unwrap();
    assert_eq!(ready_out, ReconcileOutcome::Idle);
    assert_eq!(mini_calls.load(Ordering::SeqCst), 2);
    assert!(
        idb::find(
            &hub.idempotency_scope,
            action::MACOS_APP_SIGN,
            &proof_old_key
        )
        .await
        .unwrap()
        .is_some()
    );
}

#[laravel::test(app = crate::app::testing)]
async fn commander_cef_resolver_retries_transient_io_unavailable_and_keeps_tamper_terminal(
    app: Application,
) {
    record_serving().await;
    let (_dir, db_path) = private_test_db_dir();
    let db_parent = db_path.parent().expect("db parent dir").to_path_buf();
    let mini_calls = Arc::new(AtomicUsize::new(0));
    let signed_tarball = Arc::new(make_ustar_tarball(
        "orbit-agent",
        0o755,
        b"signed-orbit-agent-macho",
        false,
        false,
    ));
    let agent = make_signing_agent(Arc::clone(&mini_calls), Arc::clone(&signed_tarball));

    let mut gateway = (*state(&app).await).clone();
    gateway.bus = Arc::new(
        Bus::new(gateway.nats.clone(), &gateway.subject_prefix).with_agent(Arc::clone(&agent)),
    );
    register_mini(
        &gateway,
        true,
        Some(COMMIT_1),
        Some(BINARY_DIGEST_1),
        Some(COMMIT_1),
        Some(BINARY_DIGEST_1),
    )
    .await;
    seed_published_cef_runtime(
        &gateway,
        &db_path,
        SeedCefOpts::valid(CEF_ARCHIVE_SHA256_1, CEF_ARCHIVE_BYTES_1),
    )
    .await;

    let cmd_inner = make_commander_inner_zip(
        "0.9.6",
        COMMIT_1,
        Some((CEF_VERSION, CEF_ARCHIVE_SHA256_1, CEF_ARCHIVE_BYTES_1)),
        CommanderBundleOpts::default(),
    );
    let cmd_outer = make_commander_outer_zip("0.9.6", &cmd_inner);
    let cand_1 = verified_candidate(
        SigningProduct::Commander,
        COMMIT_1,
        8501,
        1,
        9851,
        &cmd_outer,
    );
    let insp_1 = SigningInspection {
        branch_head: COMMIT_1.into(),
        main_commits: vec![COMMIT_1.into()],
        agent_station: ProductDiscovery::None,
        darwin_technician: ProductDiscovery::None,
        commander: ProductDiscovery::Candidate(cand_1.clone()),
        orbit_app: ProductDiscovery::None,
        remote_control: ProductDiscovery::None,
        commander_ios: ProductDiscovery::None,
        annotator: ProductDiscovery::None,
        operator: ProductDiscovery::None,
        operator_ios: ProductDiscovery::None,
        vault: ProductDiscovery::None,
        vault_ios: ProductDiscovery::None,
    };

    const TEST_SCHEDULE: &[Duration] = &[Duration::from_secs(60)];
    let recovery = RecoveryPolicy {
        max_recovery_attempts: 3,
        schedule: TEST_SCHEDULE,
        cap: Duration::from_secs(60),
    };
    let hub = hub_caller(&gateway).await.unwrap();
    let chromium_policy = chromium::compiled_policy();

    // 1. Transient filesystem I/O error (`chmod 0000` on parent -> `EACCES` -> `OUTPUT_UNAVAILABLE`):
    //    MUST NOT be flattened to terminal `OUTPUT_MISMATCH`; MUST schedule pre-admission retry!
    fs::set_permissions(&db_parent, Permissions::from_mode(0o000)).expect("chmod 0000 parent");
    let resolved_io = chromium::resolve_verified_published_cef_binding(
        &db_path,
        &hub.idempotency_scope,
        &chromium_policy,
    )
    .await
    .unwrap();
    assert!(
        matches!(
            resolved_io,
            chromium::PublishedCefRuntime::Unavailable {
                code: error_code::OUTPUT_UNAVAILABLE,
                ..
            }
        ),
        "transient stat/read I/O error must resolve to Unavailable(OUTPUT_UNAVAILABLE), got {resolved_io:?}"
    );

    let out_io = reconcile_with_policy(
        &gateway,
        &db_path,
        Some(COMMIT_1),
        &insp_1,
        fast_timeouts(),
        recovery,
        || async { Ok(true) },
        |_, _| async { panic!("must not download while Chromium metadata is unavailable") },
    )
    .await
    .unwrap();
    assert!(
        matches!(out_io, ReconcileOutcome::RetryAfter { .. }),
        "transient OUTPUT_UNAVAILABLE must return RetryAfter, got {out_io:?}"
    );
    assert_eq!(mini_calls.load(Ordering::SeqCst), 0);
    assert!(
        !already_handled_exact_artifact(&hub.idempotency_scope, &cand_1)
            .await
            .unwrap(),
        "transient OUTPUT_UNAVAILABLE must NOT mark the artifact permanently handled"
    );

    // Immediate re-tick during cooldown honors RetryAfter without double-counting attempts.
    let out_cooldown = reconcile_with_policy(
        &gateway,
        &db_path,
        Some(COMMIT_1),
        &insp_1,
        fast_timeouts(),
        recovery,
        || async { Ok(true) },
        |_, _| async { panic!("must not download during OUTPUT_UNAVAILABLE cooldown") },
    )
    .await
    .unwrap();
    assert!(matches!(out_cooldown, ReconcileOutcome::RetryAfter { .. }));

    // Restore parent permissions and backdate cooldown -> signs cleanly on IDENTICAL primary key!
    fs::set_permissions(&db_parent, Permissions::from_mode(0o700)).expect("restore 0700 parent");
    let past_retry = (Utc::now() - TimeDelta::seconds(120)).to_rfc3339();
    db::sql(
        "UPDATE activities
         SET properties = json_set(properties, '$.next_retry_at', ?1)
         WHERE command = ?2",
    )
    .unwrap()
    .bind(&past_retry)
    .bind(AUDIT_COMMAND)
    .update()
    .await
    .unwrap();

    let out_recovered = reconcile_with_policy(
        &gateway,
        &db_path,
        Some(COMMIT_1),
        &insp_1,
        fast_timeouts(),
        recovery,
        || async { Ok(true) },
        |_, dir| {
            let bytes = cmd_outer.clone();
            let dir = dir.to_path_buf();
            async move { Ok(write_downloaded_zip(&dir, &bytes)) }
        },
    )
    .await
    .unwrap();
    assert_eq!(out_recovered, ReconcileOutcome::Idle);
    assert_eq!(mini_calls.load(Ordering::SeqCst), 1);

    let primary_key = idempotency_key(SigningProduct::Commander, COMMIT_1);
    assert!(
        idb::find(&hub.idempotency_scope, action::MACOS_APP_SIGN, &primary_key)
            .await
            .unwrap()
            .is_some(),
        "recovery after transient OUTPUT_UNAVAILABLE must succeed on identical primary key"
    );
    let r1_key = slot_idempotency_key(SigningProduct::Commander, COMMIT_1, 1);
    assert!(
        idb::find(&hub.idempotency_scope, action::MACOS_APP_SIGN, &r1_key)
            .await
            .unwrap()
            .is_none(),
        "pre-admission OUTPUT_UNAVAILABLE recovery must never allocate :r1"
    );

    // 2. Actual tamper (loose 0644 permissions, symlinked file, corrupted JSON) MUST stay
    //    strictly terminal `Invalid(OUTPUT_MISMATCH)` (`Idle`, never `RetryAfter`)!
    let meta_path = chromium::metadata_path(&db_path, &chromium_policy).unwrap();
    let original_meta_bytes = fs::read(&meta_path).unwrap();
    let cand_2 = verified_candidate(
        SigningProduct::Commander,
        COMMIT_2,
        8502,
        1,
        9852,
        &cmd_outer,
    );
    let insp_2 = SigningInspection {
        branch_head: COMMIT_2.into(),
        main_commits: vec![COMMIT_2.into(), COMMIT_1.into()],
        agent_station: ProductDiscovery::None,
        darwin_technician: ProductDiscovery::None,
        commander: ProductDiscovery::Candidate(cand_2.clone()),
        orbit_app: ProductDiscovery::None,
        remote_control: ProductDiscovery::None,
        commander_ios: ProductDiscovery::None,
        annotator: ProductDiscovery::None,
        operator: ProductDiscovery::None,
        operator_ios: ProductDiscovery::None,
        vault: ProductDiscovery::None,
        vault_ios: ProductDiscovery::None,
    };

    // 2a. Loose permissions (0644) -> terminal OUTPUT_MISMATCH:
    fs::set_permissions(&meta_path, Permissions::from_mode(0o644)).unwrap();
    let resolved_loose = chromium::resolve_verified_published_cef_binding(
        &db_path,
        &hub.idempotency_scope,
        &chromium_policy,
    )
    .await
    .unwrap();
    assert!(matches!(
        resolved_loose,
        chromium::PublishedCefRuntime::Invalid {
            code: error_code::OUTPUT_MISMATCH,
            ..
        }
    ));
    let out_loose = reconcile_with_policy(
        &gateway,
        &db_path,
        Some(COMMIT_1),
        &insp_2,
        fast_timeouts(),
        recovery,
        || async { Ok(true) },
        |_, _| async { panic!("tampered loose-perms metadata must fail closed before download") },
    )
    .await
    .unwrap();
    assert_eq!(out_loose, ReconcileOutcome::Idle);
    assert!(
        already_handled_exact_artifact(&hub.idempotency_scope, &cand_2)
            .await
            .unwrap(),
        "actual tamper OUTPUT_MISMATCH must stay strictly terminal"
    );

    // 2b. Symlinked metadata file -> Invalid(OUTPUT_MISMATCH):
    let decoy = db_parent.join("decoy-chromium.json");
    fs::write(&decoy, &original_meta_bytes).unwrap();
    fs::set_permissions(&decoy, Permissions::from_mode(0o600)).unwrap();
    fs::remove_file(&meta_path).unwrap();
    symlink(&decoy, &meta_path).unwrap();
    let resolved_sym = chromium::resolve_verified_published_cef_binding(
        &db_path,
        &hub.idempotency_scope,
        &chromium_policy,
    )
    .await
    .unwrap();
    assert!(matches!(
        resolved_sym,
        chromium::PublishedCefRuntime::Invalid {
            code: error_code::OUTPUT_MISMATCH,
            ..
        }
    ));

    // 2c. Corrupted JSON -> Invalid(OUTPUT_MISMATCH):
    fs::remove_file(&meta_path).unwrap();
    fs::write(&meta_path, b"{not valid json").unwrap();
    fs::set_permissions(&meta_path, Permissions::from_mode(0o600)).unwrap();
    let resolved_corrupt = chromium::resolve_verified_published_cef_binding(
        &db_path,
        &hub.idempotency_scope,
        &chromium_policy,
    )
    .await
    .unwrap();
    assert!(matches!(
        resolved_corrupt,
        chromium::PublishedCefRuntime::Invalid {
            code: error_code::OUTPUT_MISMATCH,
            ..
        }
    ));
    assert_eq!(mini_calls.load(Ordering::SeqCst), 1);
}

#[laravel::test(app = crate::app::testing)]
async fn commander_cef_resolver_verifies_real_228_persisted_sqlite_record_and_live_proof_shape(
    app: Application,
) {
    // Exact live proof Chromium record produced by #228 (`fd68ada4`):
    // - operation id: bbd7817b-9285-4605-8516-d30efbca1d9b
    // - upstream input_bytes: 134_979_837 (matches CEF_UPSTREAM_BYTES)
    // - signed CEF ZIP bytes: 147_057_589
    // - signed CEF ZIP sha256: 72ed2fcecca1578caf470e0adf79e5e3e8154a4f72c89b5618faa7527e795724
    const LIVE_OP_ID: &str = "bbd7817b-9285-4605-8516-d30efbca1d9b";
    const LIVE_SIGNED_SHA256: &str =
        "72ed2fcecca1578caf470e0adf79e5e3e8154a4f72c89b5618faa7527e795724";
    const LIVE_SIGNED_BYTES: u64 = 147_057_589;

    record_serving().await;
    let (_dir, db_path) = private_test_db_dir();
    let mini_calls = Arc::new(AtomicUsize::new(0));
    let signed_tarball = Arc::new(make_ustar_tarball(
        "orbit-agent",
        0o755,
        b"signed-orbit-agent-macho",
        false,
        false,
    ));
    let agent = make_signing_agent(Arc::clone(&mini_calls), Arc::clone(&signed_tarball));

    let mut gateway = (*state(&app).await).clone();
    gateway.bus = Arc::new(
        Bus::new(gateway.nats.clone(), &gateway.subject_prefix).with_agent(Arc::clone(&agent)),
    );
    register_mini(
        &gateway,
        true,
        Some(COMMIT_1),
        Some(BINARY_DIGEST_1),
        Some(COMMIT_1),
        Some(BINARY_DIGEST_1),
    )
    .await;

    let policy = chromium::compiled_policy();
    assert_eq!(policy.upstream_bytes, 134_979_837);
    let hub = hub_caller(&gateway).await.unwrap();
    let op_id = Uuid::parse_str(LIVE_OP_ID).expect("live proof uuid");
    let now = Utc::now();
    let slot_key = chromium::slot_idempotency_key(&policy, 0);

    // Exact #228 (`fd68ada4`) `operations.params` and `operations.result` JSON persisted by
    // `build_operation_input` and `build_operation_summary` (note: `result.receipt` has NO
    // `upstream_bytes` field, and `operation-show` strips nested `input.input` via `compact_input`).
    let op_input = json!({
        "policy": "chromium-cef-arm64",
        "chromium": ApprovedChromium::CefFrameworkArm64,
        "cef_version": CEF_VERSION,
        "platform": CEF_PLATFORM,
        "package_root_name": CEF_PACKAGE_ROOT_NAME,
        "framework_name": CEF_FRAMEWORK_NAME,
        "identifier": CEF_FRAMEWORK_IDENTIFIER,
        "team_id": TRUSTED_TEAM_ID,
        "repository": APPROVED_REPOSITORY,
        "source_commit": COMMIT_1,
        "input": {
            "object": "chromium-in-228-live",
            "sha256": CEF_UPSTREAM_SHA256,
            "bytes": 134_979_837u64,
        },
        "output_object": "chromium-out-228-live",
        "retained": true,
    });
    let op_result = json!({
        "policy": "chromium-cef-arm64",
        "chromium": ApprovedChromium::CefFrameworkArm64,
        "cef_version": CEF_VERSION,
        "platform": CEF_PLATFORM,
        "package_root_name": CEF_PACKAGE_ROOT_NAME,
        "framework_name": CEF_FRAMEWORK_NAME,
        "identifier": CEF_FRAMEWORK_IDENTIFIER,
        "repository": APPROVED_REPOSITORY,
        "source_commit": COMMIT_1,
        "input_sha256": CEF_UPSTREAM_SHA256,
        "input_bytes": 134_979_837u64,
        "retained": true,
        "retained_artifact": "signed.zip",
        "receipt": {
            "chromium": ApprovedChromium::CefFrameworkArm64,
            "cef_version": CEF_VERSION,
            "platform": CEF_PLATFORM,
            "package_root_name": CEF_PACKAGE_ROOT_NAME,
            "framework_name": CEF_FRAMEWORK_NAME,
            "identifier": CEF_FRAMEWORK_IDENTIFIER,
            "team_id": TRUSTED_TEAM_ID,
            "signed_identifiers": orbit_proto::macos_signing::CEF_FRAMEWORK_NATIVE_IDENTIFIERS,
            "upstream_sha256": CEF_UPSTREAM_SHA256,
            "sha256": LIVE_SIGNED_SHA256,
            "bytes": LIVE_SIGNED_BYTES,
            "output": {
                "bucket": object::out_bucket("orbit", SIGNING_HOST),
                "object": "chromium-out-228-live",
            },
        },
    });
    let op = db::Operation {
        id: op_id,
        node: SIGNING_HOST.into(),
        kind: action::MACOS_APP_SIGN.into(),
        input: op_input,
        status: Status::Succeeded,
        result: Some(op_result),
        error: None,
        error_code: None,
        created_at: now,
        finished_at: Some(now),
    };
    db::insert_operation(&op).await.unwrap();
    db::finish_operation(&op).await.unwrap();
    idb::store(
        &idb::NewRecord {
            caller: &hub.idempotency_scope,
            scope: action::MACOS_APP_SIGN,
            key: &slot_key,
            fingerprint: "live-228-chromium-fingerprint",
            secret_verifier: None,
            operation_id: op_id,
        },
        now,
    )
    .await
    .unwrap();
    let pin_key = policy.idempotency_key();
    activities::insert(&activities::NewActivity {
        request_id: Uuid::new_v4().to_string(),
        command: chromium::AUDIT_COMMAND.into(),
        method: "SYSTEM".into(),
        path: "/api/v1/gateway/release-automation".into(),
        status: "succeeded",
        http_status: Some(200),
        error_code: None,
        message: None,
        caller_node: None,
        caller_ip: None,
        target_node: Some(SIGNING_HOST.into()),
        target_type: Some("macos_signing".into()),
        target_id: Some(pin_key.clone()),
        operation_id: Some(op_id.to_string()),
        duration_ms: 0,
        properties: json!({
            "product": "chromium-runtime",
            "cef_version": CEF_VERSION,
            "platform": CEF_PLATFORM,
            "pin_key": pin_key,
            "idempotency_key": slot_key,
            "upstream_sha256": CEF_UPSTREAM_SHA256,
            "upstream_bytes": 134_979_837u64,
            "release_tag": CEF_RELEASE_TAG,
            "asset_name": CEF_ASSET_NAME,
            "public_url": policy.public_download_url(),
            "source_commit": COMMIT_1,
            "signed_sha256": LIVE_SIGNED_SHA256,
            "signed_bytes": LIVE_SIGNED_BYTES,
            "outcome": "published",
        }),
        created_at: now,
    })
    .await
    .unwrap();
    let root = retention_storage_root(&db_path).unwrap();
    ensure_protected_private_dir(&root).unwrap();
    let meta_path = chromium::metadata_path(&db_path, &policy).unwrap();
    let meta_doc = chromium::VerifiedChromiumMetadata {
        schema: 1,
        cef_version: CEF_VERSION.into(),
        platform: CEF_PLATFORM.into(),
        pin_key,
        upstream_sha256: CEF_UPSTREAM_SHA256.into(),
        upstream_bytes: 134_979_837,
        release_tag: CEF_RELEASE_TAG.into(),
        asset_name: CEF_ASSET_NAME.into(),
        public_url: policy.public_download_url(),
        signed_sha256: LIVE_SIGNED_SHA256.into(),
        signed_bytes: LIVE_SIGNED_BYTES,
        operation_id: op_id,
        source_commit: COMMIT_1.into(),
        verified_at: now,
    };
    fs::write(&meta_path, serde_json::to_vec_pretty(&meta_doc).unwrap()).unwrap();
    fs::set_permissions(&meta_path, Permissions::from_mode(0o600)).unwrap();

    // 1. Confirm public `operation-show` projection strips nested `input.input` via `compact_input`,
    //    while keeping `result.input_bytes == 134979837`, `result.input_sha256`, and `result.receipt`
    //    without `upstream_bytes`.
    let shown = app
        .get(format!("/api/v1/operations/{LIVE_OP_ID}"))
        .with_ip(crate::api::tests::SERVING_IP)
        .await;
    shown.assert_ok();
    let shown_json: serde_json::Value = serde_json::from_str(&shown.text()).unwrap();
    assert!(
        shown_json["data"]["input"].get("input").is_none(),
        "operation-show compact_input omits nested input.input"
    );
    assert_eq!(shown_json["data"]["result"]["input_bytes"], 134_979_837);
    assert_eq!(
        shown_json["data"]["result"]["input_sha256"],
        CEF_UPSTREAM_SHA256
    );
    assert!(
        shown_json["data"]["result"]["receipt"]
            .get("upstream_bytes")
            .is_none()
    );

    // 2. Resolver reads raw SQLite `db::get_operation` directly and verifies the exact #228 live
    //    proof record!
    let resolved =
        chromium::resolve_verified_published_cef_binding(&db_path, &hub.idempotency_scope, &policy)
            .await
            .unwrap();
    let expected_binding = SignedCefRuntimeBinding::for_pinned(
        Sha256Hex::parse(LIVE_SIGNED_SHA256).unwrap(),
        LIVE_SIGNED_BYTES,
    )
    .unwrap();
    assert_eq!(
        resolved,
        chromium::PublishedCefRuntime::Verified(expected_binding.clone())
    );

    // 3. Commander signing consumes the resolved #228 live proof binding with ZERO CEF network calls.
    let cmd_inner = make_commander_inner_zip(
        "0.9.7",
        COMMIT_1,
        Some((CEF_VERSION, LIVE_SIGNED_SHA256, LIVE_SIGNED_BYTES)),
        CommanderBundleOpts::default(),
    );
    let cmd_outer = make_commander_outer_zip("0.9.7", &cmd_inner);
    let insp = SigningInspection {
        branch_head: COMMIT_1.into(),
        main_commits: vec![COMMIT_1.into()],
        agent_station: ProductDiscovery::None,
        darwin_technician: ProductDiscovery::None,
        commander: ProductDiscovery::Candidate(verified_candidate(
            SigningProduct::Commander,
            COMMIT_1,
            8601,
            1,
            9861,
            &cmd_outer,
        )),
        orbit_app: ProductDiscovery::None,
        remote_control: ProductDiscovery::None,
        commander_ios: ProductDiscovery::None,
        annotator: ProductDiscovery::None,
        operator: ProductDiscovery::None,
        operator_ios: ProductDiscovery::None,
        vault: ProductDiscovery::None,
        vault_ios: ProductDiscovery::None,
    };
    let out = reconcile_products(
        &gateway,
        &db_path,
        Some(COMMIT_1),
        &insp,
        &[SigningProduct::Commander],
        fast_timeouts(),
        || async { Ok(true) },
        |_, dir| {
            let bytes = cmd_outer.clone();
            let dir = dir.to_path_buf();
            async move { Ok(write_downloaded_zip(&dir, &bytes)) }
        },
    )
    .await
    .unwrap();
    assert_eq!(out, ReconcileOutcome::Idle);
    assert_eq!(mini_calls.load(Ordering::SeqCst), 1);

    // 4. Tampering `result.input_bytes` on the persisted SQLite Operation fails closed!
    db::sql("UPDATE operations SET result = json_set(result, '$.input_bytes', 999) WHERE id = ?1")
        .unwrap()
        .bind(LIVE_OP_ID)
        .update()
        .await
        .unwrap();
    let tampered =
        chromium::resolve_verified_published_cef_binding(&db_path, &hub.idempotency_scope, &policy)
            .await
            .unwrap();
    assert!(matches!(
        tampered,
        chromium::PublishedCefRuntime::Invalid {
            code: error_code::OUTPUT_MISMATCH,
            ..
        }
    ));
}

#[laravel::test(app = crate::app::testing)]
async fn darwin_technician_bootstrap_post_migration_provenance_and_invalid_signer_refusals(
    app: Application,
) {
    // The test thread's runtime holds its future on the 2 MiB test stack; this one's state machine outgrows it
    // inside laravel-rust 0.4.0's application scope, so it runs from the heap.
    Box::pin(darwin_technician_bootstrap_cases(app)).await;
}

async fn darwin_technician_bootstrap_cases(app: Application) {
    record_serving().await;
    let (_dir, db_path) = private_test_db_dir();
    let mini_calls = Arc::new(AtomicUsize::new(0));
    let unsigned_1 = make_technician_unsigned_zip(COMMIT_1, b"unsigned-v1");
    let unsigned_2 = make_technician_unsigned_zip(COMMIT_2, b"unsigned-v2");
    let signed_tarball = Arc::new(make_technician_signed_zip(
        COMMIT_1,
        b"signed-orbit-agent-v1-macho",
    ));
    let agent = make_signing_agent(Arc::clone(&mini_calls), Arc::clone(&signed_tarball));

    let mut gateway = (*state(&app).await).clone();
    gateway.bus = Arc::new(
        Bus::new(gateway.nats.clone(), &gateway.subject_prefix).with_agent(Arc::clone(&agent)),
    );

    let tech_zip_1 = make_technician_outer_zip(COMMIT_1, &unsigned_1);
    let tech_cand_1 = verified_candidate(
        SigningProduct::DarwinTechnician,
        COMMIT_1,
        5101,
        1,
        9601,
        &tech_zip_1,
    );
    let insp_1 = SigningInspection {
        branch_head: COMMIT_1.into(),
        main_commits: vec![
            COMMIT_1.into(),
            TRUSTED_BASELINE_SIGNER_COMMIT.into(),
            OLD_AGENT.into(),
        ],
        agent_station: ProductDiscovery::None,
        darwin_technician: ProductDiscovery::Candidate(tech_cand_1),
        commander: ProductDiscovery::None,
        orbit_app: ProductDiscovery::None,
        remote_control: ProductDiscovery::None,
        commander_ios: ProductDiscovery::None,
        annotator: ProductDiscovery::None,
        operator: ProductDiscovery::None,
        operator_ios: ProductDiscovery::None,
        vault: ProductDiscovery::None,
        vault_ios: ProductDiscovery::None,
    };

    // 1. Arbitrary legacy/unsigned commit on mini (not 13e0444d and no retained signed record) -> REFUSED.
    register_mini(
        &gateway,
        true,
        Some(OLD_AGENT),
        Some(BINARY_DIGEST_1),
        Some(OLD_AGENT),
        Some(BINARY_DIGEST_1),
    )
    .await;
    let out = reconcile_products(
        &gateway,
        &db_path,
        Some(COMMIT_1),
        &insp_1,
        &[SigningProduct::DarwinTechnician],
        fast_timeouts(),
        || async { Ok(true) },
        |_, _| async { panic!("arbitrary legacy worker must never download or sign") },
    )
    .await
    .unwrap();
    assert!(matches!(out, ReconcileOutcome::WaitForMiniPresence(_)));
    assert_eq!(mini_calls.load(Ordering::SeqCst), 0);

    // 2. Baseline 13e0444d with wrong tarball digest -> REFUSED.
    let tool = tools::find(SIGNING_HOST, tools::AGENT_MANAGER, tools::AGENT_PACKAGE)
        .await
        .unwrap()
        .unwrap();
    let bad_baseline_release = tools::Release {
        url: format!(
            "https://gateway.orbit/api/v1/gateway/agent-assets/{TRUSTED_BASELINE_SIGNER_COMMIT}/download?platform=darwin-arm64"
        ),
        sha256: "f".repeat(64),
        source: "orbit-agent".into(),
        unit: None,
        manifest: None,
    };
    tools::set_intent(
        tool.id,
        Some(TRUSTED_BASELINE_SIGNER_COMMIT),
        None,
        Some(&bad_baseline_release),
        "installed",
        Utc::now(),
    )
    .await
    .unwrap();
    tools::set_installed(
        tool.id,
        Some(TRUSTED_BASELINE_SIGNER_COMMIT),
        Some(TRUSTED_BASELINE_SIGNER_BINARY_SHA256),
        Utc::now(),
    )
    .await
    .unwrap();
    let mut beat = crate::presence::test_beat(SIGNING_HOST);
    beat.version = "0.1.0".into();
    beat.seal_key = agent.seal_key(SIGNING_HOST);
    beat.runtime_version = Some(TRUSTED_BASELINE_SIGNER_COMMIT.into());
    beat.sha256 = Some(TRUSTED_BASELINE_SIGNER_BINARY_SHA256.into());
    gateway.presence.test_put(beat.clone(), Utc::now());

    let out = reconcile_products(
        &gateway,
        &db_path,
        Some(COMMIT_1),
        &insp_1,
        &[SigningProduct::DarwinTechnician],
        fast_timeouts(),
        || async { Ok(true) },
        |_, _| async { panic!("wrong baseline tarball digest must fail closed") },
    )
    .await
    .unwrap();
    assert!(matches!(out, ReconcileOutcome::WaitForMiniPresence(_)));
    assert_eq!(mini_calls.load(Ordering::SeqCst), 0);

    // 3. Exact approved baseline 13e0444d + exact binary + exact tarball -> signs COMMIT_1 and triggers RecheckFleet.
    let good_baseline_release = tools::Release {
        sha256: TRUSTED_BASELINE_SIGNER_TARBALL_SHA256.into(),
        ..bad_baseline_release
    };
    tools::set_intent(
        tool.id,
        Some(TRUSTED_BASELINE_SIGNER_COMMIT),
        None,
        Some(&good_baseline_release),
        "installed",
        Utc::now(),
    )
    .await
    .unwrap();
    tools::set_installed(
        tool.id,
        Some(TRUSTED_BASELINE_SIGNER_COMMIT),
        Some(TRUSTED_BASELINE_SIGNER_BINARY_SHA256),
        Utc::now(),
    )
    .await
    .unwrap();
    let out = reconcile_products(
        &gateway,
        &db_path,
        Some(COMMIT_1),
        &insp_1,
        &[SigningProduct::DarwinTechnician],
        fast_timeouts(),
        || async { Ok(true) },
        |_, dir| {
            let bytes = tech_zip_1.clone();
            let dir = dir.to_path_buf();
            async move { Ok(write_downloaded_zip(&dir, &bytes)) }
        },
    )
    .await
    .unwrap();
    assert_eq!(out, ReconcileOutcome::RecheckFleet);
    assert_eq!(mini_calls.load(Ordering::SeqCst), 1);

    // Steady-state re-tick for already-signed COMMIT_1 returns Idle (zero loops).
    let out = reconcile_products(
        &gateway,
        &db_path,
        Some(COMMIT_1),
        &insp_1,
        &[SigningProduct::DarwinTechnician],
        fast_timeouts(),
        || async { Ok(true) },
        |_, _| async { panic!("already-settled artifact must not re-download") },
    )
    .await
    .unwrap();
    assert_eq!(out, ReconcileOutcome::Idle);

    // Load the retained signed COMMIT_1 archive + true executable digest.
    let hub = hub_caller(&gateway).await.unwrap();
    let storage_root = retention_storage_root(&db_path).unwrap();
    let retained_1 = lookup_retained_darwin_technician(&gateway, &hub, COMMIT_1, &storage_root)
        .await
        .unwrap()
        .expect("COMMIT_1 retained");
    assert_ne!(
        retained_1.binary_sha256().as_str(),
        retained_1.archive_sha256().as_str()
    );

    // Simulate mini completing migration onto confirmed signed COMMIT_1.
    let mut update_op = crate::operations::record(
        SIGNING_HOST,
        crate::operations::tools::UPDATE,
        json!({
            "tool_id": tool.id,
            "manager": tools::AGENT_MANAGER,
            "package": tools::AGENT_PACKAGE,
            "desired_version": COMMIT_1,
        }),
    )
    .await
    .unwrap();
    update_op.status = Status::Succeeded;
    update_op.finished_at = Some(Utc::now());
    update_op.result = Some(json!({
        "status": "installed",
        "outcome": "applied",
        "installed_version": COMMIT_1,
        "source_sha256": retained_1.archive_sha256().as_str(),
        "binary_sha256": retained_1.binary_sha256().as_str(),
    }));
    db::finish_operation(&update_op).await.unwrap();
    assert!(mini_has_migrated_to_signed_worker().await.unwrap());

    let tech_zip_2 = make_technician_outer_zip(COMMIT_2, &unsigned_2);
    let tech_cand_2 = verified_candidate(
        SigningProduct::DarwinTechnician,
        COMMIT_2,
        5102,
        1,
        9602,
        &tech_zip_2,
    );
    let insp_2 = SigningInspection {
        branch_head: COMMIT_2.into(),
        main_commits: vec![
            COMMIT_2.into(),
            COMMIT_1.into(),
            TRUSTED_BASELINE_SIGNER_COMMIT.into(),
        ],
        agent_station: ProductDiscovery::None,
        darwin_technician: ProductDiscovery::Candidate(tech_cand_2),
        commander: ProductDiscovery::None,
        orbit_app: ProductDiscovery::None,
        remote_control: ProductDiscovery::None,
        commander_ios: ProductDiscovery::None,
        annotator: ProductDiscovery::None,
        operator: ProductDiscovery::None,
        operator_ios: ProductDiscovery::None,
        vault: ProductDiscovery::None,
        vault_ios: ProductDiscovery::None,
    };

    // 4. After migration, re-admitting old 13e0444d baseline is PERMANENTLY REFUSED!
    let out = reconcile_products(
        &gateway,
        &db_path,
        Some(COMMIT_2),
        &insp_2,
        &[SigningProduct::DarwinTechnician],
        fast_timeouts(),
        || async { Ok(true) },
        |_, _| async { panic!("old baseline must never be re-admitted after migration") },
    )
    .await
    .unwrap();
    assert!(matches!(out, ReconcileOutcome::WaitForMiniPresence(_)));
    assert_eq!(mini_calls.load(Ordering::SeqCst), 1);

    // 5. Post-migration signed COMMIT_1 reporting tarball digest instead of executable digest -> REFUSED.
    let signed_release_1 = tools::Release {
        url: format!(
            "https://gateway.orbit/api/v1/gateway/agent-assets/{COMMIT_1}/download?platform=darwin-arm64"
        ),
        sha256: retained_1.archive_sha256().as_str().to_owned(),
        source: orbit_gateway_core::release_assets::DARWIN_APP_BUNDLE_SOURCE.into(),
        unit: None,
        manifest: None,
    };
    tools::set_intent(
        tool.id,
        Some(COMMIT_1),
        None,
        Some(&signed_release_1),
        "installed",
        Utc::now(),
    )
    .await
    .unwrap();
    tools::set_installed(
        tool.id,
        Some(COMMIT_1),
        Some(retained_1.binary_sha256().as_str()),
        Utc::now(),
    )
    .await
    .unwrap();
    beat.runtime_version = Some(COMMIT_1.into());
    beat.sha256 = Some(retained_1.archive_sha256().as_str().to_owned());
    gateway.presence.test_put(beat.clone(), Utc::now());

    let out = reconcile_products(
        &gateway,
        &db_path,
        Some(COMMIT_2),
        &insp_2,
        &[SigningProduct::DarwinTechnician],
        fast_timeouts(),
        || async { Ok(true) },
        |_, _| async { panic!("tarball digest reported as binary digest must fail closed") },
    )
    .await
    .unwrap();
    assert!(matches!(out, ReconcileOutcome::WaitForMiniPresence(_)));
    assert_eq!(mini_calls.load(Ordering::SeqCst), 1);

    // 6. Post-migration confirmed signed COMMIT_1 with true executable digest & main ancestry -> signs COMMIT_2!
    beat.sha256 = Some(retained_1.binary_sha256().as_str().to_owned());
    gateway.presence.test_put(beat, Utc::now());

    let out = reconcile_products(
        &gateway,
        &db_path,
        Some(COMMIT_2),
        &insp_2,
        &[SigningProduct::DarwinTechnician],
        fast_timeouts(),
        || async { Ok(true) },
        |_, dir| {
            let bytes = tech_zip_2.clone();
            let dir = dir.to_path_buf();
            async move { Ok(write_downloaded_zip(&dir, &bytes)) }
        },
    )
    .await
    .unwrap();
    assert_eq!(out, ReconcileOutcome::RecheckFleet);
    assert_eq!(mini_calls.load(Ordering::SeqCst), 2);
}

#[laravel::test(app = crate::app::testing)]
async fn darwin_technician_signing_allows_rolled_back_mini_via_confirmed_intent_and_rejects_mismatches(
    app: Application,
) {
    // The test thread's runtime holds its future on the 2 MiB test stack; this one's state machine outgrows it
    // inside laravel-rust 0.4.0's application scope, so it runs from the heap.
    Box::pin(darwin_technician_rolled_back_mini_cases(app)).await;
}

async fn darwin_technician_rolled_back_mini_cases(app: Application) {
    const COMMIT_3: &str = "7777777777777777777777777777777777777777";
    const COMMIT_4: &str = "8888888888888888888888888888888888888888";

    record_serving().await;
    let (_dir, db_path) = private_test_db_dir();

    let unsigned_2 = make_technician_unsigned_zip(COMMIT_2, b"unsigned-tech-fix-2");
    let unsigned_4 = make_technician_unsigned_zip(COMMIT_4, b"unsigned-tech-fix-4");
    let signed_tarball = Arc::new(make_technician_signed_zip(
        COMMIT_2,
        b"signed-tech-fix-macho",
    ));

    let mini_calls = Arc::new(AtomicUsize::new(0));
    let agent = make_signing_agent(Arc::clone(&mini_calls), Arc::clone(&signed_tarball));

    let mut gateway = (*state(&app).await).clone();
    gateway.bus = Arc::new(
        Bus::new(gateway.nats.clone(), &gateway.subject_prefix).with_agent(Arc::clone(&agent)),
    );

    register_mini(&gateway, true, None, None, None, None).await;
    let tool = tools::find(SIGNING_HOST, tools::AGENT_MANAGER, tools::AGENT_PACKAGE)
        .await
        .unwrap()
        .unwrap();

    // Establish confirmed 13e0444d baseline intent first.
    let baseline_release = tools::Release {
        url: format!(
            "https://gateway.orbit/api/v1/gateway/agent-assets/{TRUSTED_BASELINE_SIGNER_COMMIT}/download?platform=darwin-arm64"
        ),
        sha256: TRUSTED_BASELINE_SIGNER_TARBALL_SHA256.into(),
        source: "orbit-agent".into(),
        unit: None,
        manifest: None,
    };
    tools::set_intent(
        tool.id,
        Some(TRUSTED_BASELINE_SIGNER_COMMIT),
        None,
        Some(&baseline_release),
        "installed",
        Utc::now(),
    )
    .await
    .unwrap();
    tools::set_installed(
        tool.id,
        Some(TRUSTED_BASELINE_SIGNER_COMMIT),
        Some(TRUSTED_BASELINE_SIGNER_BINARY_SHA256),
        Utc::now(),
    )
    .await
    .unwrap();

    // Simulate failed swap from 13e0444d -> COMMIT_1 (N): desired_version & release move to COMMIT_1
    // and status becomes "failed", while confirmed_intent & live heartbeat stay on 13e0444d.
    let failed_n_release = tools::Release {
        url: format!(
            "https://gateway.orbit/api/v1/gateway/agent-assets/{COMMIT_1}/download?platform=darwin-arm64"
        ),
        sha256: "b".repeat(64),
        source: "orbit-agent".into(),
        unit: None,
        manifest: None,
    };
    tools::set_intent(
        tool.id,
        Some(COMMIT_1),
        None,
        Some(&failed_n_release),
        "updating",
        Utc::now(),
    )
    .await
    .unwrap();

    let mut beat = crate::presence::test_beat(SIGNING_HOST);
    beat.version = "0.1.0".into();
    beat.seal_key = agent.seal_key(SIGNING_HOST);
    beat.runtime_version = Some(TRUSTED_BASELINE_SIGNER_COMMIT.into());
    beat.sha256 = Some(TRUSTED_BASELINE_SIGNER_BINARY_SHA256.into());
    gateway.presence.test_put(beat.clone(), Utc::now());

    let tech_zip_2 = make_technician_outer_zip(COMMIT_2, &unsigned_2);
    let tech_cand_2 = verified_candidate(
        SigningProduct::DarwinTechnician,
        COMMIT_2,
        5201,
        1,
        9701,
        &tech_zip_2,
    );
    let insp_2 = SigningInspection {
        branch_head: COMMIT_2.into(),
        main_commits: vec![
            COMMIT_2.into(),
            COMMIT_1.into(),
            TRUSTED_BASELINE_SIGNER_COMMIT.into(),
        ],
        agent_station: ProductDiscovery::None,
        darwin_technician: ProductDiscovery::Candidate(tech_cand_2),
        commander: ProductDiscovery::None,
        orbit_app: ProductDiscovery::None,
        remote_control: ProductDiscovery::None,
        commander_ios: ProductDiscovery::None,
        annotator: ProductDiscovery::None,
        operator: ProductDiscovery::None,
        operator_ios: ProductDiscovery::None,
        vault: ProductDiscovery::None,
        vault_ios: ProductDiscovery::None,
    };

    // 1. While tool.status is "updating" or "installing", signing MUST still be blocked.
    let out = reconcile_products(
        &gateway,
        &db_path,
        Some(COMMIT_2),
        &insp_2,
        &[SigningProduct::DarwinTechnician],
        fast_timeouts(),
        || async { Ok(true) },
        |_, _| async { panic!("updating status must block signing") },
    )
    .await
    .unwrap();
    assert!(matches!(out, ReconcileOutcome::WaitForMiniPresence(_)));
    assert_eq!(mini_calls.load(Ordering::SeqCst), 0);

    tools::set_intent(
        tool.id,
        Some(COMMIT_1),
        None,
        Some(&failed_n_release),
        "installing",
        Utc::now(),
    )
    .await
    .unwrap();
    let out = reconcile_products(
        &gateway,
        &db_path,
        Some(COMMIT_2),
        &insp_2,
        &[SigningProduct::DarwinTechnician],
        fast_timeouts(),
        || async { Ok(true) },
        |_, _| async { panic!("installing status must block signing") },
    )
    .await
    .unwrap();
    assert!(matches!(out, ReconcileOutcome::WaitForMiniPresence(_)));
    assert_eq!(mini_calls.load(Ordering::SeqCst), 0);

    // 2. Rollback Case 1 (initial baseline): swap fails -> status="failed", desired=COMMIT_1,
    //    confirmed_agent_binary() is None, yet confirmed_intent + live hb match exact 13e0444d
    //    baseline -> mini signs fix release COMMIT_2 (N+1) cleanly!
    tools::set_failed(
        tool.id,
        "update",
        "tool.agent_health_check_failed",
        Utc::now(),
    )
    .await
    .unwrap();
    let rolled_back_tool = tools::get(tool.id).await.unwrap().unwrap();
    assert_eq!(rolled_back_tool.status, "failed");
    assert_eq!(rolled_back_tool.desired_version.as_deref(), Some(COMMIT_1));
    assert!(rolled_back_tool.confirmed_agent_binary().is_none());

    let out = reconcile_products(
        &gateway,
        &db_path,
        Some(COMMIT_2),
        &insp_2,
        &[SigningProduct::DarwinTechnician],
        fast_timeouts(),
        || async { Ok(true) },
        |_, dir| {
            let bytes = tech_zip_2.clone();
            let dir = dir.to_path_buf();
            async move { Ok(write_downloaded_zip(&dir, &bytes)) }
        },
    )
    .await
    .unwrap();
    assert_eq!(out, ReconcileOutcome::RecheckFleet);
    assert_eq!(mini_calls.load(Ordering::SeqCst), 1);

    // Load retained signed COMMIT_2 and simulate mini migrating onto it.
    let hub = hub_caller(&gateway).await.unwrap();
    let storage_root = retention_storage_root(&db_path).unwrap();
    let retained_2 = lookup_retained_darwin_technician(&gateway, &hub, COMMIT_2, &storage_root)
        .await
        .unwrap()
        .expect("COMMIT_2 retained");
    let mut mig_op = crate::operations::record(
        SIGNING_HOST,
        crate::operations::tools::UPDATE,
        json!({
            "tool_id": tool.id,
            "manager": tools::AGENT_MANAGER,
            "package": tools::AGENT_PACKAGE,
            "desired_version": COMMIT_2,
        }),
    )
    .await
    .unwrap();
    mig_op.status = Status::Succeeded;
    mig_op.finished_at = Some(Utc::now());
    mig_op.result = Some(json!({
        "status": "installed",
        "outcome": "applied",
        "installed_version": COMMIT_2,
        "source_sha256": retained_2.archive_sha256().as_str(),
        "binary_sha256": retained_2.binary_sha256().as_str(),
    }));
    db::finish_operation(&mig_op).await.unwrap();
    assert!(mini_has_migrated_to_signed_worker().await.unwrap());

    let tech_zip_4 = make_technician_outer_zip(COMMIT_4, &unsigned_4);
    let tech_cand_4 = verified_candidate(
        SigningProduct::DarwinTechnician,
        COMMIT_4,
        5202,
        1,
        9702,
        &tech_zip_4,
    );
    let insp_4 = SigningInspection {
        branch_head: COMMIT_4.into(),
        main_commits: vec![
            COMMIT_4.into(),
            COMMIT_3.into(),
            COMMIT_2.into(),
            COMMIT_1.into(),
            TRUSTED_BASELINE_SIGNER_COMMIT.into(),
        ],
        agent_station: ProductDiscovery::None,
        darwin_technician: ProductDiscovery::Candidate(tech_cand_4),
        commander: ProductDiscovery::None,
        orbit_app: ProductDiscovery::None,
        remote_control: ProductDiscovery::None,
        commander_ios: ProductDiscovery::None,
        annotator: ProductDiscovery::None,
        operator: ProductDiscovery::None,
        operator_ios: ProductDiscovery::None,
        vault: ProductDiscovery::None,
        vault_ios: ProductDiscovery::None,
    };

    // 3. After migration, rolled-back 13e0444d baseline is PERMANENTLY BARRED even with intact confirmed_intent.
    let out = reconcile_products(
        &gateway,
        &db_path,
        Some(COMMIT_4),
        &insp_4,
        &[SigningProduct::DarwinTechnician],
        fast_timeouts(),
        || async { Ok(true) },
        |_, _| async { panic!("baseline must stay barred after migration even on rollback") },
    )
    .await
    .unwrap();
    assert!(matches!(out, ReconcileOutcome::WaitForMiniPresence(_)));
    assert_eq!(mini_calls.load(Ordering::SeqCst), 1);

    // 4. Mismatch rejections against confirmed_intent on signed COMMIT_2:
    // 4a. Live heartbeat on COMMIT_2 while confirmed_intent still points at 13e0444d -> REFUSED.
    beat.runtime_version = Some(COMMIT_2.into());
    beat.sha256 = Some(retained_2.binary_sha256().as_str().to_owned());
    gateway.presence.test_put(beat.clone(), Utc::now());
    let out = reconcile_products(
        &gateway,
        &db_path,
        Some(COMMIT_4),
        &insp_4,
        &[SigningProduct::DarwinTechnician],
        fast_timeouts(),
        || async { Ok(true) },
        |_, _| async { panic!("mismatched confirmed_intent version must fail closed") },
    )
    .await
    .unwrap();
    assert!(matches!(out, ReconcileOutcome::WaitForMiniPresence(_)));
    assert_eq!(mini_calls.load(Ordering::SeqCst), 1);

    // 4b. Confirmed tarball digest mismatch -> REFUSED.
    let bad_tarball_release = tools::Release {
        url: format!(
            "https://gateway.orbit/api/v1/gateway/agent-assets/{COMMIT_2}/download?platform=darwin-arm64"
        ),
        sha256: "e".repeat(64),
        source: orbit_gateway_core::release_assets::DARWIN_APP_BUNDLE_SOURCE.into(),
        unit: None,
        manifest: None,
    };
    tools::set_intent(
        tool.id,
        Some(COMMIT_2),
        None,
        Some(&bad_tarball_release),
        "installed",
        Utc::now(),
    )
    .await
    .unwrap();
    tools::set_installed(
        tool.id,
        Some(COMMIT_2),
        Some(retained_2.binary_sha256().as_str()),
        Utc::now(),
    )
    .await
    .unwrap();
    let out = reconcile_products(
        &gateway,
        &db_path,
        Some(COMMIT_4),
        &insp_4,
        &[SigningProduct::DarwinTechnician],
        fast_timeouts(),
        || async { Ok(true) },
        |_, _| async { panic!("mismatched confirmed_intent tarball must fail closed") },
    )
    .await
    .unwrap();
    assert!(matches!(out, ReconcileOutcome::WaitForMiniPresence(_)));
    assert_eq!(mini_calls.load(Ordering::SeqCst), 1);

    // 4c. Confirmed binary digest mismatch -> REFUSED.
    let signed_release_2 = tools::Release {
        sha256: retained_2.archive_sha256().as_str().to_owned(),
        ..bad_tarball_release
    };
    tools::set_intent(
        tool.id,
        Some(COMMIT_2),
        None,
        Some(&signed_release_2),
        "installed",
        Utc::now(),
    )
    .await
    .unwrap();
    tools::set_installed(tool.id, Some(COMMIT_2), Some(&"9".repeat(64)), Utc::now())
        .await
        .unwrap();
    let out = reconcile_products(
        &gateway,
        &db_path,
        Some(COMMIT_4),
        &insp_4,
        &[SigningProduct::DarwinTechnician],
        fast_timeouts(),
        || async { Ok(true) },
        |_, _| async { panic!("mismatched confirmed_intent binary must fail closed") },
    )
    .await
    .unwrap();
    assert!(matches!(out, ReconcileOutcome::WaitForMiniPresence(_)));
    assert_eq!(mini_calls.load(Ordering::SeqCst), 1);

    // 4d. Missing confirmed_intent -> REFUSED.
    db::sql("UPDATE tools SET confirmed_intent = NULL WHERE id = ?1")
        .unwrap()
        .bind(tool.id)
        .update()
        .await
        .unwrap();
    let out = reconcile_products(
        &gateway,
        &db_path,
        Some(COMMIT_4),
        &insp_4,
        &[SigningProduct::DarwinTechnician],
        fast_timeouts(),
        || async { Ok(true) },
        |_, _| async { panic!("missing confirmed_intent must fail closed") },
    )
    .await
    .unwrap();
    assert!(matches!(out, ReconcileOutcome::WaitForMiniPresence(_)));
    assert_eq!(mini_calls.load(Ordering::SeqCst), 1);

    // 5. Rollback Case 2 (post-migration signed worker): mini is confirmed on signed COMMIT_2,
    //    then fails swapping to COMMIT_3 (status="failed", desired=COMMIT_3,
    //    confirmed_agent_binary() is None) -> mini still signs fix release COMMIT_4 (N+1)!
    tools::set_intent(
        tool.id,
        Some(COMMIT_2),
        None,
        Some(&signed_release_2),
        "installed",
        Utc::now(),
    )
    .await
    .unwrap();
    tools::set_installed(
        tool.id,
        Some(COMMIT_2),
        Some(retained_2.binary_sha256().as_str()),
        Utc::now(),
    )
    .await
    .unwrap();
    let failed_3_release = tools::Release {
        url: format!(
            "https://gateway.orbit/api/v1/gateway/agent-assets/{COMMIT_3}/download?platform=darwin-arm64"
        ),
        sha256: "d".repeat(64),
        source: "orbit-agent".into(),
        unit: None,
        manifest: None,
    };
    tools::set_intent(
        tool.id,
        Some(COMMIT_3),
        None,
        Some(&failed_3_release),
        "updating",
        Utc::now(),
    )
    .await
    .unwrap();
    tools::set_failed(
        tool.id,
        "update",
        "tool.agent_health_check_failed",
        Utc::now(),
    )
    .await
    .unwrap();
    let rolled_back_signed = tools::get(tool.id).await.unwrap().unwrap();
    assert_eq!(rolled_back_signed.status, "failed");
    assert_eq!(
        rolled_back_signed.desired_version.as_deref(),
        Some(COMMIT_3)
    );
    assert!(rolled_back_signed.confirmed_agent_binary().is_none());

    let out = reconcile_products(
        &gateway,
        &db_path,
        Some(COMMIT_4),
        &insp_4,
        &[SigningProduct::DarwinTechnician],
        fast_timeouts(),
        || async { Ok(true) },
        |_, dir| {
            let bytes = tech_zip_4.clone();
            let dir = dir.to_path_buf();
            async move { Ok(write_downloaded_zip(&dir, &bytes)) }
        },
    )
    .await
    .unwrap();
    assert_eq!(out, ReconcileOutcome::RecheckFleet);
    assert_eq!(mini_calls.load(Ordering::SeqCst), 2);
}

#[test]
fn unsigned_zip_verification_enforces_bundle_icon_for_commander_and_station() {
    let expected_cef = SignedCefRuntimeBinding::for_pinned(
        Sha256Hex::parse("a1b2c3d4e5f60718293a4b5c6d7e8f90a1b2c3d4e5f60718293a4b5c6d7e8f90")
            .unwrap(),
        orbit_proto::macos_signing::MIN_CEF_SIGNED_ZIP_BYTES,
    )
    .unwrap();
    let pin = Some((
        expected_cef.cef_version.as_str(),
        expected_cef.archive_sha256.as_str(),
        expected_cef.archive_bytes,
    ));

    // Commander accepts both `Conn` and `Conn.icns` when non-empty `Conn.icns` is present.
    let ok_default =
        make_commander_inner_zip("0.8.0", COMMIT_1, pin, CommanderBundleOpts::default());
    verify_commander_unsigned_zip(&ok_default, "0.8.0", COMMIT_1, &expected_cef)
        .expect("default Commander bundle with Conn icon should pass");

    let ok_suffix = make_commander_inner_zip(
        "0.8.0",
        COMMIT_1,
        pin,
        CommanderBundleOpts {
            icon_plist_override: Some("Conn.icns".into()),
            ..CommanderBundleOpts::default()
        },
    );
    verify_commander_unsigned_zip(&ok_suffix, "0.8.0", COMMIT_1, &expected_cef)
        .expect("Commander bundle with Conn.icns suffix should pass");

    for (label, opts) in [
        (
            "missing CFBundleIconFile",
            CommanderBundleOpts {
                omit_icon_plist_key: true,
                ..CommanderBundleOpts::default()
            },
        ),
        (
            "wrong CFBundleIconFile",
            CommanderBundleOpts {
                icon_plist_override: Some("AppIcon".into()),
                ..CommanderBundleOpts::default()
            },
        ),
        (
            "missing Conn.icns",
            CommanderBundleOpts {
                omit_icon_file: true,
                ..CommanderBundleOpts::default()
            },
        ),
        (
            "empty Conn.icns",
            CommanderBundleOpts {
                empty_icon_file: true,
                ..CommanderBundleOpts::default()
            },
        ),
        (
            "legacy CFBundleName",
            CommanderBundleOpts {
                cf_bundle_name_override: Some("Conn GPUI"),
                ..CommanderBundleOpts::default()
            },
        ),
        (
            "dev CFBundleDisplayName",
            CommanderBundleOpts {
                cf_bundle_display_name_override: Some("Commander Dev"),
                ..CommanderBundleOpts::default()
            },
        ),
    ] {
        let zip = make_commander_inner_zip("0.8.0", COMMIT_1, pin, opts);
        let err =
            verify_commander_unsigned_zip(&zip, "0.8.0", COMMIT_1, &expected_cef).expect_err(label);
        assert!(
            matches!(err, SignError::PolicyViolation(_)),
            "{label}: expected PolicyViolation, got {err:?}"
        );
    }

    for opts in [
        CommanderBundleOpts {
            bundle_name_override: Some("Commander Dev.app"),
            ..Default::default()
        },
        CommanderBundleOpts {
            bundle_name_override: Some("Conn.app"),
            ..Default::default()
        },
        CommanderBundleOpts {
            harmonized: true,
            nested_cef_host: true,
            legacy_host_path: true,
            ..Default::default()
        },
        CommanderBundleOpts {
            harmonized: true,
            nested_cef_host: true,
            cef_host_identifier_override: Some("com.nckrtl.conn.cef-host"),
            ..Default::default()
        },
        CommanderBundleOpts {
            harmonized: true,
            nested_cef_host: true,
            different_cef_renderer: true,
            ..Default::default()
        },
    ] {
        let zip = make_commander_inner_zip("0.8.0", COMMIT_1, pin, opts);
        assert!(verify_commander_unsigned_zip(&zip, "0.8.0", COMMIT_1, &expected_cef).is_err());
    }
    let legacy = make_commander_inner_zip(
        "0.8.0",
        COMMIT_1,
        pin,
        CommanderBundleOpts {
            bundle_name_override: Some("Conn GPUI.app"),
            cf_bundle_name_override: Some("Conn GPUI"),
            cf_bundle_display_name_override: Some("Conn GPUI"),
            ..Default::default()
        },
    );
    let (identity, _) =
        verify_commander_unsigned_zip(&legacy, "0.8.0", COMMIT_1, &expected_cef).unwrap();
    assert_eq!(identity.bundle_id(), "com.nckrtl.conn");
    for &layout in ApprovedBundle::ConnGpui.helper_layouts() {
        let zip = make_commander_inner_zip(
            "0.8.0",
            COMMIT_1,
            pin,
            CommanderBundleOpts {
                harmonized: true,
                nested_cef_host: layout.contains(&ApprovedHelper::ConnCefHost),
                panel_service: layout.contains(&ApprovedHelper::ConnPanelService),
                ..Default::default()
            },
        );
        let (identity, helpers) =
            verify_commander_unsigned_zip(&zip, "0.8.0", COMMIT_1, &expected_cef).unwrap();
        assert_eq!(identity.bundle_id(), "dev.hardimpact.conn");
        assert_eq!(helpers, layout);
    }

    // Station outer ZIP refuses manifest lacking non-empty `Contents/Resources/AppIcon.icns`.
    let dir = tempfile::tempdir().unwrap();
    let manifest_no_icon = json!({
        "schema": 1,
        "kind": "conn-server-macos-arm64-unsigned",
        "version": "0.8.0",
        "tag": null,
        "commit": COMMIT_1,
        "repository": APPROVED_REPOSITORY,
        "run": {"id": "4100", "attempt": "1"},
        "zip": {
            "name": "conn-server-0.8.0-macos-arm64-unsigned.zip",
            "sha256": sha256_hex(UNSIGNED_STATION_ZIP).as_str(),
            "bytes": UNSIGNED_STATION_ZIP.len(),
        },
        "bundle": {
            "identifier": "com.nckrtl.conn-server",
            "shortVersion": "0.8.0",
            "build": "1",
            "commit": COMMIT_1,
        },
        "entries": [
            {
                "path": "Conn Server.app/Contents/Info.plist",
                "type": "file",
                "mode": 0o644,
                "size": 128,
                "sha256": sha256_hex(b"plist").as_str(),
            }
        ],
    })
    .to_string()
    .into_bytes();
    let outer_no_icon = make_outer_zip(&[
        (
            "conn-server-0.8.0-macos-arm64-unsigned.zip",
            UNSIGNED_STATION_ZIP,
            Some(0o100_644),
        ),
        (
            "conn-server-0.8.0-macos-arm64-unsigned.json",
            &manifest_no_icon,
            Some(0o100_644),
        ),
    ]);
    let cand = verified_candidate(
        SigningProduct::AgentStation,
        COMMIT_1,
        4100,
        1,
        9410,
        &outer_no_icon,
    );
    let outer_file = write_downloaded_zip(dir.path(), &outer_no_icon);
    let err = extract_and_bind_artifact_zip(&cand, outer_file.file.path(), None)
        .expect_err("Station manifest without AppIcon.icns must fail");
    assert!(
        matches!(err, SignError::PolicyViolation(_)),
        "expected PolicyViolation, got {err:?}"
    );
}

fn make_orbit_inner_zip(
    version: &str,
    commit: &str,
    include_icon: bool,
    extra_plist_entries: &str,
    extra_macos_entry: Option<&str>,
) -> Vec<u8> {
    let plist = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleIdentifier</key><string>dev.hardimpact.orbit</string>
  <key>CFBundleName</key><string>Orbit</string>
  <key>CFBundleDisplayName</key><string>Orbit</string>
  <key>CFBundleExecutable</key><string>OrbitApp</string>
  <key>CFBundleIconFile</key><string>Orbit</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>{version}</string>
  <key>CFBundleVersion</key><string>{version}</string>
  <key>OrbitAppCommit</key><string>{commit}</string>{extra_plist_entries}
  <key>LSUIElement</key><true/>
  <key>LSMultipleInstancesProhibited</key><true/>
</dict>
</plist>"#
    );
    let mut entries: Vec<(String, Vec<u8>, Option<u32>)> = vec![
        (
            "Orbit.app/Contents/Info.plist".into(),
            plist.into_bytes(),
            Some(0o100_644),
        ),
        (
            "Orbit.app/Contents/MacOS/OrbitApp".into(),
            b"orbit-app-macho".to_vec(),
            Some(0o100_755),
        ),
    ];
    if include_icon {
        entries.push((
            "Orbit.app/Contents/Resources/Orbit.icns".into(),
            b"icns-orbit-icon".to_vec(),
            Some(0o100_644),
        ));
    }
    if let Some(extra) = extra_macos_entry {
        entries.push((
            format!("Orbit.app/Contents/MacOS/{extra}"),
            b"unexpected-helper".to_vec(),
            Some(0o100_755),
        ));
    }
    let refs: Vec<(&str, &[u8], Option<u32>)> = entries
        .iter()
        .map(|(p, d, m)| (p.as_str(), d.as_slice(), *m))
        .collect();
    make_outer_zip(&refs)
}

#[test]
fn helper_free_plist_must_match_the_only_executable_in_the_archive() {
    for (bundle, id, exe) in [
        (ApprovedBundle::Orbit, "dev.hardimpact.orbit", "Orbit"),
        (
            ApprovedBundle::OrbitAgent,
            "dev.hardimpact.orbit.agent",
            "orbit-agent",
        ),
    ] {
        let plist = parse_top_level_plist_values(&format!(
            "<plist><dict><key>CFBundleIdentifier</key><string>{id}</string><key>CFBundleExecutable</key><string>{exe}</string></dict></plist>"
        )).unwrap();
        let identity =
            verify_helper_free_identity(bundle, &plist, &BTreeSet::from([exe.into()])).unwrap();
        assert_eq!(identity.bundle_id(), id);
        assert!(
            verify_helper_free_identity(bundle, &plist, &BTreeSet::from(["OrbitApp".into()]))
                .is_err()
        );
    }
}

#[test]
fn orbit_unsigned_zip_extraction_accepts_valid_and_rejects_policy_violations() {
    let dir = tempfile::tempdir().unwrap();
    let valid_inner = make_orbit_inner_zip("0.1.0", COMMIT_1, true, "", None);
    let valid_outer = make_outer_zip(&[(
        "orbit-0.1.0-macos-arm64-unsigned.zip",
        &valid_inner,
        Some(0o100_644),
    )]);
    let cand = verified_candidate(
        SigningProduct::OrbitApp,
        COMMIT_1,
        4200,
        1,
        9420,
        &valid_outer,
    );
    let outer_file = write_downloaded_zip(dir.path(), &valid_outer);
    let bound = extract_and_bind_artifact_zip(&cand, outer_file.file.path(), None)
        .expect("valid Orbit.app unsigned ZIP must extract and bind");
    assert_eq!(bound.input_bytes, valid_inner.len() as u64);
    assert_eq!(bound.input_sha256, sha256_hex(&valid_inner));

    // Reject missing Orbit.icns, extra Orbit* plist key, and unexpected helper binary.
    for (label, inner) in [
        (
            "missing Orbit.icns",
            make_orbit_inner_zip("0.1.0", COMMIT_1, false, "", None),
        ),
        (
            "extra Orbit* key",
            make_orbit_inner_zip(
                "0.1.0",
                COMMIT_1,
                true,
                "\n  <key>OrbitSmuggled</key><string>bad</string>",
                None,
            ),
        ),
        (
            "unexpected helper in Contents/MacOS",
            make_orbit_inner_zip("0.1.0", COMMIT_1, true, "", Some("orbit-agent")),
        ),
    ] {
        let bad_outer = make_outer_zip(&[(
            "orbit-0.1.0-macos-arm64-unsigned.zip",
            &inner,
            Some(0o100_644),
        )]);
        let bad_cand = verified_candidate(
            SigningProduct::OrbitApp,
            COMMIT_1,
            4201,
            1,
            9421,
            &bad_outer,
        );
        let bad_file = write_downloaded_zip(dir.path(), &bad_outer);
        let err =
            extract_and_bind_artifact_zip(&bad_cand, bad_file.file.path(), None).expect_err(label);
        assert!(
            matches!(err, SignError::PolicyViolation(_)),
            "{label}: expected PolicyViolation, got {err:?}"
        );
    }

    // Reject APFS case-colliding entries inside the unsigned Orbit ZIP before dispatching to mini.
    let colliding_inner = make_orbit_inner_zip("0.1.0", COMMIT_1, true, "", Some("orbitapp"));
    let colliding_outer = make_outer_zip(&[(
        "orbit-0.1.0-macos-arm64-unsigned.zip",
        &colliding_inner,
        Some(0o100_644),
    )]);
    let colliding_cand = verified_candidate(
        SigningProduct::OrbitApp,
        COMMIT_1,
        4202,
        1,
        9422,
        &colliding_outer,
    );
    let colliding_file = write_downloaded_zip(dir.path(), &colliding_outer);
    let err = extract_and_bind_artifact_zip(&colliding_cand, colliding_file.file.path(), None)
        .expect_err("case-colliding OrbitApp/orbitapp entries must be rejected");
    assert!(
        matches!(err, SignError::ArchiveInvalid(_)),
        "expected ArchiveInvalid for case-colliding ZIP entry, got {err:?}"
    );
}

#[test]
fn verify_technician_unsigned_zip_enforces_orbit_agent_policy_and_rejects_tampering() {
    let dir = tempfile::tempdir().unwrap();

    // Valid unsigned Orbit Agent.app ZIP extracts, validates, and binds to ReleaseTarget::OrbitAgent.
    let valid_inner = make_technician_unsigned_zip(COMMIT_1, b"unsigned-orbit-agent-macho");
    let valid_outer = make_technician_outer_zip(COMMIT_1, &valid_inner);
    let cand = verified_candidate(
        SigningProduct::DarwinTechnician,
        COMMIT_1,
        4300,
        1,
        9430,
        &valid_outer,
    );
    let outer_file = write_downloaded_zip(dir.path(), &valid_outer);
    let bound = extract_and_bind_artifact_zip(&cand, outer_file.file.path(), None)
        .expect("valid Orbit Agent.app unsigned ZIP must extract and bind");
    assert_eq!(bound.input_bytes, valid_inner.len() as u64);
    assert_eq!(bound.input_sha256, sha256_hex(&valid_inner));
    match &bound.artifact {
        ApprovedArtifact::App(release) => {
            assert_eq!(release.target(), ReleaseTarget::OrbitAgent);
            assert_eq!(release.release_version(), "0.1.0");
            assert_eq!(release.source_commit(), COMMIT_1);
        }
        other => panic!("expected ApprovedArtifact::App(OrbitAgent), got {other:?}"),
    }

    // Policy violations: extra helper, missing icon, bad icon magic, wrong OrbitAgentCommit,
    // _CodeSignature present, disallowed Orbit* plist key.
    for (label, inner) in [
        (
            "extra helper under Contents/MacOS",
            make_orbit_agent_inner_zip(
                "0.1.0",
                COMMIT_1,
                b"macho",
                true,
                b"icns\x00\x00\x00\x08",
                "",
                &[(
                    "Orbit Agent.app/Contents/MacOS/rogue-helper",
                    b"helper",
                    Some(0o100_755),
                )],
            ),
        ),
        (
            "missing Orbit.icns",
            make_orbit_agent_inner_zip("0.1.0", COMMIT_1, b"macho", false, b"", "", &[]),
        ),
        (
            "bad Orbit.icns magic",
            make_orbit_agent_inner_zip(
                "0.1.0",
                COMMIT_1,
                b"macho",
                true,
                b"BAD!\x00\x00\x00\x08",
                "",
                &[],
            ),
        ),
        (
            "wrong OrbitAgentCommit",
            make_orbit_agent_inner_zip(
                "0.1.0",
                COMMIT_2,
                b"macho",
                true,
                b"icns\x00\x00\x00\x08",
                "",
                &[],
            ),
        ),
        (
            "_CodeSignature present in unsigned bundle",
            make_orbit_agent_inner_zip(
                "0.1.0",
                COMMIT_1,
                b"macho",
                true,
                b"icns\x00\x00\x00\x08",
                "",
                &[(
                    "Orbit Agent.app/Contents/_CodeSignature/CodeResources",
                    b"sig",
                    Some(0o100_644),
                )],
            ),
        ),
        (
            "disallowed Orbit* plist key",
            make_orbit_agent_inner_zip(
                "0.1.0",
                COMMIT_1,
                b"macho",
                true,
                b"icns\x00\x00\x00\x08",
                "\n  <key>OrbitSmuggled</key><string>bad</string>",
                &[],
            ),
        ),
    ] {
        let err = verify_technician_unsigned_zip(&inner, COMMIT_1).expect_err(label);
        assert!(
            matches!(err, SignError::PolicyViolation(_)),
            "{label}: expected PolicyViolation, got {err:?}"
        );
    }

    // Archive structural violations: APFS case-colliding entries and symlinks.
    for (label, inner) in [
        (
            "case-colliding Orbit.icns / orbit.icns",
            make_orbit_agent_inner_zip(
                "0.1.0",
                COMMIT_1,
                b"macho",
                true,
                b"icns\x00\x00\x00\x08",
                "",
                &[(
                    "Orbit Agent.app/Contents/Resources/orbit.icns",
                    b"icns\x00\x00\x00\x08",
                    Some(0o100_644),
                )],
            ),
        ),
        ("symlink entry inside unsigned bundle", {
            let mut inner = make_technician_unsigned_zip(COMMIT_1, b"macho");
            let mut existing =
                zip::ZipArchive::new(std::io::Cursor::new(&inner)).expect("read valid zip");
            let mut rebuilt = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
            for i in 0..existing.len() {
                let entry = existing.by_index(i).expect("entry");
                rebuilt.raw_copy_file(entry).expect("copy entry");
            }
            rebuilt
                .add_symlink(
                    "Orbit Agent.app/Contents/Resources/link",
                    "Orbit.icns",
                    zip::write::SimpleFileOptions::default(),
                )
                .expect("add symlink entry");
            inner = rebuilt.finish().expect("finish zip").into_inner();
            inner
        }),
    ] {
        let err = verify_technician_unsigned_zip(&inner, COMMIT_1).expect_err(label);
        assert!(
            matches!(err, SignError::ArchiveInvalid(_)),
            "{label}: expected ArchiveInvalid, got {err:?}"
        );
    }
}

#[laravel::test(app = crate::app::testing)]
async fn station_fleet_readiness_requires_technician_at_or_descending_from_target_agent_sha(
    app: Application,
) {
    record_serving().await;
    let (_dir, db_path) = private_test_db_dir();
    let gateway = (*state(&app).await).clone();

    let station_zip = make_station_outer_zip("0.9.5", COMMIT_3, 8901, 1, UNSIGNED_STATION_ZIP);
    let station_cand = verified_candidate(
        SigningProduct::AgentStation,
        COMMIT_3,
        8901,
        1,
        9891,
        &station_zip,
    );
    let inspection = SigningInspection {
        branch_head: COMMIT_3.into(),
        main_commits: vec![
            COMMIT_3.into(),
            COMMIT_2.into(),
            COMMIT_1.into(),
            OLD_AGENT.into(),
        ],
        agent_station: ProductDiscovery::Candidate(station_cand.clone()),
        darwin_technician: ProductDiscovery::None,
        commander: ProductDiscovery::None,
        orbit_app: ProductDiscovery::None,
        remote_control: ProductDiscovery::None,
        commander_ios: ProductDiscovery::None,
        annotator: ProductDiscovery::None,
        operator: ProductDiscovery::None,
        operator_ios: ProductDiscovery::None,
        vault: ProductDiscovery::None,
        vault_ios: ProductDiscovery::None,
    };

    // 1. Mini behind `target_agent_sha` (`COMMIT_1` vs `COMMIT_2`) -> WaitForPresence.
    register_mini(
        &gateway,
        true,
        Some(COMMIT_1),
        Some(BINARY_DIGEST_1),
        Some(COMMIT_1),
        Some(BINARY_DIGEST_1),
    )
    .await;
    let behind = check_signing_fleet_ready(
        &gateway,
        &db_path,
        Some(COMMIT_2),
        &inspection,
        &station_cand,
    )
    .await
    .unwrap();
    assert!(
        matches!(
            behind,
            SigningFleetReadiness::WaitForPresence {
                code: "macos_signing.signer_outdated",
                ..
            }
        ),
        "Station must wait while mini Technician is behind target_agent_sha, got {behind:?}"
    );

    let set_mini_technician = |sha: &str, digest: &str| {
        let gateway = gateway.clone();
        let sha = sha.to_owned();
        let digest = digest.to_owned();
        async move {
            let now = Utc::now();
            let tool = tools::find(SIGNING_HOST, tools::AGENT_MANAGER, tools::AGENT_PACKAGE)
                .await
                .unwrap()
                .unwrap();
            let release = tools::Release {
                url: format!(
                    "https://gateway.orbit/api/v1/gateway/agent-assets/{sha}/download?platform=darwin-arm64"
                ),
                sha256: "b".repeat(64),
                source: "orbit-agent".into(),
                unit: None,
                manifest: None,
            };
            tools::set_intent(tool.id, Some(&sha), None, Some(&release), "installed", now)
                .await
                .unwrap();
            tools::set_installed(tool.id, Some(&sha), Some(&digest), now)
                .await
                .unwrap();
            let mut beat = crate::presence::test_beat(SIGNING_HOST);
            beat.version = "0.1.0".into();
            beat.seal_key = "a".repeat(64);
            beat.runtime_version = Some(sha);
            beat.sha256 = Some(digest);
            gateway.presence.test_put(beat, now);
        }
    };

    // 2. Mini reaches `target_agent_sha` (`COMMIT_2`) -> Ready (even though Station is COMMIT_3).
    set_mini_technician(COMMIT_2, BINARY_DIGEST_2).await;
    let exact = check_signing_fleet_ready(
        &gateway,
        &db_path,
        Some(COMMIT_2),
        &inspection,
        &station_cand,
    )
    .await
    .unwrap();
    assert_eq!(exact, SigningFleetReadiness::Ready);

    // 3. Mini descends from `target_agent_sha` on main (`COMMIT_3` descends from `COMMIT_2`) -> Ready.
    set_mini_technician(COMMIT_3, BINARY_DIGEST_2).await;
    let descendant = check_signing_fleet_ready(
        &gateway,
        &db_path,
        Some(COMMIT_2),
        &inspection,
        &station_cand,
    )
    .await
    .unwrap();
    assert_eq!(descendant, SigningFleetReadiness::Ready);
}

const SERVICE_AGENT: &str = include_str!(
    "../../../../../apps/remote-control/resources/dev.hardimpact.orbit.remote-control.plist"
);
const HELPER_AGENT: &str = include_str!(
    "../../../../../apps/remote-control/macos/Resources/dev.hardimpact.orbit.remote-control.helper.plist"
);

fn remote_control_fixture(
    id: &str,
    exe: &str,
    service_agent: &str,
    helper_agent: &str,
) -> (Vec<u8>, Vec<u8>) {
    let info = |id: &str, exe: &str| {
        format!(
            r#"<plist version="1.0"><dict>
<key>CFBundleIdentifier</key><string>{id}</string>
<key>CFBundleExecutable</key><string>{exe}</string>
<key>CFBundlePackageType</key><string>APPL</string>
<key>CFBundleShortVersionString</key><string>0.1.0</string>
</dict></plist>"#
        )
    };
    let outer = info(
        "dev.hardimpact.orbit.remote-control",
        "orbit-remote-control",
    );
    let inner = info(id, exe);
    let payload = make_outer_zip(&[
        (
            "Orbit Remote Control.app/Contents/Info.plist",
            outer.as_bytes(),
            Some(0o100_644),
        ),
        (
            "Orbit Remote Control.app/Contents/MacOS/orbit-remote-control",
            b"service",
            Some(0o100_755),
        ),
        (
            "Orbit Remote Control.app/Contents/Resources/dev.hardimpact.orbit.remote-control.plist",
            service_agent.as_bytes(),
            Some(0o100_644),
        ),
        (
            "Orbit Remote Control.app/Contents/Helpers/Orbit Remote Control Helper.app/Contents/Info.plist",
            inner.as_bytes(),
            Some(0o100_644),
        ),
        (
            "Orbit Remote Control.app/Contents/Helpers/Orbit Remote Control Helper.app/Contents/MacOS/orbit-remote-control-helper",
            b"screen",
            Some(0o100_755),
        ),
        (
            "Orbit Remote Control.app/Contents/Helpers/Orbit Remote Control Helper.app/Contents/Resources/dev.hardimpact.orbit.remote-control.helper.plist",
            helper_agent.as_bytes(),
            Some(0o100_644),
        ),
    ]);
    let zip = make_outer_zip(&[(
        "orbit-remote-control-0.1.0-macos-arm64-unsigned.zip",
        &payload,
        Some(0o100_644),
    )]);
    (payload, zip)
}

#[test]
fn remote_control_binds_verified_zip_and_rejects_station_helper() {
    let dir = tempfile::tempdir().unwrap();
    let id = "dev.hardimpact.orbit.remote-control.helper";
    let exe = "orbit-remote-control-helper";
    let wrong_command = HELPER_AGENT.replace(exe, "ConnScreen");
    let wrong_identity = SERVICE_AGENT.replace(
        "dev.hardimpact.orbit.remote-control",
        "com.nckrtl.conn-server",
    );
    for (id, exe, service, helper, valid) in [
        (id, exe, SERVICE_AGENT, HELPER_AGENT, true),
        (
            "com.nckrtl.conn-screen",
            exe,
            SERVICE_AGENT,
            HELPER_AGENT,
            false,
        ),
        (id, "ConnScreen", SERVICE_AGENT, HELPER_AGENT, false),
        (id, exe, SERVICE_AGENT, wrong_command.as_str(), false),
        (id, exe, wrong_identity.as_str(), HELPER_AGENT, false),
    ] {
        let (payload, zip) = remote_control_fixture(id, exe, service, helper);
        let candidate =
            verified_candidate(SigningProduct::RemoteControl, COMMIT_1, 4200, 1, 9420, &zip);
        let file = write_downloaded_zip(dir.path(), &zip);
        let result = extract_and_bind_artifact_zip(&candidate, file.file.path(), None);
        if valid {
            let bound = result.unwrap();
            assert_eq!(bound.input_sha256, sha256_hex(&payload));
            assert!(
                matches!(bound.artifact, ApprovedArtifact::App(release) if release.target() == ReleaseTarget::RemoteControl)
            );
        } else {
            assert!(matches!(result, Err(SignError::PolicyViolation(_))));
        }
    }
}

#[tokio::test]
async fn remote_control_dispatches_once_and_retains_its_own_signed_zip() {
    let (_dir, db_path) = private_test_db_dir();
    let key = laravel::crypt::Encrypter::generate_key(laravel::crypt::Cipher::Aes256Cbc);
    let calls = Arc::new(AtomicUsize::new(0));
    let agent = make_signing_agent(calls.clone(), Arc::new(Vec::new()));
    let app = crate::app::testing_on(&db_path, &key, agent);
    app.scope(async || {
        crate::app::migrate().await.unwrap();
        record_serving().await;
        let gateway = state(&app).await;
        register_mini_baseline(&gateway).await;
        let (_, zip) = remote_control_fixture(
            "dev.hardimpact.orbit.remote-control.helper",
            "orbit-remote-control-helper",
            SERVICE_AGENT,
            HELPER_AGENT,
        );
        let product = SigningProduct::RemoteControl;
        let inspection = SigningInspection {
            branch_head: COMMIT_1.into(),
            main_commits: vec![COMMIT_1.into(), TRUSTED_BASELINE_SIGNER_COMMIT.into()],
            agent_station: ProductDiscovery::None,
            darwin_technician: ProductDiscovery::None,
            commander: ProductDiscovery::None,
            orbit_app: ProductDiscovery::None,
            remote_control: ProductDiscovery::Candidate(verified_candidate(
                product, COMMIT_1, 4200, 1, 9420, &zip,
            )),
            commander_ios: ProductDiscovery::None,
            annotator: ProductDiscovery::None,
            operator: ProductDiscovery::None,
            operator_ios: ProductDiscovery::None,
            vault: ProductDiscovery::None,
            vault_ios: ProductDiscovery::None,
        };
        for _ in 0..2 {
            reconcile(
                &gateway,
                &db_path,
                Some(TRUSTED_BASELINE_SIGNER_COMMIT),
                &inspection,
                fast_timeouts(),
                || async { Ok(true) },
                |candidate, dir| {
                    assert_eq!(candidate.product, product);
                    let file = write_downloaded_zip(dir, &zip);
                    async move { Ok(file) }
                },
            )
            .await
            .unwrap();
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        let hub = hub_caller(&gateway).await.unwrap();
        let rec = idb::find(
            &hub.idempotency_scope,
            action::MACOS_APP_SIGN,
            &format!("auto:remote-control:{COMMIT_1}"),
        )
        .await
        .unwrap()
        .unwrap();
        let path = retention_storage_root(&db_path)
            .unwrap()
            .join(rec.operation_id.to_string())
            .join("signed.zip");
        assert_eq!(fs::read(path).unwrap(), SIGNED_REMOTE_CONTROL_ZIP);
        let (storage, filename) =
            crate::gateway_release::release_storage::product_artifact(product, COMMIT_1).unwrap();
        assert_eq!(storage.as_str(), "macos/remote-control");
        assert_eq!(filename, "orbit-remote-control-macos-arm64.zip");
    })
    .await;
}

#[test]
fn extract_and_bind_annotator_outer_zip_verifies_sidecar_helpers_and_designkit_bundle() {
    use orbit_gateway_core::macos_signing::ANNOTATOR_REPOSITORY;
    use orbit_proto::macos_signing::ANNOTATOR_HELPERS;

    let build_inner = |version: &str, commit: &str, include_core: bool, include_native: bool| {
        let mut cursor = std::io::Cursor::new(Vec::new());
        let mut zw = zip::ZipWriter::new(&mut cursor);
        let file_opts = zip::write::SimpleFileOptions::default().unix_permissions(0o100_644);
        let exec_opts = zip::write::SimpleFileOptions::default().unix_permissions(0o100_755);
        let plist = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
  <key>CFBundleIdentifier</key><string>com.nckrtl.annotator</string>
  <key>CFBundleName</key><string>Annotator</string>
  <key>CFBundleDisplayName</key><string>Annotator</string>
  <key>CFBundleExecutable</key><string>Annotator</string>
  <key>CFBundleIconFile</key><string>Annotator</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>{version}</string>
  <key>AnnotatorCommit</key><string>{commit}</string>
</dict></plist>"#
        );
        zw.start_file("Annotator.app/Contents/Info.plist", file_opts)
            .unwrap();
        zw.write_all(plist.as_bytes()).unwrap();
        zw.start_file("Annotator.app/Contents/MacOS/Annotator", exec_opts)
            .unwrap();
        zw.write_all(b"annotator-main").unwrap();
        zw.start_file("Annotator.app/Contents/Resources/Annotator.icns", file_opts)
            .unwrap();
        zw.write_all(b"icns-annotator").unwrap();
        zw.start_file(
            "Annotator.app/Contents/Resources/DesignKit_DesignKit.bundle/Assets.car",
            file_opts,
        )
        .unwrap();
        zw.write_all(b"BOMStore").unwrap();
        if include_core {
            zw.start_file("Annotator.app/Contents/Resources/annotator-core", exec_opts)
                .unwrap();
            zw.write_all(b"annotator-core").unwrap();
        }
        if include_native {
            let native_plist = r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
  <key>CFBundleIdentifier</key><string>com.nckrtl.annotator.native</string>
  <key>CFBundleExecutable</key><string>annotator-native</string>
  <key>CFBundlePackageType</key><string>APPL</string>
</dict></plist>"#;
            zw.start_file(
                "Annotator.app/Contents/Helpers/AnnotatorNative.app/Contents/Info.plist",
                file_opts,
            )
            .unwrap();
            zw.write_all(native_plist.as_bytes()).unwrap();
            zw.start_file(
                "Annotator.app/Contents/Helpers/AnnotatorNative.app/Contents/MacOS/annotator-native",
                exec_opts,
            )
            .unwrap();
            zw.write_all(b"annotator-native").unwrap();
            zw.start_file(
                "Annotator.app/Contents/Helpers/AnnotatorNative.app/Contents/Resources/Annotator.icns",
                file_opts,
            )
            .unwrap();
            zw.write_all(b"icns-annotator").unwrap();
        }
        zw.finish().unwrap();
        cursor.into_inner()
    };

    let build_outer = |zip_name: &str, inner_bytes: &[u8], sha_line: &str| {
        let mut tmp = tempfile::NamedTempFile::new().unwrap();
        let mut zw = zip::ZipWriter::new(tmp.as_file_mut());
        let opts = zip::write::SimpleFileOptions::default().unix_permissions(0o100_644);
        zw.start_file(zip_name, opts).unwrap();
        zw.write_all(inner_bytes).unwrap();
        zw.start_file(format!("{zip_name}.sha256"), opts).unwrap();
        zw.write_all(sha_line.as_bytes()).unwrap();
        zw.finish().unwrap();
        tmp
    };

    let candidate = |repo: &str| VerifiedCiSigningInput {
        product: SigningProduct::Annotator,
        repository: repo.to_owned(),
        repository_id: 999_111,
        source_commit: COMMIT_1.to_owned(),
        workflow_path: ".github/workflows/ci.yml".to_owned(),
        run_id: 77_001,
        run_number: 42,
        run_attempt: 1,
        producer_job_id: 1,
        producer_job_name: SigningProduct::Annotator.contract().build_job.to_owned(),
        attest_job_id: 2,
        attest_job_name: SigningProduct::Annotator.contract().attest_job.to_owned(),
        verify_job_id: 3,
        verify_job_name: SigningProduct::Annotator.contract().verify_job.to_owned(),
        checks_verdict_job_id: 4,
        required_checks_job_id: 5,
        artifact_id: 55_001,
        artifact_name: "apple-signing-verified-annotator-darwin-arm64-77001-1".to_owned(),
        artifact_size_bytes: 1024,
        artifact_digest_sha256: Sha256Hex::parse(&"a".repeat(64)).unwrap(),
        artifact_created_at: Utc::now(),
        artifact_updated_at: Utc::now(),
    };

    let zip_name = "annotator-0.1.0-macos-arm64-unsigned.zip";
    let inner = build_inner("0.1.0", COMMIT_1, true, true);
    let inner_sha = HEXLOWER.encode(&Sha256::digest(&inner));
    let outer = build_outer(zip_name, &inner, &format!("{inner_sha}  {zip_name}\n"));

    let bound = extract_and_bind_artifact_zip(&candidate(ANNOTATOR_REPOSITORY), outer.path(), None)
        .expect("valid Annotator outer ZIP + .sha256 must bind");
    assert_eq!(bound.artifact.repository(), ANNOTATOR_REPOSITORY);
    assert_eq!(bound.artifact.policy_id(), "annotator");
    assert_eq!(bound.artifact.release_version(), Some("0.1.0"));
    assert_eq!(bound.input_sha256.as_str(), inner_sha);
    match &bound.artifact {
        ApprovedArtifact::App(rel) => {
            assert_eq!(rel.target(), ReleaseTarget::Annotator);
            assert_eq!(rel.helpers(), ANNOTATOR_HELPERS);
        }
        other => panic!("expected App artifact, got {other:?}"),
    }

    // Wrong repository on candidate is rejected fail-closed.
    assert!(
        extract_and_bind_artifact_zip(&candidate(APPROVED_REPOSITORY), outer.path(), None).is_err()
    );

    // Tampered .sha256 sidecar digest is rejected fail-closed.
    let bad_sha = build_outer(
        zip_name,
        &inner,
        &format!("{}  {zip_name}\n", "0".repeat(64)),
    );
    assert!(
        extract_and_bind_artifact_zip(&candidate(ANNOTATOR_REPOSITORY), bad_sha.path(), None)
            .is_err()
    );

    // Missing annotator-core or AnnotatorNative.app is rejected fail-closed.
    for (core, native) in [(false, true), (true, false)] {
        let broken_inner = build_inner("0.1.0", COMMIT_1, core, native);
        let broken_sha = HEXLOWER.encode(&Sha256::digest(&broken_inner));
        let broken_outer = build_outer(
            zip_name,
            &broken_inner,
            &format!("{broken_sha}  {zip_name}\n"),
        );
        assert!(
            extract_and_bind_artifact_zip(
                &candidate(ANNOTATOR_REPOSITORY),
                broken_outer.path(),
                None
            )
            .is_err(),
            "missing helper (core={core}, native={native}) must fail"
        );
    }

    assert_eq!(
        external_signing_groups(),
        vec![
            (ANNOTATOR_REPOSITORY, vec![SigningProduct::Annotator]),
            (
                orbit_gateway_core::macos_signing::OPERATOR_REPOSITORY,
                vec![SigningProduct::Operator],
            ),
            (
                orbit_gateway_core::macos_signing::VAULT_REPOSITORY,
                vec![SigningProduct::Vault],
            ),
        ]
    );
}

#[test]
fn extract_and_bind_operator_outer_zip_verifies_sidecar_helpers_and_symlinks() {
    use orbit_gateway_core::macos_signing::OPERATOR_REPOSITORY;
    use orbit_proto::macos_signing::OPERATOR_HELPERS;

    let build_inner = |version: &str,
                       commit: &str,
                       include_native: bool,
                       include_stt: bool,
                       extra_symlink: Option<(&str, &str)>| {
        let mut cursor = std::io::Cursor::new(Vec::new());
        let mut zw = zip::ZipWriter::new(&mut cursor);
        let dir_opts = zip::write::SimpleFileOptions::default().unix_permissions(0o040_755);
        let file_opts = zip::write::SimpleFileOptions::default().unix_permissions(0o100_644);
        let exec_opts = zip::write::SimpleFileOptions::default().unix_permissions(0o100_755);
        let link_opts = zip::write::SimpleFileOptions::default().unix_permissions(0o120_755);

        let plist = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
  <key>CFBundleIdentifier</key><string>com.nckrtl.operator</string>
  <key>CFBundleName</key><string>Operator</string>
  <key>CFBundleDisplayName</key><string>Operator</string>
  <key>CFBundleExecutable</key><string>operator</string>
  <key>CFBundleIconFile</key><string>icon</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>{version}</string>
  <key>OperatorCommit</key><string>{commit}</string>
  <key>OperatorBuildDate</key><string>2026-12-22</string>
</dict></plist>"#
        );
        zw.start_file("Operator.app/Contents/Info.plist", file_opts)
            .unwrap();
        zw.write_all(plist.as_bytes()).unwrap();
        zw.start_file("Operator.app/Contents/MacOS/operator", exec_opts)
            .unwrap();
        zw.write_all(b"operator-main").unwrap();
        zw.start_file("Operator.app/Contents/Resources/icon.icns", file_opts)
            .unwrap();
        zw.write_all(b"icns-operator").unwrap();
        zw.start_file(
            "Operator.app/Contents/Resources/DesignKit_DesignKit.bundle/Assets.car",
            file_opts,
        )
        .unwrap();
        zw.write_all(b"BOMStore").unwrap();

        if include_native {
            let native_plist = r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
  <key>CFBundleIdentifier</key><string>com.nckrtl.operator.native</string>
  <key>CFBundleExecutable</key><string>operator-native</string>
  <key>CFBundlePackageType</key><string>APPL</string>
</dict></plist>"#;
            zw.start_file(
                "Operator.app/Contents/Helpers/OperatorNative.app/Contents/Info.plist",
                file_opts,
            )
            .unwrap();
            zw.write_all(native_plist.as_bytes()).unwrap();
            zw.start_file(
                "Operator.app/Contents/Helpers/OperatorNative.app/Contents/MacOS/operator-native",
                exec_opts,
            )
            .unwrap();
            zw.write_all(b"operator-native").unwrap();
            zw.add_directory(
                "Operator.app/Contents/Helpers/OperatorNative.app/Contents/Resources/silero-vad/",
                dir_opts,
            )
            .unwrap();
            zw.start_file(
                "Operator.app/Contents/Helpers/OperatorNative.app/Contents/Resources/silero-vad/LICENSE",
                file_opts,
            )
            .unwrap();
            zw.write_all(b"MIT").unwrap();
            zw.start_file(
                "Operator.app/Contents/Helpers/OperatorNative.app/Contents/Resources/OperatorNative_OperatorNative.bundle/Info.plist",
                file_opts,
            )
            .unwrap();
            zw.write_all(b"<plist version=\"1.0\"><dict/></plist>")
                .unwrap();
            zw.add_symlink(
                "Operator.app/Contents/Helpers/OperatorNative.app/Contents/MacOS/silero-vad",
                "../Resources/silero-vad",
                link_opts,
            )
            .unwrap();
        }
        if include_stt {
            let stt_plist = r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
  <key>CFBundleIdentifier</key><string>com.nckrtl.operator.whisper</string>
  <key>CFBundleExecutable</key><string>operator-stt</string>
  <key>CFBundlePackageType</key><string>APPL</string>
</dict></plist>"#;
            zw.start_file(
                "Operator.app/Contents/Helpers/OperatorSTT.app/Contents/Info.plist",
                file_opts,
            )
            .unwrap();
            zw.write_all(stt_plist.as_bytes()).unwrap();
            zw.start_file(
                "Operator.app/Contents/Helpers/OperatorSTT.app/Contents/MacOS/operator-stt",
                exec_opts,
            )
            .unwrap();
            zw.write_all(b"operator-stt").unwrap();
            zw.add_directory(
                "Operator.app/Contents/Helpers/OperatorSTT.app/Contents/Resources/silero-vad/",
                dir_opts,
            )
            .unwrap();
            zw.start_file(
                "Operator.app/Contents/Helpers/OperatorSTT.app/Contents/Resources/silero-vad/LICENSE",
                file_opts,
            )
            .unwrap();
            zw.write_all(b"MIT").unwrap();
            for name in [
                "mlx.metallib",
                "cohere-kernels.metallib",
                "gemma-kernels.metallib",
            ] {
                zw.start_file(
                    format!(
                        "Operator.app/Contents/Helpers/OperatorSTT.app/Contents/Resources/{name}"
                    ),
                    file_opts,
                )
                .unwrap();
                zw.write_all(b"MTLB").unwrap();
            }
            for name in [
                "silero-vad",
                "mlx.metallib",
                "cohere-kernels.metallib",
                "gemma-kernels.metallib",
            ] {
                zw.add_symlink(
                    format!("Operator.app/Contents/Helpers/OperatorSTT.app/Contents/MacOS/{name}"),
                    format!("../Resources/{name}"),
                    link_opts,
                )
                .unwrap();
            }
        }
        if let Some((link_path, link_target)) = extra_symlink {
            zw.add_symlink(link_path, link_target, link_opts).unwrap();
        }
        zw.finish().unwrap();
        cursor.into_inner()
    };

    let build_outer = |zip_name: &str, inner_bytes: &[u8], sha_line: &str| {
        let mut tmp = tempfile::NamedTempFile::new().unwrap();
        let mut zw = zip::ZipWriter::new(tmp.as_file_mut());
        let opts = zip::write::SimpleFileOptions::default().unix_permissions(0o100_644);
        zw.start_file(zip_name, opts).unwrap();
        zw.write_all(inner_bytes).unwrap();
        zw.start_file(format!("{zip_name}.sha256"), opts).unwrap();
        zw.write_all(sha_line.as_bytes()).unwrap();
        zw.finish().unwrap();
        tmp
    };

    let candidate = |repo: &str| VerifiedCiSigningInput {
        product: SigningProduct::Operator,
        repository: repo.to_owned(),
        repository_id: 888_222,
        source_commit: COMMIT_1.to_owned(),
        workflow_path: ".github/workflows/ci.yml".to_owned(),
        run_id: 88_001,
        run_number: 51,
        run_attempt: 1,
        producer_job_id: 1,
        producer_job_name: SigningProduct::Operator.contract().build_job.to_owned(),
        attest_job_id: 2,
        attest_job_name: SigningProduct::Operator.contract().attest_job.to_owned(),
        verify_job_id: 3,
        verify_job_name: SigningProduct::Operator.contract().verify_job.to_owned(),
        checks_verdict_job_id: 4,
        required_checks_job_id: 5,
        artifact_id: 66_001,
        artifact_name: "apple-signing-verified-operator-darwin-arm64-88001-1".to_owned(),
        artifact_size_bytes: 2048,
        artifact_digest_sha256: Sha256Hex::parse(&"b".repeat(64)).unwrap(),
        artifact_created_at: Utc::now(),
        artifact_updated_at: Utc::now(),
    };

    let zip_name = "operator-0.1.0-macos-arm64-unsigned.zip";
    let inner = build_inner("0.1.0", COMMIT_1, true, true, None);
    let inner_sha = HEXLOWER.encode(&Sha256::digest(&inner));
    let outer = build_outer(zip_name, &inner, &format!("{inner_sha}  {zip_name}\n"));

    let bound = extract_and_bind_artifact_zip(&candidate(OPERATOR_REPOSITORY), outer.path(), None)
        .expect("valid Operator outer ZIP + .sha256 must bind");
    assert_eq!(bound.artifact.repository(), OPERATOR_REPOSITORY);
    assert_eq!(bound.artifact.policy_id(), "operator");
    assert_eq!(bound.artifact.release_version(), Some("0.1.0"));
    assert_eq!(bound.input_sha256.as_str(), inner_sha);
    match &bound.artifact {
        ApprovedArtifact::App(rel) => {
            assert_eq!(rel.target(), ReleaseTarget::Operator);
            assert_eq!(rel.helpers(), OPERATOR_HELPERS);
        }
        other => panic!("expected App artifact, got {other:?}"),
    }

    // Wrong repository on candidate is rejected fail-closed.
    assert!(
        extract_and_bind_artifact_zip(&candidate(APPROVED_REPOSITORY), outer.path(), None).is_err()
    );

    // Tampered .sha256 sidecar digest is rejected fail-closed.
    let bad_sha = build_outer(
        zip_name,
        &inner,
        &format!("{}  {zip_name}\n", "0".repeat(64)),
    );
    assert!(
        extract_and_bind_artifact_zip(&candidate(OPERATOR_REPOSITORY), bad_sha.path(), None)
            .is_err()
    );

    // Missing helper, escaping symlink, absolute symlink, or outer symlink all fail closed.
    for (label, broken_inner) in [
        (
            "missing OperatorNative.app",
            build_inner("0.1.0", COMMIT_1, false, true, None),
        ),
        (
            "missing OperatorSTT.app",
            build_inner("0.1.0", COMMIT_1, true, false, None),
        ),
        (
            "escaping helper symlink",
            build_inner(
                "0.1.0",
                COMMIT_1,
                true,
                true,
                Some((
                    "Operator.app/Contents/Helpers/OperatorSTT.app/Contents/MacOS/escape",
                    "../../etc/passwd",
                )),
            ),
        ),
        (
            "absolute helper symlink",
            build_inner(
                "0.1.0",
                COMMIT_1,
                true,
                true,
                Some((
                    "Operator.app/Contents/Helpers/OperatorSTT.app/Contents/MacOS/abs",
                    "/etc/passwd",
                )),
            ),
        ),
        (
            "outer Contents/MacOS symlink",
            build_inner(
                "0.1.0",
                COMMIT_1,
                true,
                true,
                Some((
                    "Operator.app/Contents/MacOS/icon.icns",
                    "../Resources/icon.icns",
                )),
            ),
        ),
        (
            "dangling helper symlink",
            build_inner(
                "0.1.0",
                COMMIT_1,
                true,
                true,
                Some((
                    "Operator.app/Contents/Helpers/OperatorSTT.app/Contents/MacOS/missing.metallib",
                    "../Resources/missing.metallib",
                )),
            ),
        ),
    ] {
        let broken_sha = HEXLOWER.encode(&Sha256::digest(&broken_inner));
        let broken_outer = build_outer(
            zip_name,
            &broken_inner,
            &format!("{broken_sha}  {zip_name}\n"),
        );
        assert!(
            extract_and_bind_artifact_zip(
                &candidate(OPERATOR_REPOSITORY),
                broken_outer.path(),
                None
            )
            .is_err(),
            "{label} must fail closed"
        );
    }
}

#[test]
fn extract_and_bind_vault_outer_zip_verifies_sidecar_helpers_appex_and_launch_agent() {
    use orbit_gateway_core::macos_signing::VAULT_REPOSITORY;
    use orbit_proto::macos_signing::{
        VAULT_CONNECTED_APPS_LAUNCH_AGENT_PATH, VAULT_HELPERS, VAULT_MAC_AUTOFILL_BUNDLE_PATH,
        VAULT_SAFARI_MAC_BUNDLE_PATH,
    };

    let build_inner = |version: &str,
                       commit: &str,
                       keychain_group: &str,
                       extra_file: Option<(&str, &[u8])>,
                       extra_symlink: Option<(&str, &str)>,
                       launch_agent_override: Option<&str>| {
        let mut cursor = std::io::Cursor::new(Vec::new());
        let mut zw = zip::ZipWriter::new(&mut cursor);
        let dir_opts = zip::write::SimpleFileOptions::default().unix_permissions(0o040_755);
        let file_opts = zip::write::SimpleFileOptions::default().unix_permissions(0o100_644);
        let exec_opts = zip::write::SimpleFileOptions::default().unix_permissions(0o100_755);
        let link_opts = zip::write::SimpleFileOptions::default().unix_permissions(0o120_755);

        let outer_plist = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>CFBundleIdentifier</key><string>com.nckrtl.vault.mac</string>
  <key>CFBundleExecutable</key><string>Vault</string>
  <key>CFBundleName</key><string>Vault</string>
  <key>CFBundleDisplayName</key><string>Vault</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>{version}</string>
  <key>CFBundleVersion</key><string>1</string>
  <key>CFBundleIconFile</key><string>Vault</string>
  <key>VaultCommit</key><string>{commit}</string>
  <key>VaultAppGroup</key><string>group.com.nckrtl.vault</string>
  <key>VaultKeychainGroup</key><string>{keychain_group}</string>
</dict></plist>"#
        );
        let autofill_plist = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>CFBundleIdentifier</key><string>com.nckrtl.vault.mac.autofill</string>
  <key>CFBundleExecutable</key><string>VaultMacAutoFill</string>
  <key>CFBundlePackageType</key><string>XPC!</string>
  <key>CFBundleShortVersionString</key><string>{version}</string>
  <key>VaultKeychainGroup</key><string>9SVJ4SYB9B.com.nckrtl.vault.shared</string>
  <key>NSExtension</key><dict>
    <key>NSExtensionPointIdentifier</key><string>com.apple.authentication-services-credential-provider-ui</string>
  </dict>
</dict></plist>"#
        );
        let safari_plist = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>CFBundleIdentifier</key><string>com.nckrtl.vault.mac.safari</string>
  <key>CFBundleExecutable</key><string>VaultSafariMac</string>
  <key>CFBundlePackageType</key><string>XPC!</string>
  <key>CFBundleShortVersionString</key><string>{version}</string>
  <key>NSExtension</key><dict>
    <key>NSExtensionPointIdentifier</key><string>com.apple.Safari.web-extension</string>
  </dict>
</dict></plist>"#
        );
        let launch_agent = launch_agent_override.unwrap_or(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>Label</key><string>group.com.nckrtl.vault.connected-apps</string>
  <key>BundleProgram</key><string>Contents/MacOS/Vault</string>
  <key>ProgramArguments</key><array><string>Vault</string><string>--connected-apps-agent</string></array>
  <key>MachServices</key><dict><key>group.com.nckrtl.vault.connected-apps</key><true/></dict>
</dict></plist>"#,
        );

        zw.add_directory("Vault.app/", dir_opts).unwrap();
        zw.add_directory("Vault.app/Contents/", dir_opts).unwrap();
        zw.add_directory("Vault.app/Contents/MacOS/", dir_opts)
            .unwrap();
        zw.add_directory("Vault.app/Contents/Resources/", dir_opts)
            .unwrap();
        zw.add_directory("Vault.app/Contents/Frameworks/", dir_opts)
            .unwrap();
        zw.add_directory("Vault.app/Contents/Helpers/", dir_opts)
            .unwrap();
        zw.add_directory("Vault.app/Contents/PlugIns/", dir_opts)
            .unwrap();
        zw.add_directory("Vault.app/Contents/Library/", dir_opts)
            .unwrap();
        zw.add_directory("Vault.app/Contents/Library/LaunchAgents/", dir_opts)
            .unwrap();

        zw.start_file("Vault.app/Contents/Info.plist", file_opts)
            .unwrap();
        std::io::Write::write_all(&mut zw, outer_plist.as_bytes()).unwrap();
        zw.start_file("Vault.app/Contents/MacOS/Vault", exec_opts)
            .unwrap();
        std::io::Write::write_all(&mut zw, b"vault-bin").unwrap();
        zw.start_file("Vault.app/Contents/Resources/Vault.icns", file_opts)
            .unwrap();
        std::io::Write::write_all(&mut zw, b"icns-payload").unwrap();
        zw.start_file(
            "Vault.app/Contents/Frameworks/libvault_ssh_bridge.dylib",
            exec_opts,
        )
        .unwrap();
        std::io::Write::write_all(&mut zw, b"ssh-dylib").unwrap();
        zw.start_file("Vault.app/Contents/Helpers/VaultChromeBridge", exec_opts)
            .unwrap();
        std::io::Write::write_all(&mut zw, b"chrome-bridge").unwrap();
        zw.start_file(
            format!("Vault.app/{VAULT_CONNECTED_APPS_LAUNCH_AGENT_PATH}"),
            file_opts,
        )
        .unwrap();
        std::io::Write::write_all(&mut zw, launch_agent.as_bytes()).unwrap();

        zw.add_directory(
            format!("Vault.app/{VAULT_MAC_AUTOFILL_BUNDLE_PATH}/"),
            dir_opts,
        )
        .unwrap();
        zw.add_directory(
            format!("Vault.app/{VAULT_MAC_AUTOFILL_BUNDLE_PATH}/Contents/"),
            dir_opts,
        )
        .unwrap();
        zw.add_directory(
            format!("Vault.app/{VAULT_MAC_AUTOFILL_BUNDLE_PATH}/Contents/MacOS/"),
            dir_opts,
        )
        .unwrap();
        zw.start_file(
            format!("Vault.app/{VAULT_MAC_AUTOFILL_BUNDLE_PATH}/Contents/Info.plist"),
            file_opts,
        )
        .unwrap();
        std::io::Write::write_all(&mut zw, autofill_plist.as_bytes()).unwrap();
        zw.start_file(
            format!("Vault.app/{VAULT_MAC_AUTOFILL_BUNDLE_PATH}/Contents/MacOS/VaultMacAutoFill"),
            exec_opts,
        )
        .unwrap();
        std::io::Write::write_all(&mut zw, b"autofill-bin").unwrap();

        zw.add_directory(
            format!("Vault.app/{VAULT_SAFARI_MAC_BUNDLE_PATH}/"),
            dir_opts,
        )
        .unwrap();
        zw.add_directory(
            format!("Vault.app/{VAULT_SAFARI_MAC_BUNDLE_PATH}/Contents/"),
            dir_opts,
        )
        .unwrap();
        zw.add_directory(
            format!("Vault.app/{VAULT_SAFARI_MAC_BUNDLE_PATH}/Contents/MacOS/"),
            dir_opts,
        )
        .unwrap();
        zw.add_directory(
            format!("Vault.app/{VAULT_SAFARI_MAC_BUNDLE_PATH}/Contents/Resources/"),
            dir_opts,
        )
        .unwrap();
        zw.start_file(
            format!("Vault.app/{VAULT_SAFARI_MAC_BUNDLE_PATH}/Contents/Info.plist"),
            file_opts,
        )
        .unwrap();
        std::io::Write::write_all(&mut zw, safari_plist.as_bytes()).unwrap();
        zw.start_file(
            format!("Vault.app/{VAULT_SAFARI_MAC_BUNDLE_PATH}/Contents/MacOS/VaultSafariMac"),
            exec_opts,
        )
        .unwrap();
        std::io::Write::write_all(&mut zw, b"safari-bin").unwrap();
        for js in [
            "background.js",
            "content.js",
            "inline.js",
            "picker.js",
            "setup.js",
        ] {
            zw.start_file(
                format!("Vault.app/{VAULT_SAFARI_MAC_BUNDLE_PATH}/Contents/Resources/{js}"),
                file_opts,
            )
            .unwrap();
            std::io::Write::write_all(&mut zw, b"console.log(1);").unwrap();
        }

        if let Some((path, data)) = extra_file {
            zw.start_file(path, file_opts).unwrap();
            std::io::Write::write_all(&mut zw, data).unwrap();
        }
        if let Some((path, target)) = extra_symlink {
            zw.start_file(path, link_opts).unwrap();
            std::io::Write::write_all(&mut zw, target.as_bytes()).unwrap();
        }
        zw.finish().unwrap();
        cursor.into_inner()
    };

    let build_outer = |zip_name: &str, inner_bytes: &[u8], sidecar: &str| {
        let mut cursor = std::io::Cursor::new(Vec::new());
        let mut zw = zip::ZipWriter::new(&mut cursor);
        let opts = zip::write::SimpleFileOptions::default().unix_permissions(0o100_644);
        zw.start_file(zip_name, opts).unwrap();
        std::io::Write::write_all(&mut zw, inner_bytes).unwrap();
        zw.start_file(format!("{zip_name}.sha256"), opts).unwrap();
        std::io::Write::write_all(&mut zw, sidecar.as_bytes()).unwrap();
        zw.finish().unwrap();
        let tmp = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(tmp.path(), cursor.into_inner()).unwrap();
        tmp
    };

    let candidate = VerifiedCiSigningInput {
        repository: VAULT_REPOSITORY.to_owned(),
        repository_id: 888_333,
        product: SigningProduct::Vault,
        source_commit: COMMIT_1.to_owned(),
        workflow_path: ".github/workflows/ci.yml".to_owned(),
        run_id: 9101,
        run_number: 61,
        run_attempt: 1,
        producer_job_id: 9201,
        producer_job_name: SigningProduct::Vault.contract().build_job.to_owned(),
        attest_job_id: 9202,
        attest_job_name: SigningProduct::Vault.contract().attest_job.to_owned(),
        verify_job_id: 9203,
        verify_job_name: SigningProduct::Vault.contract().verify_job.to_owned(),
        checks_verdict_job_id: 9204,
        required_checks_job_id: 9205,
        artifact_id: 9301,
        artifact_name: format!("apple-signing-verified-vault-darwin-arm64-{COMMIT_1}"),
        artifact_digest_sha256: Sha256Hex::parse(&"c".repeat(64)).unwrap(),
        artifact_size_bytes: 1024,
        artifact_created_at: Utc::now(),
        artifact_updated_at: Utc::now(),
    };

    let inner = build_inner(
        "0.37.0",
        COMMIT_1,
        "9SVJ4SYB9B.com.nckrtl.vault.shared",
        None,
        None,
        None,
    );
    let inner_sha = HEXLOWER.encode(&Sha256::digest(&inner));
    let zip_name = "vault-0.37.0-macos-arm64-unsigned.zip";
    let outer = build_outer(zip_name, &inner, &format!("{inner_sha}  {zip_name}\n"));

    let bound = extract_and_bind_artifact_zip(&candidate, outer.path(), None)
        .expect("valid Vault verified artifact binds");
    assert_eq!(bound.input_sha256.as_str(), inner_sha);
    assert_eq!(bound.input_bytes, inner.len() as u64);
    match &bound.artifact {
        ApprovedArtifact::App(rel) => {
            assert_eq!(rel.target(), ReleaseTarget::Vault);
            assert_eq!(rel.repository(), VAULT_REPOSITORY);
            assert_eq!(rel.release_version(), "0.37.0");
            assert_eq!(rel.source_commit(), COMMIT_1);
            assert_eq!(rel.helpers(), VAULT_HELPERS);
        }
        other => panic!("expected App release, got {other:?}"),
    }

    for (label, broken_inner) in [
        (
            "pre-existing embedded.provisionprofile",
            build_inner(
                "0.37.0",
                COMMIT_1,
                "9SVJ4SYB9B.com.nckrtl.vault.shared",
                Some((
                    "Vault.app/Contents/embedded.provisionprofile",
                    b"pre-existing",
                )),
                None,
                None,
            ),
        ),
        (
            "symlink anywhere in Vault.app",
            build_inner(
                "0.37.0",
                COMMIT_1,
                "9SVJ4SYB9B.com.nckrtl.vault.shared",
                None,
                Some(("Vault.app/Contents/Resources/link", "Vault.icns")),
                None,
            ),
        ),
        (
            "unexpected .js outside Safari 5",
            build_inner(
                "0.37.0",
                COMMIT_1,
                "9SVJ4SYB9B.com.nckrtl.vault.shared",
                Some(("Vault.app/Contents/Resources/evil.js", b"alert(1);")),
                None,
                None,
            ),
        ),
        (
            "wrong VaultKeychainGroup",
            build_inner(
                "0.37.0",
                COMMIT_1,
                "9SVJ4SYB9B.com.nckrtl.vault.wrong",
                None,
                None,
                None,
            ),
        ),
        (
            "LaunchAgent with disallowed WatchPaths",
            build_inner(
                "0.37.0",
                COMMIT_1,
                "9SVJ4SYB9B.com.nckrtl.vault.shared",
                None,
                None,
                Some(
                    r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
  <key>Label</key><string>group.com.nckrtl.vault.connected-apps</string>
  <key>BundleProgram</key><string>Contents/MacOS/Vault</string>
  <key>ProgramArguments</key><array><string>Vault</string><string>--connected-apps-agent</string></array>
  <key>MachServices</key><dict><key>group.com.nckrtl.vault.connected-apps</key><true/></dict>
  <key>WatchPaths</key><array><string>/tmp</string></array>
</dict></plist>"#,
                ),
            ),
        ),
        (
            "pre-existing embedded.mobileprovision",
            build_inner(
                "0.37.0",
                COMMIT_1,
                "9SVJ4SYB9B.com.nckrtl.vault.shared",
                Some(("Vault.app/Contents/embedded.mobileprovision", b"mobileprov")),
                None,
                None,
            ),
        ),
        (
            "case-variant _codesignature",
            build_inner(
                "0.37.0",
                COMMIT_1,
                "9SVJ4SYB9B.com.nckrtl.vault.shared",
                Some(("Vault.app/Contents/_codesignature/CodeResources", b"sig")),
                None,
                None,
            ),
        ),
        (
            "lowercase Contents/Library/launchagents/evil.plist",
            build_inner(
                "0.37.0",
                COMMIT_1,
                "9SVJ4SYB9B.com.nckrtl.vault.shared",
                Some((
                    "Vault.app/Contents/Library/launchagents/evil.plist",
                    b"<plist/>",
                )),
                None,
                None,
            ),
        ),
        (
            "case-variant Contents/frameworks/extra.dylib",
            build_inner(
                "0.37.0",
                COMMIT_1,
                "9SVJ4SYB9B.com.nckrtl.vault.shared",
                Some(("Vault.app/Contents/frameworks/extra.dylib", b"dylib")),
                None,
                None,
            ),
        ),
    ] {
        let broken_sha = HEXLOWER.encode(&Sha256::digest(&broken_inner));
        let broken_outer = build_outer(
            zip_name,
            &broken_inner,
            &format!("{broken_sha}  {zip_name}\n"),
        );
        assert!(
            extract_and_bind_artifact_zip(&candidate, broken_outer.path(), None).is_err(),
            "{label} must fail closed"
        );
    }
}
