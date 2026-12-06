//! Proves that started guest units keep running. A service that exits at once while `Restart=` is set reads `active` right
//! after its start, so one read cannot prove it. The planner reads each unit's restart count, reads it again at least
//! `DELAY_MS` later, and requires `active` with the same count. Every first read comes before the second reads, so several
//! units wait about `DELAY_MS` in total.
use serde_json::{Value, json};

use crate::engine::StepRow;

use super::Next;

pub(super) const DELAY_MS: i64 = 10_000;

pub(super) enum Stability {
    /// The next read to send.
    Read(Next),
    /// Every unit read `active` twice with the same restart count.
    Stable,
    /// A unit was not active, or systemd restarted it between the reads.
    Restarted,
}

/// Steps `{prefix}-restarts-{i}`, then `{prefix}-stable-{i}`, for each unit inside `at`.
pub(super) fn pair(
    steps: &[StepRow],
    prefix: &str,
    at: &Value,
    units: &[String],
) -> laravel::Result<Stability> {
    let mut first = Vec::with_capacity(units.len());
    for (index, unit) in units.iter().enumerate() {
        let name = format!("{prefix}-restarts-{index}");
        let Some((seen, done_ms)) = observed(steps, &name)? else {
            return Ok(Stability::Read(read(name, at, unit, None)));
        };
        let Some(restarts) = active_restarts(&seen) else {
            return Ok(Stability::Restarted);
        };
        first.push((restarts, done_ms));
    }
    for (index, (unit, (restarts, done_ms))) in units.iter().zip(first).enumerate() {
        let name = format!("{prefix}-stable-{index}");
        let Some((seen, _)) = observed(steps, &name)? else {
            return Ok(Stability::Read(read(
                name,
                at,
                unit,
                Some(done_ms + DELAY_MS),
            )));
        };
        if active_restarts(&seen) != Some(restarts) {
            return Ok(Stability::Restarted);
        }
    }
    Ok(Stability::Stable)
}

fn active_restarts(seen: &Value) -> Option<u64> {
    (seen["active_state"] == "active")
        .then(|| seen["n_restarts"].as_u64())
        .flatten()
}

fn observed(steps: &[StepRow], name: &str) -> laravel::Result<Option<(Value, i64)>> {
    let Some(step) = steps
        .iter()
        .find(|step| step.name == name && step.status == "done")
    else {
        return Ok(None);
    };
    let (Some(output), Some(done_ms)) = (step.output.as_deref(), step.done_ms) else {
        return Ok(None);
    };
    let seen =
        serde_json::from_str(output).map_err(|_| crate::engine::fail("engine.evidence_invalid"))?;
    Ok(Some((seen, done_ms)))
}

fn read(name: String, at: &Value, unit: &str, not_before_ms: Option<i64>) -> Next {
    let mut spec = json!({
        "action": "systemd.unit.read", "observe": true,
        "input": {"at": at, "unit": unit, "budget_ms": 5000, "stability": true},
    });
    if unit.contains('@') {
        spec["input"]["template"] = json!(true);
    }
    if let Some(at) = not_before_ms {
        spec["not_before_ms"] = json!(at);
    }
    Next::Step { name, spec }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn step(name: &str, output: Value, done_ms: i64) -> StepRow {
        StepRow {
            id: 1,
            name: name.into(),
            node_id: 2,
            action: "systemd.unit.read".into(),
            target: "2".into(),
            after: "[]".into(),
            status: "done".into(),
            sends: 1,
            budget_ms: 5_000,
            resend_ms: 1_000,
            first_sent_ms: None,
            resend_at_ms: None,
            done_ms: Some(done_ms),
            output: Some(output.to_string()),
            error_code: None,
            first_order_expires_ms: None,
            optional: 0,
            on_failure: 0,
            success: None,
        }
    }

    fn name(next: &Stability) -> (String, Value) {
        match next {
            Stability::Read(Next::Step { name, spec }) => (name.clone(), spec.clone()),
            _ => panic!("expected a read"),
        }
    }

    #[test]
    fn reads_every_unit_then_reads_each_again_after_the_delay() {
        let at = json!({"instance": {"project": "orbit-instances", "name": "instance-7"}});
        let units = [
            "orbit-frankenphp.service".to_owned(),
            "orbit-process-4-queue.service".to_owned(),
        ];
        let running = |count: u64| json!({"active_state": "active", "n_restarts": count});
        let (first, spec) = name(&pair(&[], "units", &at, &units).unwrap());
        assert_eq!(first, "units-restarts-0");
        assert_eq!(
            spec["input"],
            json!({"at": at, "unit": units[0], "budget_ms": 5000, "stability": true})
        );
        assert!(spec["not_before_ms"].is_null());

        let mut steps = vec![
            step("units-restarts-0", running(0), 1_000),
            step("units-restarts-1", running(2), 3_000),
        ];
        let (second, spec) = name(&pair(&steps, "units", &at, &units).unwrap());
        assert_eq!(
            (second.as_str(), &spec["not_before_ms"]),
            ("units-stable-0", &json!(11_000))
        );
        steps.push(step("units-stable-0", running(0), 11_000));
        let (_, spec) = name(&pair(&steps, "units", &at, &units).unwrap());
        assert_eq!(spec["not_before_ms"], json!(13_000));

        steps.push(step("units-stable-1", running(2), 13_000));
        assert!(matches!(
            pair(&steps, "units", &at, &units).unwrap(),
            Stability::Stable
        ));
        // A restart between the reads, or a unit waiting to restart, fails the pair.
        for later in [
            running(3),
            json!({"active_state": "activating", "n_restarts": 2}),
        ] {
            steps[3] = step("units-stable-1", later, 13_000);
            assert!(matches!(
                pair(&steps, "units", &at, &units).unwrap(),
                Stability::Restarted
            ));
        }
        let inactive = [step(
            "units-restarts-0",
            json!({"active_state": "failed", "n_restarts": 0}),
            1_000,
        )];
        assert!(matches!(
            pair(&inactive, "units", &at, &units).unwrap(),
            Stability::Restarted
        ));
    }
}
