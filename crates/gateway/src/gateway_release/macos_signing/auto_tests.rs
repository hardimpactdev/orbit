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
    APPROVED_REPOSITORY, SignError, SigningTimeouts, error_code, hub_caller,
};
use orbit_proto::macos_signing::{
    AppSignReceipt, BinarySignReceipt, OutputObjectRef, SIGNING_HOST, Sha256Hex, SignOrder,
    TRUSTED_TEAM_ID,
};
use orbit_proto::{action, object};
use serde_json::json;
use sha2::Sha256;

use super::*;
use crate::api::tests::{SERVING_NODE, record_serving, state};
use crate::bus::{Bus, fake::Agent};
use crate::gateway_release::automation::{self, Change, change};
use crate::gateway_release::macos_signing::APPROVED_STATION_PROOF;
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

fn make_technician_outer_zip(commit: &str, tarball_bytes: &[u8]) -> Vec<u8> {
    let archive_name = format!("orbit-agent-{commit}-darwin-arm64.tar.gz");
    make_outer_zip(&[(&archive_name, tarball_bytes, Some(0o100_644))])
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
                agent.put_object(
                    &out_bucket,
                    app_order.output_object.as_str(),
                    SIGNED_STATION_ZIP.to_vec(),
                );
                let receipt = AppSignReceipt {
                    bundle: app_order.bundle,
                    bundle_id: app_order.expected_bundle_id,
                    team_id: TRUSTED_TEAM_ID.into(),
                    signed_helpers: Vec::new(),
                    sha256: sha256_hex(SIGNED_STATION_ZIP),
                    bytes: SIGNED_STATION_ZIP.len() as u64,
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
    let unsigned_tarball = make_ustar_tarball(
        "orbit-agent",
        0o755,
        b"unsigned-orbit-agent-macho",
        false,
        false,
    );
    let signed_tarball = Arc::new(make_ustar_tarball(
        "orbit-agent",
        0o755,
        b"signed-orbit-agent-macho",
        false,
        false,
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
            register_mini(
                &gateway,
                true,
                Some(COMMIT_1),
                Some(BINARY_DIGEST_1),
                Some(COMMIT_1),
                Some(BINARY_DIGEST_1),
            )
            .await;

            let inspection = SigningInspection {
                branch_head: COMMIT_1.into(),
                main_commits: vec![COMMIT_1.into(), OLD_AGENT.into()],
                agent_station: ProductDiscovery::Candidate(station_cand_1.clone()),
                darwin_technician: ProductDiscovery::Candidate(tech_cand_1.clone()),
            };
            let downloads = Arc::new(AtomicUsize::new(0));
            let downloads_cb = Arc::clone(&downloads);
            let outcome = reconcile(
                &gateway,
                &db_path,
                Some(COMMIT_1),
                &inspection,
                fast_timeouts(),
                || async { Ok(true) },
                |cand, dir| {
                    downloads_cb.fetch_add(1, Ordering::SeqCst);
                    let bytes = match cand.product {
                        SigningProduct::AgentStation => station_zip_1.clone(),
                        SigningProduct::DarwinTechnician => tech_zip_1.clone(),
                    };
                    let dir = dir.to_path_buf();
                    async move { Ok(write_downloaded_zip(&dir, &bytes)) }
                },
            )
            .await
            .expect("reconcile first run");
            assert_eq!(outcome, ReconcileOutcome::Idle);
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
                fs::read(dt_dir.join("signed.tar.gz")).unwrap(),
                *signed_tarball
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
                Some(COMMIT_1),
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
            };
            reconcile(
                &gateway,
                &db_path,
                Some(COMMIT_1),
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
    record_serving().await;
    let (_dir, db_path) = private_test_db_dir();
    let mini_calls = Arc::new(AtomicUsize::new(0));
    let unsigned_tarball =
        make_ustar_tarball("orbit-agent", 0o755, b"unsigned-agent-v2", false, false);
    let signed_tarball = Arc::new(make_ustar_tarball(
        "orbit-agent",
        0o755,
        b"signed-agent-v2",
        false,
        false,
    ));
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
    assert!(matches!(outcome, ReconcileOutcome::WaitForMiniPresence(_)));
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
    //    - Darwin Technician MUST be deferred (`WaitForMiniPresence`), zero keys spent!
    //    - Agent Station MUST STILL SUCCEED (existing Station behavior unchanged!).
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
    };
    let outcome = reconcile(
        &gateway,
        &db_path,
        Some(COMMIT_2),
        &mixed_inspection,
        fast_timeouts(),
        || async { Ok(true) },
        |cand, dir| {
            assert_eq!(
                cand.product,
                SigningProduct::AgentStation,
                "only Station should download while Technician is still 0.1.0/unversioned"
            );
            let bytes = station_zip.clone();
            let dir = dir.to_path_buf();
            async move { Ok(write_downloaded_zip(&dir, &bytes)) }
        },
    )
    .await
    .unwrap();
    assert!(
        matches!(outcome, ReconcileOutcome::WaitForMiniPresence(_)),
        "Technician still waits on mini presence change"
    );
    assert_eq!(
        mini_calls.load(Ordering::SeqCst),
        1,
        "Station signed cleanly"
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
        &inspection,
        fast_timeouts(),
        || async { Ok(true) },
        |_, _| async { panic!("must not download while mini runs older Technician commit") },
    )
    .await
    .unwrap();
    assert!(matches!(outcome, ReconcileOutcome::WaitForMiniPresence(_)));
    assert_eq!(mini_calls.load(Ordering::SeqCst), 1);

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
    assert_eq!(mini_calls.load(Ordering::SeqCst), 1);
    drop(node_claim);

    // 5. Finish `tool.update`, pin Tool to safe descendant `COMMIT_3` with confirmed binary digest,
    //    and test digest mismatch + active swap before final ready wake.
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

    // 5a. Active swap (`InstallOutcome::Swapping`) -> WaitForMiniPresence, zero keys spent!
    let mut beat = crate::presence::test_beat(SIGNING_HOST);
    beat.version = "0.1.0".into();
    beat.seal_key = agent.seal_key(SIGNING_HOST);
    beat.runtime_version = Some(COMMIT_3.into());
    beat.sha256 = Some(BINARY_DIGEST_2.into());
    beat.install = Some(orbit_proto::InstallRecord {
        id: Uuid::new_v4(),
        version: COMMIT_3.into(),
        previous: OLD_AGENT.into(),
        outcome: orbit_proto::InstallOutcome::Swapping,
        error: None,
        error_code: None,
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
    assert!(matches!(outcome, ReconcileOutcome::WaitForMiniPresence(_)));
    assert_eq!(mini_calls.load(Ordering::SeqCst), 1);

    // 5b. Wrong running binary digest despite matching safe descendant commit -> refused!
    let mut beat = crate::presence::test_beat(SIGNING_HOST);
    beat.version = "0.1.0".into();
    beat.seal_key = agent.seal_key(SIGNING_HOST);
    beat.runtime_version = Some(COMMIT_3.into());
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
    assert!(matches!(outcome, ReconcileOutcome::WaitForMiniPresence(_)));
    assert_eq!(mini_calls.load(Ordering::SeqCst), 1);
    assert!(
        idb::find(&hub.idempotency_scope, action::MACOS_APP_SIGN, &key)
            .await
            .unwrap()
            .is_none()
    );

    // 5b. Matching safe descendant `COMMIT_3` AND matching digest `BINARY_DIGEST_2` -> signs cleanly!
    let mut beat = crate::presence::test_beat(SIGNING_HOST);
    beat.version = "0.1.0".into();
    beat.seal_key = agent.seal_key(SIGNING_HOST);
    beat.runtime_version = Some(COMMIT_3.into());
    beat.sha256 = Some(BINARY_DIGEST_2.into());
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
    assert_eq!(outcome, ReconcileOutcome::Idle);
    assert_eq!(mini_calls.load(Ordering::SeqCst), 2);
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
        extract_and_bind_artifact_zip(&proof_cand, proof_file.file.path()),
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
        extract_and_bind_artifact_zip(&tag_cand, tag_file.file.path()),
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
        extract_and_bind_artifact_zip(&traversal_cand, traversal_file.file.path()),
        Err(SignError::ArchiveInvalid(_))
    ));

    let symlink_zip = make_outer_zip(&[(
        &format!("orbit-agent-{COMMIT_1}-darwin-arm64.tar.gz"),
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
        extract_and_bind_artifact_zip(&symlink_cand, symlink_file.file.path()),
        Err(SignError::ArchiveInvalid(_))
    ));

    // 4. Darwin Technician tarball: non-0755 mode, GNU (non-ustar) header, wrong path, or extra entry refused.
    for bad_tarball in [
        make_ustar_tarball("orbit-agent", 0o644, b"macho", false, false),
        make_ustar_tarball("orbit-agent", 0o755, b"macho", false, true),
        make_ustar_tarball("bin/orbit-agent", 0o755, b"macho", false, false),
        make_ustar_tarball("orbit-agent", 0o755, b"macho", true, false),
    ] {
        let outer = make_technician_outer_zip(COMMIT_1, &bad_tarball);
        let cand = verified_candidate(
            SigningProduct::DarwinTechnician,
            COMMIT_1,
            3005,
            1,
            9405,
            &outer,
        );
        let file = write_downloaded_zip(dir.path(), &outer);
        assert!(
            matches!(
                extract_and_bind_artifact_zip(&cand, file.file.path()),
                Err(SignError::ArchiveInvalid(_))
            ),
            "bad Darwin Technician tarball must fail closed"
        );
    }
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
            signed_helpers: Vec::new(),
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
        None,
        None,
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
        None,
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
        None,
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
        None,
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
    };
    let outcome = reconcile_with_policy(
        &gateway,
        &db_path,
        None,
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
        None,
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
        None,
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
    };
    reconcile_with_policy(
        &gateway,
        &db_path,
        None,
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
        None,
        None,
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
    };
    let outcome = reconcile_with_policy(
        &gateway,
        &db_path,
        None,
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
    };
    let outcome = reconcile_with_policy(
        &gateway,
        &db_path,
        None,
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
    };
    let outcome_0 = reconcile_with_policy(
        &gateway,
        &db_path,
        None,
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
        None,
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
        None,
        None,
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
        None,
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
            signed_helpers: Vec::new(),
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
        None,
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
    };
    let post_outcome = reconcile_with_policy(
        &gateway,
        &db_path,
        None,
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
        None,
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
