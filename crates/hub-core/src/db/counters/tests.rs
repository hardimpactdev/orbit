use serde_json::json;

use super::*;
use crate::db::{activities, transaction};

const SECRET: &str = "ghp_0123456789abcdefghijklmnopqrstuvwxyz";

/// A command by `caller` that took 2 milliseconds, failed with `code` if there is one.
fn command(name: &str, caller: Option<&str>, code: Option<&str>) -> NewActivity {
    NewActivity {
        request_id: uuid::Uuid::new_v4().to_string(),
        command: name.into(),
        method: "POST".into(),
        path: format!("/api/v1/things/{SECRET}"),
        status: if code.is_some() { FAILED } else { SUCCEEDED },
        http_status: None,
        error_code: code.map(str::to_owned),
        message: Some(SECRET.into()),
        caller_node: caller.map(str::to_owned),
        caller_ip: None,
        target_node: None,
        target_type: None,
        target_id: None,
        operation_id: None,
        duration_ms: 2,
        properties: json!({"input": SECRET}),
        created_at: Utc::now(),
    }
}

async fn record(activity: &NewActivity) {
    activities::insert(activity).await.unwrap();
}

async fn recorded() -> i64 {
    let count = sql("SELECT count(*) FROM activities").unwrap().scalar();
    count.await.unwrap().unwrap()
}

/// The series that counted something, as their labels and value.
fn counted<const LABELS: usize>(series: &[Series<LABELS>]) -> Vec<(String, u64)> {
    let counted = series.iter().filter(|one| one.value > 0);
    counted
        .map(|one| (one.labels.join(" "), one.value))
        .collect()
}

fn owned(expected: &[(&str, u64)]) -> Vec<(String, u64)> {
    let owned = |(labels, value): &(&str, u64)| ((*labels).to_owned(), *value);
    expected.iter().map(owned).collect()
}

#[laravel::test(app = crate::testing::testing)]
async fn a_recorded_command_counts_once_with_its_caller_result_and_error() {
    record(&command("node:update", Some("web-1"), None)).await;
    record(&command(
        "node:update",
        Some("web-1"),
        Some("node.unreachable"),
    ))
    .await;
    record(&command("release:alert", None, None)).await;
    // Failed without a code, as when the answer was no JSON.
    let bare = NewActivity {
        status: FAILED,
        ..command("node:update", Some("web-2"), None)
    };
    record(&bare).await;
    // A succeeded one can name the error of what it reports on. That is no error of the command.
    let reports = NewActivity {
        status: SUCCEEDED,
        ..command("hub:auto-release:pause", None, Some("hub.release_failed"))
    };
    record(&reports).await;

    let all = read().await.unwrap();
    let commands = [
        ("hub:auto-release:pause orbit succeeded", 1),
        ("node:update web-1 failed", 1),
        ("node:update web-1 succeeded", 1),
        ("node:update web-2 failed", 1),
        ("release:alert orbit succeeded", 1),
    ];
    assert_eq!(counted(&all.commands), owned(&commands));
    let errors = [
        ("node:update node.unreachable", 1),
        ("node:update unknown", 1),
    ];
    assert_eq!(counted(&all.command_errors), owned(&errors));
    let took: Vec<_> = all
        .command_durations
        .iter()
        .map(|one| (one.labels[0].as_str(), one.cumulative[BOUNDS], one.sum_ms))
        .collect();
    let expected = [
        ("hub:auto-release:pause", 1, 2),
        ("node:update", 3, 6),
        ("release:alert", 1, 2),
    ];
    assert_eq!(took, expected);
    // The first count of a series has no zero. The other result of its command and caller stands at zero from then on.
    let zero = |labels: [&str; 3]| {
        let mut found = all.commands.iter();
        let found = found.find(|one| one.labels == labels).unwrap();
        (found.value, found.baseline.zero)
    };
    assert_eq!(zero(["release:alert", HUB, SUCCEEDED]), (1, false));
    assert_eq!(zero(["release:alert", HUB, FAILED]), (0, true));
}

