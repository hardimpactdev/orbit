use orbit_proto::process_states::Observed;

use super::*;

const NODE: &str = "n1";

fn at(seconds: i64) -> DateTime<Utc> {
    DateTime::from_timestamp(1_798_600_000 + seconds, 0).unwrap()
}

fn saw(process: u64, state: State) -> Observed {
    Observed {
        process,
        instance: None,
        state,
        since: Some(at(0)),
        restarts: 1,
        exit_code: None,
        cpu_millis: None,
        memory_bytes: None,
    }
}

fn report(
    run: Uuid,
    seq: u64,
    after: Option<u64>,
    looked: i64,
    changed: &[Observed],
    gone: &[u64],
) -> Report {
    Report {
        run,
        seq,
        after,
        looked_at: at(looked),
        changed: changed.to_vec(),
        gone: gone.iter().map(|id| (None, *id)).collect(),
    }
}

#[test]
fn a_report_that_comes_late_or_twice_changes_nothing() {
    let states = ProcessStates::default();
    let run = Uuid::new_v4();
    let state = |process: u64, now: i64| {
        let (seen, last) = states.last(NODE, (None, process), at(now));
        (
            seen.map(|seen| seen.state),
            last.map(|last| (last - at(0)).num_seconds()),
        )
    };
    let take = |report: Report, now: i64| states.take(NODE, report, at(now)).ok;

    assert!(
        !take(report(run, 1, Some(0), 0, &[], &[]), 0),
        "a Hub that just started has nothing to go on from"
    );
    let first = report(
        run,
        2,
        None,
        0,
        &[saw(1, State::Running), saw(2, State::Running)],
        &[],
    );
    assert!(take(first.clone(), 1));
    let second = report(run, 3, Some(2), 60, &[saw(1, State::Failed)], &[2]);
    assert!(take(second.clone(), 61));
    assert_eq!(state(1, 62), (Some(State::Failed), Some(60)));
    assert_eq!(state(2, 62), (None, Some(0)), "when it was seen last stays");

    // The same again, an older one, and one of the run before this agent's.
    assert!(take(second, 100));
    assert!(take(first, 100));
    let former = report(Uuid::new_v4(), 90, None, 30, &[saw(1, State::Running)], &[]);
    assert!(take(former, 100));
    assert_eq!(state(1, 101), (Some(State::Failed), Some(60)));
    // None of them counts as a look either.
    assert_eq!(state(1, 61 + 150), (None, Some(60)));

    assert!(!take(report(run, 5, Some(4), 120, &[], &[]), 121), "a gap");
    assert!(take(report(run, 6, Some(3), 120, &[], &[]), 121));
    assert_eq!(
        state(1, 122),
        (Some(State::Failed), Some(120)),
        "a look that found nothing new is a look"
    );

    // An old report says nothing new, also once the last look does not count any more.
    let old = report(Uuid::new_v4(), 1, None, 0, &[saw(1, State::Running)], &[]);
    for now in [130, 400] {
        assert!(take(old.clone(), now));
    }
    assert_eq!(state(1, 131), (Some(State::Failed), Some(120)));
    assert_eq!(state(1, 401), (None, Some(120)));
    // Nor does it to a Hub that holds nothing: what it saw is as old as it was.
    let fresh = ProcessStates::default();
    assert!(fresh.take(NODE, old, at(400)).ok);
    assert_eq!(fresh.last(NODE, (None, 1), at(401)), (None, Some(at(0))));
    // A new agent goes on from either, since it looked later. A clock that is ahead does not keep what it saw any longer.
    for states in [&states, &fresh] {
        let next = report(
            Uuid::new_v4(),
            1,
            None,
            4000,
            &[saw(1, State::Running)],
            &[],
        );
        assert!(states.take(NODE, next, at(410)).ok);
        let of = |now: i64| states.last(NODE, (None, 1), at(now));
        assert_eq!(of(411), (Some(saw(1, State::Running)), Some(at(410))));
        assert_eq!(of(410 + 150).0, None);
    }
}

#[test]
fn what_is_gone_is_forgotten_in_the_end() {
    let states = ProcessStates::default();
    let run = Uuid::new_v4();
    let full = |seq, looked, seen: &[Observed]| report(run, seq, None, looked, seen, &[]);
    states.take(NODE, full(1, 0, &[saw(1, State::Running)]), at(0));
    let month = REMEMBERED.num_seconds();
    states.take(NODE, full(2, month - 1, &[]), at(month - 1));
    assert_eq!(
        states.last(NODE, (None, 1), at(month - 1)),
        (None, Some(at(0)))
    );
    states.take(NODE, full(3, month, &[]), at(month));
    assert_eq!(states.last(NODE, (None, 1), at(month)), (None, None));
}

#[laravel::test(app = crate::testing::testing)]
async fn a_node_reports_over_the_bus_and_only_a_report_is_taken(app: laravel::Application) {
    let state = crate::testing::state(&app).await;
    crate::testing::ensure_node(NODE).await;
    crate::db::set_nats_key(NODE, NODE).await.unwrap();
    answer_nodes(&state);
    let ask = async |payload: Vec<u8>| {
        let answer = state.asks.test_ask(ask::PROCESS_STATES, NODE, payload);
        let answer = answer.await.map_err(|refusal| refusal.code)?;
        Ok::<_, String>(String::from_utf8(answer.to_vec()).unwrap())
    };
    let run = Uuid::new_v4();
    let text = |report: &Report| serde_json::to_vec(report).unwrap();
    let at_now = |report| Report {
        looked_at: Utc::now(),
        ..report
    };
    let first = at_now(report(run, 1, None, 0, &[saw(1, State::Running)], &[]));
    assert_eq!(ask(text(&first)).await.unwrap(), r#"{"ok":true}"#);
    let unknown = at_now(report(run, 9, Some(8), 0, &[], &[]));
    assert_eq!(ask(text(&unknown)).await.unwrap(), r#"{"ok":false}"#);
    let many: Vec<u64> = (0..=MAX_PROCESSES as u64).collect();
    let flood = report(run, 2, Some(1), 0, &[], &many);
    assert_eq!(ask(text(&flood)).await.unwrap_err(), INVALID);
    let malformed = ask(b"synthetic-secret".to_vec()).await;
    assert_eq!(malformed.unwrap_err(), INVALID);
    let (seen, _) = state.process_states.last(NODE, (None, 1), Utc::now());
    assert_eq!(seen, Some(saw(1, State::Running)));
}
