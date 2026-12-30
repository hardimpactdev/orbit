use super::*;
use crate::executor::instance::{
    CopyFrom, copy_order, github, machine, nested,
    replica::MARK,
    replica::tests::{check_task_copy, task_replica},
};
use orbit_incus::{InstanceRequest, InstanceState, Local, VolumeCopyScope};
use orbit_proto::{
    instance::AgentHomeFile,
    nested_fleet::{DEVICE, NestedFleet},
    replica::Verified,
};
use std::time::Duration;

const TARGET: &str = "/1.0/instances/instance-3?project=nested";
const VOLUME: &str = "/1.0/storage-pools/pool/volumes/custom/inner-3?project=nested";
const ACL: &str = "/1.0/network-acls/orbit-instance-3?project=default";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fault {
    GuestStop,
    StillRunning,
    ChangedUuid,
    ChangedMarker,
    LostRestriction,
    ReplacedAfterStop,
}

#[derive(Debug)]
pub(super) struct ReplicaCopy {
    io: orbit_incus::fake::Fake,
    source: Verified,
    owned: Option<nested::FreshTask>,
    guests: usize,
    fault: Option<Fault>,
}

impl ReplicaCopy {
    fn new() -> Self {
        let io = orbit_incus::fake::Fake::new();
        io.insert(
            "/1.0/projects/nested",
            json!({"config":{"features.storage.volumes":"true"}}),
        );
        io.insert(
            "/1.0/instances/instance-3/snapshots?project=nested",
            json!([]),
        );
        Self {
            source: task_replica(&io),
            io,
            owned: None,
            guests: 0,
            fault: None,
        }
    }

    pub(super) fn exists(&self) -> Result<bool, ActionError> {
        check_task_copy(&self.io, &self.source)?;
        Ok(self.io.doc(TARGET).is_some())
    }

    fn order(&self) -> InstanceRequest {
        let mut order = copy_order(
            &crate::executor::roles::tests::settings("orbit"),
            "nested",
            3,
            "instance-3",
            &CopyFrom {
                project: "nested",
                instance: &self.source.container(),
                snapshot: "seed-abc1234",
            },
            Some(nested::Own {
                pool: "pool",
                memory: "8GiB".into(),
                cpus: "8".into(),
            }),
        );
        order.socket = Some(self.io.socket().as_str()).into();
        order
    }

    pub(super) fn make(&mut self) -> Result<(), ActionError> {
        Local::at(&self.io.socket())
            .volume_copy_local(
                "nested",
                "pool",
                &format!("{}/seed-abc1234", self.source.volume()),
                "inner-3",
                VolumeCopyScope::VolumeOnly,
                Instant::now() + Duration::from_secs(30),
            )
            .unwrap();
        self.io.insert(ACL, json!({"used_by":[]}));
        self.owned = Some(nested::FreshTask::copy(&self.order())?);
        // Incus expands the attached device, and the restricted boot sets the guest marker.
        let mut doc = self.io.doc(TARGET).unwrap();
        doc["expanded_devices"] = doc["devices"].clone();
        doc["ephemeral"] = json!(false);
        doc["config"][github::RESTRICTED] = json!("true");
        self.io.insert(TARGET, doc);
        Ok(())
    }

    fn power(&self, state: InstanceState) -> Result<(), String> {
        let mut order = InstanceRequest::new("nested", "instance-3", 30, state).unwrap();
        order.socket = Some(self.io.socket().as_str()).into();
        orbit_incus::instance_ensure(&order)
            .map(drop)
            .map_err(|e| e.to_string())
    }

    pub(super) fn start(&self) -> Result<(), String> {
        self.power(InstanceState::Running)
    }

