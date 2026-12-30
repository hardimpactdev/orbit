use super::*;

fn fact(id: &str, event: Event) -> Observation {
    Observation {
        instance_id: 7,
        event_id: id.into(),
        thread_id: "t".into(),
        project_id: "p".into(),
        delegated: false,
        occurred_at: Utc::now(),
        initial: false,
        event,
    }
}

fn run(n: u32) -> String {
    format!("run:t:{n}")
}

fn end(n: u32) -> Observation {
    fact(&format!("end-{n}"), Event::TurnFinished { run_id: run(n) })
}

fn settled(n: u32) -> Observation {
    let event = Event::WorkSettled { run_id: run(n) };
    fact(&format!("settled-{n}"), event)
}

/// Conn's word on a run that did not end.
fn stands(n: u32, standing: Standing) -> Observation {
    let event = Event::Current {
        run_id: run(n),
        standing,
        requests: Vec::new(),
    };
    fact(&format!("stands-{n}"), event)
}

fn question(id: &str) -> Observation {
    let event = Event::Input {
        request_id: id.into(),
        run_id: Some(run(1)),
    };
    fact(&format!("asks-{id}"), event)
}

fn answered(id: &str) -> Observation {
    let event = Event::Cleared {
        request_id: id.into(),
    };
    fact(&format!("answered-{id}"), event)
}

async fn note(chats: &Chats, facts: &[Observation]) {
    for fact in facts {
        chats.publish(fact).await;
    }
    chats.commit();
}

/// Conn told of all its chats: of this one, with a run that goes on or none.
fn synchronized(chats: &Chats, goes_on: Option<bool>) {
    let seen = goes_on.map(|goes_on| ("t".to_owned(), goes_on));
    chats.synchronized(&seen.into_iter().collect());
    chats.commit();
}

/// What the Hub is told when it takes everything: each statement as its run, standing and requests, and else the event's ID.
fn told(chats: &Chats) -> Vec<String> {
    std::iter::from_fn(|| {
        let next = chats.next()?;
        chats.taken(&next);
        Some(match &next.observation.event {
            Event::Current {
                run_id,
                standing,
                requests,
            } => {
                let open: Vec<_> = requests.iter().map(|it| it.request_id.as_str()).collect();
                format!("{run_id} {standing:?} {open:?}")
            }
            _ => next.observation.event_id.clone(),
        })
    })
    .collect()
}

/// What the Hub is told when it is back.
fn told_again(chats: &Chats) -> Vec<String> {
    chats.again();
    told(chats)
}

#[tokio::test]
async fn only_what_is_true_now_is_kept_however_much_happened() {
    let chats = Chats::default();
    for n in 1..=40 {
        let id = n.to_string();
        let each = [
            stands(n, Standing::Running),
            question(&id),
            answered(&id),
            end(n),
            settled(n),
        ];
        note(&chats, &each).await;
    }
    note(&chats, &[question("open")]).await;
    let now = [
        "end-40",
        "settled-40",
        "asks-open",
        r#"run:t:40 Settled ["open"]"#,
    ];
    assert_eq!(told(&chats), now);
    assert_eq!(told(&chats), [""; 0]);
    assert_eq!(told_again(&chats), now);

    note(&chats, &[end(40), settled(40), question("open")]).await;
    assert_eq!(told(&chats), [""; 0], "a repeat is nothing new");
}

