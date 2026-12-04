//! Signed timer order and evidence for the first retained Schedule activation.
use serde_json::{Value, json};
use uuid::Uuid;

use crate::route_engine::Step;

pub const KIND: &str = "schedule.enable";
pub const STEP: &str = "timer";
pub const ACTION: &str = "systemd.unit.ensure";
// Allow an order's strict systemd calls to finish before the first calendar slot.
const FIRE_MARGIN_MS: i64 = 120_000;

fn canonical_uuid(id: &str) -> bool {
    Uuid::parse_str(id).is_ok_and(|uuid| uuid.hyphenated().to_string() == id)
}

pub fn future_at(input: &Value, at_ms: i64) -> bool {
    let Some(calendar) = input["calendar"]
        .as_str()
        .and_then(|calendar| calendar.strip_suffix(" UTC"))
    else {
        return false;
    };
    let Ok(fire) = format!("{calendar}Z").parse::<laravel::time::Timestamp>() else {
        return false;
    };
    fire.strftime("%Y-%m-%d %H:%M:%S").to_string() == calendar
        && fire.as_millisecond() > at_ms + FIRE_MARGIN_MS
}

pub fn order_input(step: &Step, input: &Value) -> laravel::Result<Value> {
    let id = input["id"]
        .as_str()
        .filter(|id| canonical_uuid(id))
        .ok_or_else(|| laravel::abort_with(422, "schedule.input_invalid"))?;
    if step.name != STEP
        || step.action != ACTION
        || input["node_id"] != step.node_id
        || step.target != format!("{}:schedule-{id}", step.node_id)
    {
        return Err(laravel::abort_with(422, "schedule.input_invalid"));
    }
    Ok(
        json!({"unit":format!("orbit-schedule-{id}.timer"),"enabled":true,"state":"running",
        "budget_ms":20_000,"strict":true,"report":true}),
    )
}

pub fn evidence(output: &str) -> bool {
    serde_json::from_str::<Value>(output).is_ok_and(|read| {
        read["unit_file_state"] == "enabled"
            && read["active_state"] == "active"
            && read["changes"].as_i64().is_some()
            && read["next_elapse"].is_string()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use orbit_executor_core::action::Action;

    #[test]
    fn only_a_future_one_shot_calendar_qualifies() {
        let future = json!({"calendar":"2030-01-03 08:00:00 UTC"});
        let at = "2030-01-03T07:57:59Z"
            .parse::<laravel::time::Timestamp>()
            .unwrap()
            .as_millisecond();
        assert!(future_at(&future, at));
        assert!(!future_at(&future, at + 1_000));
        assert!(!future_at(&json!({"calendar":"*-*-* 08:00:00 UTC"}), at));
        assert!(!future_at(
            &json!({"calendar":"2030-02-31 08:00:00 UTC"}),
            at
        ));
    }

    #[test]
    fn only_the_bound_timer_can_report_schedule_enable() -> laravel::Result<()> {
        let id = "b622def1-2dfb-4eaf-bf79-9267fc938b7f";
        let input = json!({"id":id,"node_id":2});
        let mut step = Step::host(STEP, 2, Action::SystemdUnitEnsure, vec![], 60_000, 10_000);
        step.target = format!("2:schedule-{id}");
        assert_eq!(
            order_input(&step, &input)?,
            json!({"unit":format!("orbit-schedule-{id}.timer"),
            "enabled":true,"state":"running","budget_ms":20000,"strict":true,"report":true})
        );
        assert!(order_input(&step, &json!({"id":id,"node_id":3})).is_err());
        assert!(evidence(
            r#"{"unit_file_state":"enabled","active_state":"active","changes":2,"next_elapse":""}"#
        ));
        assert!(!evidence(
            r#"{"unit_file_state":"enabled","active_state":"active","changes":2}"#
        ));
        assert!(!evidence(
            r#"{"unit_file_state":"enabled","active_state":"active","changes":"2","next_elapse":""}"#
        ));
        Ok(())
    }
}