    pub(super) fn rollback(&mut self) -> Result<(), ActionError> {
        let mut target = self.io.doc(TARGET).unwrap();
        match self.fault {
            Some(Fault::ChangedUuid) => {
                target["config"]["volatile.uuid"] = json!(uuid::Uuid::new_v4())
            }
            Some(Fault::ChangedMarker) => {
                target["config"]["user.source_snapshot"] = json!("foreign")
            }
            Some(Fault::LostRestriction) => target["config"][github::RESTRICTED] = json!("false"),
            _ => {}
        }
        self.io.insert(TARGET, target);
        let fleet: NestedFleet =
            serde_json::from_value(json!({"api":"http://10.42.1.1:8080","nodes":["app-dev"]}))
                .unwrap();
        let inner = nested::Inner {
            project: "nested".into(),
            pool: "pool".into(),
            id: 3,
        };
        let socket = self.io.socket();
        self.owned
            .take()
            .expect("only this create owns a copy")
            .rollback(
                &crate::executor::roles::tests::settings("orbit"),
                &inner,
                &fleet,
                self,
                Some(&socket),
                &orbit_proto::phases::Phases::default(),
            )
    }
}

impl nested::Outer for ReplicaCopy {
    fn status(&mut self) -> Result<Option<String>, String> {
        Ok(self
            .io
            .doc(TARGET)
            .map(|d| d["status"].as_str().unwrap().to_owned()))
    }
    fn stop_guests(&mut self, _: &NestedFleet) -> Result<(), ActionError> {
        self.guests += 1;
        if self.fault == Some(Fault::GuestStop) {
            return Err("guest error with synthetic-secret".into());
        }
        Ok(())
    }
    fn stop(&mut self) -> Result<(), String> {
        assert_eq!(self.guests, 1);
        if self.fault == Some(Fault::StillRunning) {
            return Ok(());
        }
        self.power(InstanceState::Stopped)?;
        if self.fault == Some(Fault::ReplacedAfterStop) {
            let mut replacement = self.io.doc(TARGET).unwrap();
            replacement["config"]["volatile.uuid"] = json!(uuid::Uuid::new_v4());
            self.io.insert(TARGET, replacement);
        }
        Ok(())
    }
}

fn provision(
    copy: ReplicaCopy,
    fail: bool,
) -> (ReplicaCopy, Vec<String>, Result<Value, ActionError>) {
    let mut m = Fake {
        nested: true,
        replica: Some(Box::new(copy)),
        fail_at: fail.then(|| "check_fleet".into()),
        ..fresh()
    };
    let plan = CreatePlan {
        seed: false,
        source_instance_id: Some(1),
        ..plan(&[])
    };
    let res = create(&mut m, &plan);
    (*m.replica.unwrap(), m.calls, res)
}

#[test]
fn fleet_failure_retry_after_replica_refresh() {
    let (mut copy, calls, result) = provision(ReplicaCopy::new(), true);
    let error = result.unwrap_err();
    assert_eq!(error.code(), "instance.nested_fleet_unhealthy");
    assert_eq!(error.phase(), Some("fleet"));
    assert_eq!(error.message(), "fleet: check_fleet broke");
    assert!(calls.ends_with(&["start_conn".into(), "check_fleet".into()]));
    for path in [TARGET, VOLUME, ACL] {
        assert!(copy.io.doc(path).is_none(), "{path} stayed");
    }
    let io = copy.io.calls();
    let a = copy.source.container();
    assert!(io.iter().any(|c| c.target == TARGET
        && c.response["status"] == "Running"
        && c.response["config"]["user.source_snapshot"] == format!("nested/{a}/seed-abc1234")));

    let stop = io.iter().position(|c| c.body["action"] == "stop").unwrap();
    let detach = io
        .iter()
        .position(|c| {
            c.method == "PUT" && c.target == TARGET && c.body["devices"].get(DEVICE).is_none()
        })
        .unwrap();
    assert!(
        io[stop + 1..detach]
            .iter()
            .any(|c| c.target == TARGET && c.response["status"] == "Stopped")
    );
    assert!(
        io[detach + 1..]
            .iter()
            .any(|c| c.method == "DELETE" && c.target == TARGET)
    );
    check_task_copy(&copy.io, &copy.source).unwrap();
    copy.source = task_replica(&copy.io);
    let (copy, _, result) = provision(copy, false);
    let out = result.unwrap();
    assert_eq!(out["phases"]["container"]["state"], "done");
    assert_eq!(out["phases"]["fleet"]["state"], "done");
    let b = copy.source.container();
    assert_ne!(a, b);
    assert_eq!(
        copy.io.doc(TARGET).unwrap()["config"]["user.source_snapshot"],
        format!("nested/{b}/seed-abc1234")
    );
    assert_eq!(
        copy.io.doc(VOLUME).unwrap()["source"]["name"],
        format!("{}/seed-abc1234", copy.source.volume())
    );
    assert_eq!(copy.io.doc(TARGET).unwrap()["status"], "Running");
}