/// Each statement names the newest run, so an old settle never reads as the end of what goes on now.
#[tokio::test]
async fn the_statement_follows_the_newest_run_past_an_old_settle() {
    let chats = Chats::default();
    note(&chats, &[stands(1, Standing::Running)]).await;
    assert_eq!(told(&chats), ["run:t:1 Running []"]);
    note(&chats, &[end(1)]).await;
    assert_eq!(told(&chats), ["end-1", "run:t:1 Ended []"]);
    note(&chats, &[settled(1)]).await;
    assert_eq!(told(&chats), ["settled-1", "run:t:1 Settled []"]);

    note(&chats, &[stands(2, Standing::Running)]).await;
    assert_eq!(told(&chats), ["run:t:2 Running []"]);
    let whole = ["end-1", "settled-1", "run:t:2 Running []"];
    assert_eq!(told_again(&chats), whole);
    // What settled before the run began says nothing of it.
    note(&chats, &[fact("late", settled(1).event)]).await;
    assert_eq!(told_again(&chats), ["end-1", "late", "run:t:2 Running []"]);

    // A stop is no settle. The wait after it brings one, and Conn's repeat of the stop takes nothing back.
    let stop = stands(2, Standing::Stopped);
    note(&chats, std::slice::from_ref(&stop)).await;
    assert_eq!(told(&chats), ["run:t:2 Stopped []"]);
    note(&chats, &[settled(2)]).await;
    assert_eq!(told(&chats), ["settled-2", "run:t:2 Settled []"]);
    note(&chats, &[stop]).await;
    assert_eq!(told(&chats), [""; 0]);
}

/// The answer to a request shows in the statement, whether the Hub had the request from this relay, from an earlier one or not.
#[tokio::test]
async fn the_statement_has_every_open_request_and_no_other() {
    let chats = Chats::default();
    let running = stands(1, Standing::Running);
    note(&chats, &[running, question("a"), question("b")]).await;
    let on_its_way = chats.next().unwrap();
    assert_eq!(on_its_way.observation.event_id, "asks-a");
    note(&chats, &[answered("a"), answered("of an earlier agent")]).await;
    chats.taken(&on_its_way);
    assert_eq!(told(&chats), ["asks-b", r#"run:t:1 Running ["b"]"#]);
    note(&chats, &[answered("b")]).await;
    assert_eq!(told(&chats), ["run:t:1 Running []"]);
}

#[tokio::test]
async fn a_run_stands_as_running_only_while_conn_says_so() {
    // The next Conn Server does not know the chat, knows no run of it that goes on, or goes on in another run.
    for (goes_on, now) in [
        (None, "run:t:2 Stopped []"),
        (Some(false), "run:t:2 Stopped []"),
        (Some(true), "run:t:3 Running []"),
    ] {
        let chats = Chats::default();
        note(&chats, &[end(1), stands(2, Standing::Running)]).await;
        synchronized(&chats, Some(true));
        assert_eq!(told(&chats), ["end-1", "run:t:2 Running []"]);
        if goes_on == Some(true) {
            chats.publish(&stands(3, Standing::Running)).await;
        }
        synchronized(&chats, goes_on);
        assert_eq!(told(&chats), [now]);
        // The end it had after all counts.
        note(&chats, &[end(3)]).await;
        assert_eq!(told_again(&chats), ["end-3", "run:t:3 Ended []"]);
    }
}

/// While nobody can tell, the chats stand as neither running nor settled, and afterwards as Conn says.
#[tokio::test]
async fn a_conn_server_that_is_gone_leaves_every_chat_unreachable() {
    for (before, then) in [
        (stands(2, Standing::Running), "run:t:2 Running []"),
        (end(2), "run:t:2 Ended []"),
    ] {
        let chats = Chats::default();
        let goes_on = matches!(before.event, Event::Current { .. });
        note(&chats, &[before]).await;
        told(&chats);
        for _ in 0..2 {
            chats.unreachable();
            chats.commit();
        }
        assert_eq!(told(&chats), ["run:t:2 Unreachable []"]);
        synchronized(&chats, Some(goes_on));
        assert_eq!(told(&chats), [then]);
    }
}

#[tokio::test]
async fn a_chat_that_left_conn_goes_once_the_hub_knows_how_it_stands() {
    let chats = Chats::default();
    note(&chats, &[end(1)]).await;
    synchronized(&chats, None);
    assert_eq!(told(&chats), ["end-1", "run:t:1 Ended []"]);
    synchronized(&chats, None);
    assert!(chats.known().chats.is_empty());
}

#[tokio::test]
async fn nothing_is_told_while_a_snapshot_is_noted_in_part() {
    let chats = Chats::default();
    chats.publish(&question("a")).await;
    assert!(chats.next().is_none());
    chats.publish(&end(1)).await;
    chats.commit();
    let whole = ["end-1", "asks-a", r#"run:t:1 Ended ["a"]"#];
    assert_eq!(told(&chats), whole);
}
