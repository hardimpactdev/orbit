use super::*;

fn fact(thread: &str, id: &str, event: Event) -> Observation {
    Observation {
        instance_id: 7,
        event_id: id.into(),
        thread_id: thread.into(),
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
    fact(
        "t",
        &format!("end-{n}"),
        Event::TurnFinished { run_id: run(n) },
    )
}

fn settled(n: u32) -> Observation {
    fact(
        "t",
        &format!("settled-{n}"),
        Event::WorkSettled { run_id: run(n) },
    )
}

fn stop(n: u32) -> Observation {
    fact(
        "t",
        &format!("stop-{n}"),
        Event::TurnStopped { run_id: run(n) },
    )
}

fn question(id: &str) -> Observation {
    let event = Event::Input {
        request_id: id.into(),
        run_id: Some(run(1)),
    };
    fact("t", &format!("asks-{id}"), event)
}

fn answered(id: &str) -> Observation {
    let event = Event::Cleared {
        request_id: id.into(),
    };
    fact("t", &format!("answered-{id}"), event)
}

async fn note(chats: &Chats, facts: &[Observation]) {
    for fact in facts {
        chats.publish(fact).await;
    }
    chats.commit();
}

/// What the Hub is told when it takes everything.
fn told(chats: &Chats) -> Vec<String> {
    std::iter::from_fn(|| {
        let next = chats.next()?;
        chats.taken(&next);
        Some(next.event_id.clone())
    })
    .collect()
}

/// What the Hub is told when it is back.
fn told_again(chats: &Chats) -> Vec<String> {
    chats.again();
    told(chats)
}

fn chats() -> Chats {
    Chats::new(PAUSE)
}

fn seen(runs: bool) -> HashMap<String, bool> {
    HashMap::from([("t".to_owned(), runs)])
}

#[tokio::test]
async fn only_what_is_true_now_is_kept_however_much_happened() {
    let chats = chats();
    for n in 1..=40 {
        let id = n.to_string();
        let each = [end(n), settled(n), question(&id), answered(&id)];
        note(&chats, &each).await;
    }
    note(&chats, &[question("open")]).await;
    // Nobody heard of the forty questions, so nobody hears that they were answered.
    let now = ["end-40", "settled-40", "asks-open"];
    assert_eq!(told(&chats), now);
    assert_eq!(told(&chats), [""; 0]);
    assert_eq!(told_again(&chats), now);

    note(&chats, &[end(40), settled(40), question("open")]).await;
    assert_eq!(told(&chats), [""; 0], "a repeat is nothing new");
    note(&chats, &[end(41)]).await;
    assert_eq!(told_again(&chats), ["end-41", "asks-open"]);
}

#[tokio::test]
async fn an_answered_request_is_told_once_to_whoever_may_take_it_for_open() {
    let chats = chats();
    let from_before = Observation {
        initial: true,
        ..question("before")
    };
    note(&chats, &[question("a"), from_before]).await;
    // "a" is on its way when it is answered: the Hub may or may not have it.
    let on_its_way = chats.next().unwrap();
    assert_eq!(on_its_way.event_id, "asks-a");
    note(&chats, &[answered("a"), answered("before"), end(1)]).await;
    chats.taken(&on_its_way);
    let resolved = ["answered-a", "answered-before", "end-1"];
    assert_eq!(told(&chats), resolved);
    assert_eq!(told_again(&chats), ["end-1"]);
}

#[tokio::test]
async fn a_run_counts_as_stopped_once_nothing_says_that_it_goes_on() {
    // Conn says so, its Conn Server is gone, or a new Conn Server knows nothing of it or goes on in another run.
    type Way = fn(&Chats);
    let ways: [(&str, Way); 4] = [
        ("gone", |chats| chats.unreachable()),
        ("unknown", |chats| chats.synchronized(&HashMap::new())),
        ("no run", |chats| chats.synchronized(&seen(false))),
        ("another", |chats| {
            chats.running(stop(3));
            chats.synchronized(&seen(true));
        }),
    ];
    for (way, happens) in ways {
        let chats = chats();
        note(&chats, &[end(1), settled(1)]).await;
        chats.running(stop(2));
        chats.synchronized(&seen(true));
        chats.commit();
        assert_eq!(told(&chats), ["end-1", "settled-1"], "{way}: it runs");
        happens(&chats);
        chats.commit();
        assert_eq!(told(&chats), ["stop-2"], "{way}");
        // The end it had after all takes the place of that.
        note(&chats, &[end(2)]).await;
        assert_eq!(told_again(&chats), ["end-2"], "{way}");
    }

    // The Conn Server was there all along.
    let chats = chats();
    note(&chats, &[end(1)]).await;
    chats.running(stop(2));
    chats.unreachable();
    chats.running(stop(2));
    chats.synchronized(&seen(true));
    chats.commit();
    assert_eq!(told(&chats), ["end-1"]);
}

#[tokio::test]
async fn a_chat_that_left_conn_goes_once_the_hub_knows_its_end() {
    let chats = chats();
    note(&chats, &[end(1)]).await;
    chats.synchronized(&HashMap::new());
    chats.commit();
    assert_eq!(told(&chats), ["end-1"]);
    chats.synchronized(&HashMap::new());
    assert!(chats.known().chats.is_empty());
}

#[tokio::test]
async fn nothing_is_told_while_a_snapshot_is_noted_in_part() {
    let chats = chats();
    chats.publish(&question("a")).await;
    assert!(chats.next().is_none());
    chats.publish(&end(1)).await;
    chats.commit();
    assert_eq!(told(&chats), ["end-1", "asks-a"]);
}