/// A new task copy answers the commit it checked out as its start and its seed's as the fleet's. One whose seed's proof
/// is corrupt fails in the fleet phase and is removed, as after any other fleet failure.
#[test]
fn a_new_task_copy_reports_its_checkout_and_goes_without_its_seeds_proof() {
    let boot = |fleet| {
        let mut m = Fake {
            nested: true,
            seed_fleet: true,
            fleet: Some(InnerFleet(fleet)),
            replica: Some(Box::new(ReplicaCopy::new())),
            origin: "tip".into(),
            ..fresh()
        };
        let plan = CreatePlan {
            seed: false,
            source_instance_id: Some(1),
            ..plan(&[])
        };
        let result = create(&mut m, &plan);
        (*m.replica.unwrap(), result)
    };
    let (copy, result) = boot(super::super::super::fleet::tests::unchanged());
    let out = result.unwrap();
    assert_eq!(out["commit"], "tip");
    assert_eq!(out["fleet"]["commit"], "c1".repeat(20));
    assert_eq!(copy.io.doc(TARGET).unwrap()["status"], "Running");

    let (copy, result) = boot(super::super::super::fleet::tests::corrupt());
    let error = result.unwrap_err();
    assert_eq!(error.code(), "instance.nested_fleet_unhealthy");
    assert_eq!(error.phase(), Some("fleet"));
    assert!(error.message().contains("record is corrupt"), "{error}");
    for path in [TARGET, VOLUME, ACL] {
        assert!(copy.io.doc(path).is_none(), "{path} stayed");
    }
    check_task_copy(&copy.io, &copy.source).unwrap();
}

#[test]
fn fleet_failure_preserves_existing_copies() {
    let name = "task-7-b548a831dd2a494a9a0f4e30468a16d7";
    let files = [AgentHomeFile {
        path: ".orbit/orbit-receipt".into(),
        content: "fixture".into(),
        executable: true,
    }];
    assert!(machine::task_bootstrap(name, Some(name), Some(&files)));
    assert!(!machine::task_bootstrap(name, Some(name), None));
    assert!(!machine::task_bootstrap(name, Some(name), Some(&[])));
    assert!(!machine::task_bootstrap(name, Some("main"), Some(&files)));
    assert!(!machine::task_bootstrap(
        "task-retry",
        Some("task-retry"),
        Some(&files)
    ));

    let (mut copy, _, result) = provision(ReplicaCopy::new(), false);
    result.unwrap();
    copy.owned = None;
    let live = copy.io.doc(TARGET).unwrap();
    let before = copy.io.calls().len();
    // Even a same-source race at the copy POST cannot acquire ownership or stop a running copy.
    assert!(nested::FreshTask::copy(&copy.order()).is_err());
    let (mut copy, calls, result) = provision(copy, true);
    assert_eq!(result.unwrap_err().phase(), Some("fleet"));
    assert!(!calls.iter().any(|c| c == "make_container"));
    copy.source = task_replica(&copy.io);
    let (copy, calls, result) = provision(copy, true);
    assert_eq!(result.unwrap_err().code(), "instance.replica_conflict");
    assert!(calls.is_empty());
    assert_eq!(copy.guests, 0);
    assert_eq!(copy.io.doc(TARGET).unwrap(), live);
    assert!(
        copy.io.calls()[before..]
            .iter()
            .all(|c| matches!(c.method.as_str(), "GET" | "POST"))
    );

    for fault in [
        Fault::GuestStop,
        Fault::StillRunning,
        Fault::ChangedMarker,
        Fault::ChangedUuid,
        Fault::LostRestriction,
        Fault::ReplacedAfterStop,
    ] {
        let copy = ReplicaCopy {
            fault: Some(fault),
            ..ReplicaCopy::new()
        };
        let (copy, _, result) = provision(copy, true);
        let error = result.unwrap_err();
        assert_eq!(error.code(), "instance.nested_fleet_unhealthy");
        assert_eq!(error.phase(), Some("fleet"));
        assert!(
            error.message().contains("instance.nested_detach_unsafe"),
            "{fault:?}"
        );
        assert!(!error.message().contains("synthetic-secret"));
        if matches!(
            fault,
            Fault::ChangedMarker | Fault::ChangedUuid | Fault::LostRestriction
        ) {
            assert_eq!(copy.guests, 0, "{fault:?}");
        }
        assert_eq!(
            copy.io.doc(TARGET).unwrap()["devices"][DEVICE]["source"],
            "inner-3"
        );
        assert!(copy.io.doc(VOLUME).is_some() && copy.io.doc(ACL).is_some());
        assert!(
            !copy
                .io
                .calls()
                .iter()
                .any(|c| c.method == "DELETE" || c.method == "PUT" && c.target == TARGET),
            "{fault:?}"
        );
    }
}

