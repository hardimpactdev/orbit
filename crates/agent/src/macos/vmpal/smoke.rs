//! Opt-in clone, boot and destroy of a real VMPal template on a Mac: `ORBIT_TEST_VMPAL=1 cargo test -p orbit-agent vmpal`.
//!
//! `ORBIT_TEST_VMPAL_TEMPLATE` names the template (default `mac-base`), `ORBIT_TEST_VMPAL_PORT` the host port to forward.
//! It runs as the current user, so it needs no root and no `primary_user`.
//!
//! The create waits for the guest's Conn Server, so the template (or a staged copy of it) must meet the guest contract
//! in [`super::guest`]. `ORBIT_TEST_VMPAL_CONN=1` also round-trips the Conn relay through a throwaway clone.

use serde_json::json;

use super::cli::VmpalCommand;
use super::lifecycle::Host;
use super::names::clone_name;
use super::parse::{orphans, parse_list};
use super::smoke_git::{smoke_model, smoke_routes};
use super::system::SystemHost;
use super::{create, destroy, guest};

#[test]
fn clone_boot_and_destroy_a_real_template() {
    if std::env::var("ORBIT_TEST_VMPAL").as_deref() != Ok("1") {
        eprintln!("skipped: set ORBIT_TEST_VMPAL=1 to run against a real VMPal");
        return;
    }
    let template = std::env::var("ORBIT_TEST_VMPAL_TEMPLATE").unwrap_or_else(|_| "mac-base".into());
    let port: u16 = std::env::var("ORBIT_TEST_VMPAL_PORT")
        .ok()
        .and_then(|p| p.parse().ok())
        .unwrap_or(48373);
    // A far-off Instance ID that no real clone uses.
    let instance_id = 9_000_000_000 + u64::from(std::process::id());
    let name = clone_name(instance_id);
    let host = SystemHost::new(None);
    let listed = |host: &SystemHost| -> Vec<String> {
        let out = host.run(&VmpalCommand::List).expect("vmpal list runs");
        assert!(out.success, "{}", out.stderr);
        parse_list(&out.stdout)
            .expect("list parses")
            .into_iter()
            .map(|vm| vm.name)
            .collect()
    };

    let (routes, listen) = smoke_routes(port);
    let params = json!({
        "instance_id": instance_id,
        "vm_template": {"name": template},
        "conn": {"listen": listen, "port": port, "title": "Smoke"},
    });
    let state = tempfile::tempdir().expect("state folder");
    let links = super::Links::in_dir(&state.path().join("vm-link"));
    let created = create(None, state.path(), &routes, &links, &smoke_model, &params);
    let output = match created {
        Ok(output) => output,
        Err(error) => {
            // A failed create leaves nothing behind, so the VM limit or a missing template is not a leak.
            assert!(
                !listed(&host).contains(&name),
                "leaked clone after {error:?}"
            );
            panic!("create failed: {error:?}");
        }
    };
    assert_eq!(output["container"], name);
    assert!(output["conn"]["environment_id"].is_string(), "{output}");
    // Only inspect the diff here. A smoke fixture has no authority over other VMs.
    let snapshot = parse_list(&host.run(&VmpalCommand::List).unwrap().stdout).unwrap();
    assert!(snapshot.iter().any(|vm| vm.name == name));
    assert!(
        orphans(&snapshot, &std::collections::HashSet::from([instance_id]))
            .iter()
            .all(|(id, _)| *id != instance_id)
    );

    destroy(
        None,
        state.path(),
        &routes,
        &links,
        &json!({"instance_id": instance_id}),
    )
    .expect("destroy");
    // VMPal still lists a deleted clone for a second or so: poll for up to 5 s.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while listed(&host).contains(&name) {
        assert!(
            std::time::Instant::now() < deadline,
            "{name} still listed 5 s after destroy"
        );
        std::thread::sleep(std::time::Duration::from_millis(250));
    }
    // A second destroy is progress, not an error.
    destroy(
        None,
        state.path(),
        &routes,
        &links,
        &json!({"instance_id": instance_id}),
    )
    .expect("destroy again");
}

/// Issues a sealed admin session through `vmpal exec` and reads the server's environment through the forward.
#[test]
fn conn_session_round_trips_through_a_real_clone() {
    use std::io::{Read as _, Write as _};

    use orbit_agent::conn_guest::{Guest as _, IssueParams, session_issue};

    if std::env::var("ORBIT_TEST_VMPAL_CONN").as_deref() != Ok("1") {
        eprintln!(
            "skipped: set ORBIT_TEST_VMPAL_CONN=1 to run against a clone that carries conn-server"
        );
        return;
    }
    let template = std::env::var("ORBIT_TEST_VMPAL_TEMPLATE").unwrap_or_else(|_| "mac-base".into());
    let port: u16 = std::env::var("ORBIT_TEST_VMPAL_PORT")
        .ok()
        .and_then(|p| p.parse().ok())
        .unwrap_or(48373);
    let instance_id = 9_100_000_000 + u64::from(std::process::id());
    let state = tempfile::tempdir().expect("state folder");
    let (routes, listen) = smoke_routes(port);
    let links = super::Links::in_dir(&state.path().join("vm-link"));
    let params = json!({
        "instance_id": instance_id,
        "vm_template": {"name": template},
        "conn": {"listen": listen, "port": port, "title": "Smoke"},
    });
    create(None, state.path(), &routes, &links, &smoke_model, &params).expect("create");
    let guest = guest(state.path(), || Ok(None));
    let seal = orbit_proto::seal::SealKey::generate();
    let issue = IssueParams {
        instance_id,
        subject: "orbit-live-test".into(),
        label: "live test".into(),
        seal_to: seal.public(),
    };
    let result = (|| {
        let answer = session_issue(
            &|args, deadline| guest.cli_until(instance_id, args, deadline),
            &issue,
        )?;
        let plain = seal
            .open_sealed(answer["sealed"].as_str().ok_or("no sealed token")?)
            .map_err(|e| e.to_string())?;
        assert!(
            serde_json::from_slice::<serde_json::Value>(&plain)
                .is_ok_and(|v| v["token"].is_string())
        );
        let origin = guest.origin(instance_id)?;
        let mut stream = std::net::TcpStream::connect(origin.trim_start_matches("http://"))
            .map_err(|e| e.to_string())?;
        stream
            .write_all(b"GET /.well-known/conn/environment HTTP/1.0\r\n\r\n")
            .map_err(|e| e.to_string())?;
        let mut reply = String::new();
        stream
            .read_to_string(&mut reply)
            .map_err(|e| e.to_string())?;
        assert!(reply.contains("environmentId"), "{reply}");
        Ok::<_, String>(())
    })();
    destroy(
        None,
        state.path(),
        &routes,
        &links,
        &json!({"instance_id": instance_id}),
    )
    .expect("destroy");
    result.expect("conn round trip");
}
