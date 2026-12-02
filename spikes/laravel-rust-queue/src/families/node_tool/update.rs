//! Executor plan for the approved, explicit apps-root-only update.
//! PHP validates the patch and account and must establish the cross-owner hold
//! before binding this plan. Completion still belongs to the Gateway.
use orbit_nats::machine::Outcome;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::route_engine::{Step, invalid};

use super::{matches_step, steps, verified};

pub(crate) const KIND: &str = "node.update";
pub(crate) const PLAN: &str = "node.update.explicit_apps_root.v1";
const WRITE: &str = "prepare-apps-root";
const VERIFY: &str = "verify-apps-root";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct AppsRoot {
    node_id: i64,
    path: String,
    user: String,
    group: String,
    uid: u32,
    gid: u32,
}

impl AppsRoot {
    pub(crate) fn steps(&self) -> [Step; 2] {
        steps(self.node_id, WRITE, VERIFY)
    }

    pub(crate) fn order_input(&self, step: &Step) -> laravel::Result<Value> {
        if self.node_id <= 0
            || !self.path.starts_with('/')
            || self.path[1..].split('/').any(|part| matches!(part, "" | "." | ".."))
            || self.user.is_empty()
            || self.group.is_empty()
        {
            return Err(invalid("engine.order_invalid"));
        }

        let [write, read] = self.steps();
        if matches_step(step, &write) {
            return Ok(json!({
                "state": "directory",
                "path": self.path,
                "owner": {"user": self.user, "group": self.group, "mode": "0755"},
            }));
        }
        if matches_step(step, &read) {
            return Ok(json!({"path": self.path}));
        }
        Err(invalid("engine.order_invalid"))
    }

    // Project only settled outcomes. Missing evidence of a published order is
    // handled by the engine before this function, while the hold is retained.
    pub(crate) fn result(
        &self,
        write: &Outcome,
        read: Option<&Outcome>,
    ) -> Result<Value, &'static str> {
        let expected = json!({
            "state": "present", "type": "directory",
            "uid": self.uid, "gid": self.gid, "mode": "0755",
        });
        if read.is_some_and(|read| verified(write, read, expected)) {
            return Ok(json!({"prepared": true}));
        }
        Err("node.settings_root_failed")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn apps_root() -> AppsRoot {
        serde_json::from_value(json!({
            "node_id": 8, "path": "/srv/orbit/fixture-apps", "user": "orbit",
            "group": "orbit", "uid": 1001, "gid": 1002,
        })).unwrap()
    }

    #[test]
    fn directory_write_and_dependent_metadata_read_share_the_exact_root() {
        let mut root = apps_root();
        let [write, mut read] = root.steps();
        assert_eq!(read.after, [WRITE]);
        assert_eq!(root.order_input(&write).unwrap(), json!({
            "state": "directory", "path": "/srv/orbit/fixture-apps",
            "owner": {"user": "orbit", "group": "orbit", "mode": "0755"},
        }));
        assert_eq!(root.order_input(&read).unwrap(), json!({"path": "/srv/orbit/fixture-apps"}));
        read.after.clear();
        assert!(root.order_input(&read).is_err());
        root.path = "/srv/orbit/../fixture-apps".into();
        assert!(root.order_input(&write).is_err());
    }

    #[test]
    fn only_a_verified_directory_yields_prepared() {
        let root = apps_root();
        let applied = Outcome::Applied { changes: 0 };
        let exact = json!({"state":"present", "type":"directory", "uid":1001, "gid":1002, "mode":"0755"});
        let read = |metadata: &Value| Outcome::Output { stdout: metadata.to_string() };
        assert_eq!(root.result(&applied, Some(&read(&exact))), Ok(json!({"prepared":true})));
        let failed = Err("node.settings_root_failed");
        assert_eq!(root.result(&Outcome::failed("write_failed"), None), failed);
        for (field, wrong) in [
            ("state", json!("absent")), ("type", json!("symlink")),
            ("uid", json!(1002)), ("gid", json!(1001)), ("mode", json!("0700")),
        ] {
            let mut answer = exact.clone();
            answer[field] = wrong;
            assert_eq!(root.result(&applied, Some(&read(&answer))), failed);
        }
    }
}