/// A seed snapshot the replica no longer has is a definite answer. A read the node could not make is none.
#[test]
fn only_an_absent_seed_snapshot_confirms_a_failed_replica() {
    use orbit_incus::fake::Fault;
    use orbit_proto::create_failure::confirmed_cause;

    let copy = ReplicaCopy::new();
    let container = copy.source.container();
    let snapshot = format!("/1.0/instances/{container}/snapshots/seed-abc1234");
    copy.io.fail_next("GET", &snapshot, Fault::Refused(500));
    let (mut copy, calls, result) = provision(copy, false);
    let error = result.unwrap_err();
    assert!(calls.is_empty());
    assert_eq!(confirmed_cause(&error), None, "{error}");

    // The node holds the replica's container, but not its snapshot.
    copy.source.generation = uuid::Uuid::new_v4();
    copy.io.insert(
        &format!("/1.0/instances/{}?project=nested", copy.source.container()),
        json!({"status":"Stopped","config":{(MARK):copy.source.generation}}),
    );
    let (_, calls, result) = provision(copy, false);
    let error = result.unwrap_err();
    assert!(calls.is_empty());
    assert_eq!(error.code(), "instance.default_seed_unpaired");
    assert_eq!(confirmed_cause(&error), Some(error.code()));
}

/// What the Hub may read from a create that failed at its container, through the real Incus client and the text it
/// wraps: only an answer that settles the matter lets a task start leave the node.
#[test]
fn only_a_definite_incus_answer_confirms_a_failed_container() {
    use orbit_incus::fake::Fault;
    use orbit_proto::create_failure::confirmed_cause;

    const COPY: &str = "/1.0/instances";
    const START: &str = "/1.0/instances/instance-3/state";
    let failed = || Fault::Failed("no space left".into());
    for (method, path, fault, code, confirmed) in [
        ("POST", COPY, Fault::Refused(409), "incus.api_failed", false),
        ("POST", COPY, Fault::Refused(500), "incus.api_failed", false),
        ("POST", COPY, Fault::LostWait, "incus.api_failed", false),
        ("POST", COPY, failed(), "incus.operation_failed", true),
        ("PUT", START, Fault::Refused(503), "incus.api_failed", false),
        ("PUT", START, Fault::LostWait, "incus.api_failed", false),
        ("PUT", START, failed(), "incus.operation_failed", true),
    ] {
        let copy = ReplicaCopy::new();
        copy.io.fail_next(method, path, fault.clone());
        let (_, _, result) = provision(copy, false);
        let error = result.unwrap_err();
        assert_eq!(error.phase(), Some("container"), "{method} {fault:?}");
        let text = error.message();
        assert!(text.starts_with(&format!("container: {code}: ")), "{text}");
        let cause = confirmed.then_some(code);
        assert_eq!(confirmed_cause(&error), cause, "{method} {fault:?}: {text}");
    }

    // A busy host: the boot check's command times out or fails, and the wait for systemd wraps its text.
    for code in [
        "incus.operation_timeout",
        "incus.api_failed",
        "incus.operation_failed",
    ] {
        let read = || {
            let detail = "exec".to_owned();
            Err(super::super::super::incus::run_error(
                "systemctl",
                90,
                orbit_incus::Failure { code, detail },
            ))
        };
        let text = super::super::super::wait_systemd_with("c", Duration::ZERO, read).unwrap_err();
        let error = ActionError::from(text).in_phase("container");
        assert_eq!(confirmed_cause(&error), None, "{error}");
    }
}