#[laravel::test(app = crate::testing::testing)]
async fn a_successful_read_counts_nothing_and_a_refused_one_counts() {
    for method in ["GET", "HEAD"] {
        let read = |code| NewActivity {
            method: method.into(),
            ..command("node:show", Some("web-1"), code)
        };
        record(&read(None)).await;
        assert_eq!(recorded().await, 1);
        let all = super::read().await.unwrap();
        assert!(all.commands.is_empty() && all.command_durations.is_empty());
        record(&read(Some("not_found"))).await;
        let all = super::read().await.unwrap();
        assert_eq!(
            counted(&all.commands),
            owned(&[("node:show web-1 failed", 1)])
        );
        for table in ["activities", "counters", "counter_labels"] {
            let table = match table {
                "activities" => sql("DELETE FROM activities"),
                "counters" => sql("DELETE FROM counters"),
                _ => sql("DELETE FROM counter_labels"),
            };
            table.unwrap().delete().await.unwrap();
        }
    }
}

/// A record and its count stand or fall together, whichever of them the database refuses.
#[laravel::test(app = crate::testing::testing)]
async fn a_record_that_fails_counts_nothing_and_a_count_that_fails_records_nothing() {
    let one = command("node:update", Some("web-1"), Some("node.unreachable"));
    for (refuse, allow) in [
        (
            "CREATE TRIGGER refused AFTER INSERT ON activities BEGIN SELECT RAISE(ABORT, 'full'); END",
            "DROP TRIGGER refused",
        ),
        (
            "CREATE TRIGGER refused BEFORE INSERT ON counters WHEN NEW.series = 'command_errors'
             BEGIN SELECT RAISE(ABORT, 'full'); END",
            "DROP TRIGGER refused",
        ),
    ] {
        sql(refuse).unwrap().statement().await.unwrap();
        assert!(activities::insert(&one).await.is_err());
        sql(allow).unwrap().statement().await.unwrap();
        assert_eq!(recorded().await, 0);
        let all = read().await.unwrap();
        assert!(all.commands.is_empty() && all.command_errors.is_empty());
        assert!(all.command_durations.is_empty());
    }
    // So does what the caller's own transaction takes back.
    let undone = transaction(async |_| {
        activities::insert(&one).await?;
        Err::<(), _>(laravel::Error::msg("roll back"))
    });
    assert!(undone.await.is_err());
    assert_eq!(recorded().await, 0);
    assert!(read().await.unwrap().commands.is_empty());
}

/// Only the first commands, callers and codes have series of their own, and nothing that looks like input ever does.
#[laravel::test(app = crate::testing::testing)]
async fn labels_of_commands_are_bounded_and_never_hold_what_was_sent() {
    // What no constant looks like takes no place.
    let path = format!("/api/v1/nope/{SECRET}");
    for sent in [path.as_str(), SECRET, "Delete \"it\"\nall", "", "Node:Show"] {
        record(&command(sent, Some("web-1"), Some(sent))).await;
    }
    for n in 0..=COMMANDS {
        record(&command(&format!("thing:do-{n}"), None, None)).await;
    }
    let all = read().await.unwrap();
    let of = |labels: [&str; 3]| {
        let mut found = all.commands.iter();
        found.find(|one| one.labels == labels).map(|one| one.value)
    };
    assert_eq!(of([OTHER, "web-1", FAILED]), Some(5));
    let (last, late) = (
        format!("thing:do-{}", COMMANDS - 1),
        format!("thing:do-{COMMANDS}"),
    );
    assert_eq!(of([&last, HUB, SUCCEEDED]), Some(1));
    assert_eq!(of([&late, HUB, SUCCEEDED]), None);
    assert_eq!(of([OTHER, HUB, SUCCEEDED]), Some(1), "the 129th command");
    assert_eq!(all.command_durations.len() as i64, COMMANDS + 1);
    assert_eq!(counted(&all.command_errors), owned(&[("other other", 5)]));

    // Beyond the pairs of a command with a caller or a code, the command keeps its name.
    for n in 0..CALLERS {
        let (caller, code) = (format!("node-{n}"), format!("thing.failed_{n}"));
        record(&command("thing:do-0", Some(&caller), Some(&code))).await;
    }
    let all = read().await.unwrap();
    let series = |own: &dyn Fn(&str) -> bool| {
        let callers = all.commands.iter().filter(|one| own(&one.labels[1]));
        let pairs: std::collections::BTreeSet<_> = callers
            .map(|one| (&one.labels[0], &one.labels[1]))
            .collect();
        pairs.len() as i64
    };
    assert_eq!(series(&|caller| caller != OTHER), CALLERS);
    let codes = all.command_errors.iter();
    let codes = codes.filter(|one| one.labels[1] != OTHER).count();
    assert_eq!(codes as i64, CODES);
    let failed = all.commands.iter();
    let failed = failed.filter(|one| one.labels[0] == "thing:do-0" && one.labels[2] == FAILED);
    assert_eq!(failed.map(|one| one.value).sum::<u64>(), CALLERS as u64);

    let stored = sql(
        "SELECT group_concat(concat_ws(' ', series, label_1, label_2, label_3), ' ') FROM counters",
    );
    let stored: String = stored.unwrap().scalar().await.unwrap().unwrap();
    for sent in ["ghp_", "/api", "Delete", "Node:Show"] {
        assert!(!stored.contains(sent), "{sent}");
    }
}

