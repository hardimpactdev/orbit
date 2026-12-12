//! Opt-in clone, boot and destroy of a real VMPal template on a Mac: `ORBIT_TEST_VMPAL=1 cargo test -p orbit-agent vmpal`.
//!
//! `ORBIT_TEST_VMPAL_TEMPLATE` names the template (default `mac-base`), `ORBIT_TEST_VMPAL_PORT` the host port to forward.
//! It runs as the current user, so it needs no root and no `primary_user`.

use std::collections::HashSet;

use serde_json::json;

use super::cli::{VmpalCommand, clone_bundle};
use super::lifecycle::Host;
use super::names::clone_name;
use super::parse::parse_list;
use super::system::SystemHost;
use super::{create, destroy, reconcile_orphans};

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

    let params =
        json!({"instance_id": instance_id, "vm_template": {"name": template}, "host_port": port});
    let created = create(None, &params);
    let output = match created {
        Ok(output) => output,
        Err(error) => {
            // A failed create leaves nothing behind, so the VM limit or a missing template is not a leak.
            assert!(
                !listed(&host).contains(&name),
                "leaked clone after {error:?}"
            );
            assert!(
                !clone_bundle(&name).exists(),
                "leaked bundle after {error:?}"
            );
            panic!("create failed: {error:?}");
        }
    };
    assert_eq!(output["clone"], name);
    assert!(listed(&host).contains(&name));

    // The sweep keeps the clone while its Instance is known, and removes it once it is not.
    assert!(
        reconcile_orphans(None, &HashSet::from([instance_id]))
            .expect("sweep")
            .is_empty()
    );
    assert!(listed(&host).contains(&name));

    destroy(None, &json!({"instance_id": instance_id})).expect("destroy");
    assert!(!listed(&host).contains(&name));
    assert!(!clone_bundle(&name).exists());
    // A second destroy is progress, not an error.
    destroy(None, &json!({"instance_id": instance_id})).expect("destroy again");
}
