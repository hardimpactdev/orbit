//! Receipt fence for the existing-target launch coordinator.
use crate::firewall_ingress::PhpIngress;
use laravel::{
    axum::{Extension, Json, extract::rejection::JsonRejection, http::StatusCode},
    time::Timestamp,
};
use serde::Deserialize;
use serde_json::{Value, json};

#[derive(Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Attempt {
    parent: i64,
    child: i64,
    run: String,
    environment: String,
    incarnation: String,
    project: String,
    thread: String,
    message: String,
}

#[derive(Deserialize)]
struct Acceptance {
    attempt: Attempt,
    accepted_at: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Next {
    Wait,
    ReadBack,
    RetireCopy,
    Publish(Timestamp),
}

impl Attempt {
    fn valid(&self) -> bool {
        self.parent > 0
            && self.child > 0
            && self.parent != self.child
            && [
                &self.run,
                &self.environment,
                &self.incarnation,
                &self.project,
                &self.thread,
                &self.message,
            ]
            .into_iter()
            .all(|value| !value.is_empty() && value.len() <= 1024)
    }

    fn settle(
        &self,
        observed: Option<Acceptance>,
        child_settled: bool,
        copy_retired: bool,
    ) -> Next {
        if !child_settled {
            return Next::Wait;
        }
        if !copy_retired {
            return Next::RetireCopy;
        }
        let accepted_at = observed
            .filter(|reply| &reply.attempt == self)
            .and_then(|reply| reply.accepted_at.parse().ok());
        accepted_at.map_or(Next::ReadBack, Next::Publish)
    }
}

#[derive(Deserialize)]
pub(super) struct LaunchSettlement {
    expected: Attempt,
    observed: Option<Acceptance>,
    child_settled: bool,
    copy_retired: bool,
}

/// Evaluate the admitted parent's next action after an exact child read.
/// The caller takes the launch lock and supplies the durable child and copy
/// state. An unresolved send can advance only through readback.
pub(super) async fn settlement(
    Extension(_ingress): Extension<PhpIngress>,
    input: Result<Json<LaunchSettlement>, JsonRejection>,
) -> Result<Json<Value>, StatusCode> {
    let Json(input) = input.map_err(|error| error.status())?;
    if !input.expected.valid() {
        return Err(StatusCode::UNPROCESSABLE_ENTITY);
    }
    Ok(Json(
        match input
            .expected
            .settle(input.observed, input.child_settled, input.copy_retired)
        {
            Next::Wait => json!({"next": "wait"}),
            Next::ReadBack => json!({"next": "read_back"}),
            Next::RetireCopy => json!({"next": "retire_copy"}),
            Next::Publish(at) => json!({"next": "publish", "accepted_at": at.to_string()}),
        },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_attempt_and_retired_copy_are_required_for_publication() {
        let expected = Attempt {
            parent: 10,
            child: 11,
            run: "run".into(),
            environment: "env".into(),
            incarnation: "witness.1".into(),
            project: "project".into(),
            thread: "thread".into(),
            message: "message".into(),
        };
        let observed = |attempt| {
            Some(Acceptance {
                attempt,
                accepted_at: "2026-12-02T00:00:00Z".into(),
            })
        };
        assert_eq!(
            expected.settle(observed(expected.clone()), false, false),
            Next::Wait
        );
        assert_eq!(
            expected.settle(observed(expected.clone()), true, false),
            Next::RetireCopy
        );
        assert_eq!(expected.settle(None, true, true), Next::ReadBack);
        assert_eq!(
            expected.settle(
                observed(Attempt {
                    incarnation: "witness.2".into(),
                    ..expected.clone()
                }),
                true,
                true
            ),
            Next::ReadBack,
        );
        assert_eq!(
            expected.settle(observed(expected.clone()), true, true),
            Next::Publish("2026-12-02T00:00:00Z".parse().unwrap()),
        );
    }
}