#[laravel::test(app = crate::testing::testing)]
async fn durations_of_commands_land_in_steps_from_a_millisecond_to_a_minute() {
    for (took, step) in [
        (-5, 0),
        (0, 0),
        (1, 0),
        (2, 1),
        (1500, 9),
        (60_000, 11),
        (60_001, 12),
    ] {
        let name = format!("took:ms-{took}");
        let name = name.replace("--", "-minus-");
        record(&NewActivity {
            duration_ms: took,
            ..command(&name, None, None)
        })
        .await;
        let all = read().await.unwrap();
        let mut found = all.command_durations.iter();
        let own = found.find(|one| one.labels[0] == name).unwrap();
        let expected: [u64; BOUNDS + 1] = std::array::from_fn(|i| u64::from(i >= step));
        assert_eq!(own.cumulative, expected, "{took}");
        assert_eq!(own.sum_ms, u64::try_from(took).unwrap_or(0));
    }
    let steps = COMMAND_BOUNDS.map(bound_label);
    assert_eq!([&steps[0], &steps[1], &steps[9]], ["0.001", "0.005", "5"]);
}

/// The first schedules have series of their own, and a run without a known start has no duration.
#[laravel::test(app = crate::testing::testing)]
async fn schedules_are_bounded_and_a_run_without_a_start_has_no_duration() {
    let at = Utc::now();
    let ran = async |id: &str, status: &str, took: Option<i64>| {
        let start = took.map(|seconds| at - TimeDelta::seconds(seconds));
        transaction(async |_| count_schedule_run(id, status, start, at).await)
            .await
            .unwrap();
    };
    for n in 0..SCHEDULES + 2 {
        ran(&format!("schedule-{n}"), SUCCEEDED, Some(90)).await;
    }
    ran("schedule-0", FAILED, None).await;
    ran("schedule-0", Status::Cancelled.as_str(), Some(7 * 3600)).await;
    // The clock was set back.
    ran("schedule-0", FAILED, Some(-60)).await;

    let all = read().await.unwrap();
    let own: Vec<_> = counted(&all.schedule_runs)
        .into_iter()
        .filter(|(labels, _)| labels.starts_with("schedule-0 ") || labels.starts_with(OTHER))
        .collect();
    let expected = [
        ("other succeeded", 2),
        ("schedule-0 cancelled", 1),
        ("schedule-0 failed", 2),
        ("schedule-0 succeeded", 1),
    ];
    assert_eq!(own, owned(&expected));
    assert_eq!(all.schedule_durations.len() as i64, SCHEDULES + 1);
    let mut found = all.schedule_durations.iter();
    let own = found.find(|one| one.labels[0] == "schedule-0").unwrap();
    // Up to a second, up to 5 minutes and above 6 hours.
    assert_eq!(own.cumulative, [1, 1, 1, 1, 1, 2, 2, 2, 2, 2, 2, 2, 3]);
    assert_eq!(own.sum_ms, (90 + 7 * 3600) * 1000);
}
