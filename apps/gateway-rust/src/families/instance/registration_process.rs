//! Receipt steps for registration's signed, on-demand Process member.

use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::{Value, json};

const UNIT_BUDGET_MS: i64 = 20_000;

pub(super) struct Account<'a> {
    pub(super) user: &'a str,
    pub(super) uid: u32,
    pub(super) group: &'a str,
    pub(super) home: &'a str,
}

/// Prepare the steps in the order required by Control's registration member binder.
/// The caller has already checked the member's fence, eligibility and Node capabilities.
#[allow(
    dead_code,
    reason = "The public registration admission will supply the rendered member"
)]
pub(super) fn prepare_member(
    process: i64,
    unit: &str,
    unit_bytes: &[u8],
    environment: &str,
    account: Account<'_>,
) -> Option<Vec<(String, Value)>> {
    if process <= 0
        || !unit.ends_with(".service")
        || !unit
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_.@:-".contains(&byte))
        || account.uid == 0
        || account.user.is_empty()
        || account.user == "root"
        || account.group.is_empty()
        || account.home.contains(['\n', '\r'])
        || !account.home.strip_prefix('/').is_some_and(|path| {
            path.split('/')
                .all(|segment| !matches!(segment, "" | "." | ".."))
        })
        || environment != format!("# Orbit Process {process}\n")
    {
        return None;
    }

    let marker = format!("/run/orbit-process-reload-{process}");
    let nonce = uuid::Uuid::new_v4().simple().to_string();
    Some([
        ("confirm-account", json!({
            "action":"account.read", "input":{"user":account.user},
            "expect":{"state":"present","user":account.user,"uid":account.uid,
                "group":account.group,"home":account.home}
        })),
        ("check-mount", json!({
            "action":"file.read","input":{"path":"/"},"expect":{"state":"present","type":"directory"}
        })),
        ("publish-unit", json!({
            "action":"file.ensure","input":{"path":format!("/etc/systemd/system/{unit}"),"state":"file",
                "content":{"blob":{"base64":STANDARD.encode(unit_bytes)}},
                "owner":{"user":"root","group":"root","mode":"0644"}}
        })),
        ("load-unit-file", json!({
            "action":"systemd.manager.ensure","input":{"reloaded":true,"budget_ms":UNIT_BUDGET_MS,
                "files":{"nonce":nonce,"marker":marker,"units":[unit]}},
            "when":{"step":"publish-unit","changed":true}
        })),
        ("apply-unit", json!({
            "action":"systemd.unit.ensure","input":{"unit":unit,"enabled":false,"state":"running",
                "budget_ms":UNIT_BUDGET_MS,"strict":true}
        })),
        ("verify-unit", json!({
            "action":"systemd.unit.read","input":{"unit":unit,"budget_ms":UNIT_BUDGET_MS},
            "expect":{"load_state":"loaded","active_state":"active","unit_file_state":"disabled"}
        })),
        ("clear-reload-marker", json!({
            "action":"file.ensure","input":{"path":marker,"state":"absent"}
        })),
    ].into_iter().map(|(name, spec)| (name.to_owned(), spec)).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn account() -> Account<'static> {
        Account {
            user: "orbit",
            uid: 1000,
            group: "orbit",
            home: "/home/orbit",
        }
    }

    #[test]
    fn keeps_the_stock_member_order_and_the_on_demand_policy() {
        let steps = prepare_member(
            17,
            "fixture.service",
            b"[Service]\n",
            "# Orbit Process 17\n",
            account(),
        )
        .unwrap();
        assert_eq!(
            steps
                .iter()
                .map(|(name, _)| name.as_str())
                .collect::<Vec<_>>(),
            [
                "confirm-account",
                "check-mount",
                "publish-unit",
                "load-unit-file",
                "apply-unit",
                "verify-unit",
                "clear-reload-marker"
            ]
        );
        assert_eq!(steps[0].1["expect"]["uid"], 1000);
        assert_eq!(
            steps[2].1["input"]["content"]["blob"]["base64"],
            STANDARD.encode(b"[Service]\n")
        );
        assert_eq!(
            steps[3].1["when"],
            json!({"step":"publish-unit","changed":true})
        );
        assert_eq!(steps[4].1["input"]["enabled"], false);
        assert_eq!(steps[5].1["expect"]["unit_file_state"], "disabled");
        assert_eq!(steps[6].1["input"]["path"], "/run/orbit-process-reload-17");
    }

    #[test]
    fn refuses_private_environment_material_and_paths_outside_the_unit_directory() {
        assert!(
            prepare_member(
                17,
                "fixture.service",
                b"",
                "# Orbit Process 17\nKEY=value\n",
                account()
            )
            .is_none()
        );
        assert!(
            prepare_member(
                17,
                "../fixture.service",
                b"",
                "# Orbit Process 17\n",
                account()
            )
            .is_none()
        );
    }
}
