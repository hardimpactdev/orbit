//! The brief proposal card: what it shows, the in-memory editor and its revalidation, Cancel,
//! read-only chats, malformed proposals, reopening and older history pages.

use super::*;
use crate::chat::{BriefCardModel, ProposedWork};

const THREAD: &str = "thread-selected";
const OTHER_THREAD: &str = "thread-failed";
const ITEM: &str = "proposal-1";
const TITLE: &str = "Restart reconstruction";
const CARD: &str = "Brief proposal, Restart reconstruction";
const BASE_COMMIT: &str = "adc09b33a9de0c95ed4b6efb506a56494ee1a947";

/// Text the thread holds outside the validated proposal. None of it may reach the card.
const PRIVATE_CHAT: &str = "PRIVATE-CHAT-7f3a";
const PRIVATE_OUTPUT: &str = "PRIVATE-TOOL-OUTPUT-9c1e";
const PRIVATE_INPUT: &str = "PRIVATE-TOOL-INPUT-2b8d";
const PRIVATE_ATTACHMENT: &str = "PRIVATE-ATTACHMENT-5d0c.png";

fn proposal_fixture() -> serde_json::Value {
    serde_json::from_str(include_str!(
        "../../../../../../crates/conn-state/tests/fixtures/brief_proposal.json"
    ))
    .expect("brief proposal fixture")
}

fn proposal_json() -> serde_json::Value {
    proposal_fixture()["proposal"].take()
}

/// A `propose_orbit_task_brief` row carrying `proposal`, with private text in its input and in
/// the tool's own message.
fn proposal_row(proposal: serde_json::Value, ordinal: i64) -> serde_json::Value {
    let body = json!({"orbitTaskBriefProposal": proposal, "message": PRIVATE_OUTPUT});
    json!({
        "position": 0, "visibility": "local", "sourceThreadId": THREAD, "sourceItemId": ITEM,
        "item": {"id": ITEM, "type": "dynamic_tool", "threadId": THREAD, "ordinal": ordinal,
            "status": "completed", "updatedAt": "2026-12-18T10:00:00Z",
            "toolName": "mcp__conn__propose_orbit_task_brief",
            "input": {"note": PRIVATE_INPUT},
            "output": {
                "content": [{"type": "text", "text": body.to_string()}],
                "structuredContent": body,
            }}
    })
}

/// A one-turn thread whose user message and attachment hold private text. With `proposal`, the
/// proposal row sits after the prompt and before the turn's commands.
fn snapshot(proposal: Option<serde_json::Value>, cursor: Option<&str>) -> serde_json::Value {
    let mut snapshot: serde_json::Value =
        serde_json::from_str(&conn_state_testkit::synthetic_thread_snapshot_json(
            conn_state_testkit::SyntheticThread::sized(1),
        ))
        .expect("thread fixture");
    snapshot["projection"]["thread"]["id"] = json!(THREAD);
    let messages = snapshot["projection"]["messages"]
        .as_array_mut()
        .expect("messages");
    messages[0]["text"] = json!(format!("Please plan it. {PRIVATE_CHAT}"));
    // A short reply keeps the card inside the 900px window.
    messages[1]["text"] = json!("Here is the proposal.");
    messages[0]["attachments"] = json!([{
        "type": "image", "id": "attachment-1", "name": PRIVATE_ATTACHMENT,
        "mimeType": "image/png", "sizeBytes": 10
    }]);
    if let Some(proposal) = proposal {
        let rows = snapshot["projection"]["visibleTurnItems"]
            .as_array_mut()
            .expect("visible items");
        let ordinal = rows[0]["item"]["ordinal"].as_i64().expect("ordinal");
        rows.insert(1, proposal_row(proposal, ordinal));
    }
    snapshot["historyCursor"] = json!(cursor);
    snapshot["hasMoreHistory"] = json!(cursor.is_some());
    snapshot
}

fn thread_of(snapshot: serde_json::Value) -> ThreadState {
    let mut state = ThreadState::new(THREAD);
    state.apply(from_json(snapshot).expect("thread snapshot"));
    state
}

fn mount(cx: &mut TestAppContext, thread: ThreadState) -> (AnyWindowHandle, Entity<ConnApp>) {
    let (window, app) = mount_app(cx);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_shell(kitchen_sink_shell(), cx);
            app.set_thread_for_test(THREAD.into(), thread, cx);
        })
    });
    reveal(cx, window, &app);
    (window, app)
}

/// Clicks the element labelled `label`, then brings the card back into view.
fn click(cx: &mut TestAppContext, window: AnyWindowHandle, app: &Entity<ConnApp>, label: &str) {
    click_row(cx, window, label, MouseButton::Left);
    reveal(cx, window, app);
}

/// Scrolls the card to the top of the timeline and draws it.
fn reveal(cx: &mut TestAppContext, window: AnyWindowHandle, app: &Entity<ConnApp>) {
    cx.update(|cx| {
        let chat = app.read(cx).chat_for_test();
        chat.update(cx, |chat, cx| chat.reveal_brief_for_test(ITEM, cx));
    });
    render_twice(cx, window);
}

fn model(cx: &mut TestAppContext, app: &Entity<ConnApp>) -> Option<BriefCardModel> {
    cx.read(|cx| app.read(cx).chat_for_test().read(cx).brief_card_model(ITEM))
}

fn set_field(
    cx: &mut TestAppContext,
    window: AnyWindowHandle,
    app: &Entity<ConnApp>,
    field: &str,
    text: &str,
) {
    cx.update_window(window, |_, window, cx| {
        let chat = app.read(cx).chat_for_test();
        chat.update(cx, |chat, cx| {
            chat.set_brief_field_for_test(ITEM, field, text, window, cx);
        });
    })
    .expect("mounted window");
    reveal(cx, window, app);
}

/// Every label, value and description of the card's observed elements.
fn card_labels(cx: &mut TestAppContext, window: AnyWindowHandle) -> Vec<String> {
    cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        let card = format!("brief-proposal-{ITEM}");
        window
            .elements()
            .into_iter()
            .filter(|e| e.path().iter().any(|id| format!("{id:?}").contains(&card)))
            .flat_map(|e| {
                [e.label(), e.value(), e.description()]
                    .into_iter()
                    .flatten()
                    .map(str::to_owned)
                    .collect::<Vec<_>>()
            })
            .collect()
    })
    .expect("mounted window")
}

fn assert_no_private_text(model: &BriefCardModel, labels: &[String]) {
    for marker in [
        PRIVATE_CHAT,
        PRIVATE_OUTPUT,
        PRIVATE_INPUT,
        PRIVATE_ATTACHMENT,
    ] {
        for text in model.texts().iter().chain(labels) {
            assert!(!text.contains(marker), "{marker} reached the card: {text}");
        }
    }
}

/// The card shows the confirmed identity, the full base commit, the rendered brief, the ordered
/// subtasks and the readiness, stands apart from the work around it, is never a task, and takes
/// nothing from the chat, the tool's raw output or input, or attachments.
#[gpui_kit::test]
fn brief_proposal_card_shows_only_the_validated_proposal(cx: &mut TestAppContext) {
    let thread = thread_of(snapshot(Some(proposal_json()), None));
    let expected = thread
        .brief_proposal(ITEM)
        .cloned()
        .expect("a valid proposal");
    assert!(
        thread
            .entries
            .iter()
            .all(|e| !matches!(e, TimelineEntry::OrbitTask { .. })),
        "a proposal is never a task card"
    );
    assert!(thread.task_links.links.is_empty(), "nor a task link");
    let (window, app) = mount(cx, thread);

    assert!(
        labelled(cx, window, CARD),
        "the card stands in the timeline"
    );
    let model = model(cx, &app).expect("card model");
    assert_eq!(model.project, "Orbit (orbit, #78)");
    assert_eq!(model.repo, "hardimpactdev/orbit");
    assert_eq!(model.base_ref, "main");
    assert_eq!(model.base_commit, BASE_COMMIT);
    assert_eq!(model.title, TITLE);
    assert_eq!(model.brief, expected.render_brief());
    assert!(model.brief.contains("**Must hold:** Never a task."));
    let ProposedWork::Subtasks(subtasks) = &model.work else {
        panic!("ordered subtasks: {:?}", model.work);
    };
    assert_eq!(subtasks[0].title, "1. Rebuild the feed");
    assert_eq!(subtasks[1].title, "2. Show the card");
    assert_eq!(model.readiness, expected.readiness);
    assert_eq!(subtasks[1].deliverables, ["Review card: The card shows"]);
    assert!(
        model.readiness.ready,
        "the review supplies a verification note"
    );
    assert_eq!(model.readiness.issues.len(), 0);
    assert!(labelled(cx, window, &format!("Base commit {BASE_COMMIT}")));
    assert!(labelled(cx, window, "Ready for todo"));
    assert!(labelled(cx, window, "Edit brief"));

    let labels = card_labels(cx, window);
    assert!(!labels.is_empty());
    assert_no_private_text(&model, &labels);
    // The tool row's text keeps its raw output; only the proposal fills the card.
    assert!(cx.read(|cx| {
        app.read(cx).selected_timeline().is_some_and(|t| {
            t.entries.iter().any(|e| {
                matches!(e, TimelineEntry::Tool { id, detail: Some(d), .. }
                    if id == ITEM && d.contains(PRIVATE_OUTPUT))
            })
        })
    }));
}

#[gpui_kit::test]
fn brief_proposal_card_requires_a_criterion_for_each_area(cx: &mut TestAppContext) {
    let mut proposal = proposal_json();
    proposal["subtasks"][1]["deliverables"] = json!([]);
    proposal["proof"] = json!(["Open the card on a Mac"]);
    let hub = HubDrafts::new(vec![], false);
    let (window, app) = mount_proposal(cx, &hub, None, proposal);
    let model = model(cx, &app).expect("card model");
    assert!(!model.readiness.ready, "Proof cannot replace an objective");
    assert_eq!(model.readiness.issues.len(), 1);
    assert_eq!(model.readiness.issues[0].code, "validation_failed");
    assert!(labelled(cx, window, "Not ready · 1 issue"));
    assert!(!model.can_save_draft && !model.can_save_and_start);
    for start in [false, true] {
        cx.update(|cx| app.update(cx, |app, cx| app.submit_brief(THREAD, ITEM, start, cx)));
        render_frames(cx, window);
        assert!(cx.read(|cx| {
            app.read(cx)
                .brief_submission_for_test(THREAD, ITEM)
                .is_none()
        }));
    }
    assert!(hub.bodies().is_empty());
}

/// Edit opens the editor; each change is checked again and the preview and readiness follow it;
/// a malformed edit keeps the last valid draft and says why; Cancel restores the proposal.
#[gpui_kit::test]
fn brief_proposal_edits_revalidate_and_cancel_restores_the_original(cx: &mut TestAppContext) {
    let (window, app) = mount(cx, thread_of(snapshot(Some(proposal_json()), None)));
    let original = model(cx, &app).expect("card model");

    click(cx, window, &app, "Edit brief");
    assert!(model(cx, &app).expect("model").editing);
    assert!(labelled(cx, window, "Done editing brief"));
    assert!(labelled(cx, window, "Cancel editing brief"));
    assert!(labelled(cx, window, "Brief editor"));
    assert!(!labelled(cx, window, "Edit brief"));

    // Edit focuses the title; typing there is checked again through the field's own events.
    cx.update_window(window, |_, window, cx| window.input(" now", cx))
        .expect("mounted window");
    cx.run_until_parked();
    reveal(cx, window, &app);
    let typed = model(cx, &app).expect("model");
    assert!(typed.title.contains("now"), "{}", typed.title);
    assert!(typed.edited);

    set_field(cx, window, &app, "proof", "Open the card on a Mac");
    let edited = model(cx, &app).expect("model");
    assert!(edited.edited);
    assert_eq!(edited.readiness, original.readiness, "Proof is optional");
    assert!(edited.readiness.ready);
    assert!(
        edited
            .brief
            .contains("**Proof:**\n- Open the card on a Mac")
    );
    assert!(labelled(cx, window, "Ready for todo"));
    assert_eq!(edited.base_commit, BASE_COMMIT, "the confirmed base stays");

    set_field(cx, window, &app, "title", "Rebuild proposals after restart");
    assert_eq!(
        model(cx, &app).expect("model").title,
        "Rebuild proposals after restart"
    );

    set_field(cx, window, &app, "guardrails", "Never a task.");
    let invalid = model(cx, &app).expect("model");
    assert!(
        invalid
            .errors
            .iter()
            .any(|e| e.starts_with("guardrails.0:")),
        "{:?}",
        invalid.errors
    );
    assert_eq!(invalid.title, "Rebuild proposals after restart");
    assert!(invalid.readiness.ready, "the last valid draft still shows");
    assert!(labelled(
        cx,
        window,
        "The edit does not validate; the preview shows the last valid draft"
    ));

    click(cx, window, &app, "Cancel editing brief");
    let restored = model(cx, &app).expect("model");
    assert_eq!(restored, original, "Cancel shows the proposal as proposed");
    assert!(labelled(cx, window, "Edit brief"));
    assert!(!labelled(cx, window, "Discard brief edits"));
    assert_no_private_text(&restored, &card_labels(cx, window));
}

/// Done keeps the edit in memory; it survives switching threads and reopening the thread from a
/// replayed snapshot, and Discard then restores the proposal.
#[gpui_kit::test]
fn brief_proposal_edit_survives_reopening_until_discarded(cx: &mut TestAppContext) {
    let (window, app) = mount(cx, thread_of(snapshot(Some(proposal_json()), None)));
    click(cx, window, &app, "Edit brief");
    set_field(
        cx,
        window,
        &app,
        "problem",
        "Proposals vanish.\nNobody can review them.",
    );
    click(cx, window, &app, "Done editing brief");
    let kept = model(cx, &app).expect("model");
    assert!(kept.edited && !kept.editing);
    assert!(labelled(cx, window, "Discard brief edits"));

    cx.update(|cx| app.update(cx, |app, cx| app.select_thread(OTHER_THREAD, cx)));
    render_twice(cx, window);
    assert!(!labelled(cx, window, CARD), "another thread shows no card");
    assert!(model(cx, &app).is_none());

    // Reopen: a fresh state replayed from the saved snapshot.
    let reopened = thread_of(snapshot(Some(proposal_json()), None));
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_thread_for_test(THREAD.into(), reopened, cx)
        })
    });
    reveal(cx, window, &app);
    assert!(labelled(cx, window, CARD));
    let again = model(cx, &app).expect("model");
    assert_eq!(again, kept, "the edit is kept for this thread and item");
    assert!(again.brief.contains("- Nobody can review them."));

    click(cx, window, &app, "Discard brief edits");
    let restored = model(cx, &app).expect("model");
    assert!(!restored.edited);
    assert_eq!(
        restored.brief.matches("- ").count(),
        kept.brief.matches("- ").count() - 1
    );
}

/// A read-only chat shows the proposal without Edit, and an open editor closes.
#[gpui_kit::test]
fn brief_proposal_read_only_chat_has_no_editor(cx: &mut TestAppContext) {
    let (window, app) = mount(cx, thread_of(snapshot(Some(proposal_json()), None)));
    click(cx, window, &app, "Edit brief");
    cx.update(|cx| {
        let chat = app.read(cx).chat_for_test();
        chat.update(cx, |chat, cx| chat.set_read_only(true, cx));
    });
    reveal(cx, window, &app);
    let model = model(cx, &app).expect("model");
    assert!(model.read_only && !model.editing);
    assert!(labelled(cx, window, CARD));
    assert!(!labelled(cx, window, "Edit brief"));
    assert!(!labelled(cx, window, "Done editing brief"));
    assert!(!labelled(cx, window, "Cancel editing brief"));
}

/// A malformed proposal (a short, upper-case base commit) shows no card: its row stays ordinary
/// work, and nothing becomes a task.
#[gpui_kit::test]
fn brief_proposal_malformed_shows_no_card(cx: &mut TestAppContext) {
    let mut malformed = proposal_json();
    malformed["base_commit"] = json!("ADC09B3");
    let thread = thread_of(snapshot(Some(malformed), None));
    assert!(thread.brief_proposal(ITEM).is_none());
    assert!(thread.entries.iter().any(|e| e.id() == ITEM));
    assert!(
        thread
            .entries
            .iter()
            .all(|e| !matches!(e, TimelineEntry::OrbitTask { .. }))
    );
    let (window, app) = mount(cx, thread);
    assert!(model(cx, &app).is_none());
    assert!(!labelled(cx, window, CARD));
    assert!(!labelled(cx, window, "Edit brief"));
    assert!(card_labels(cx, window).is_empty());
}

/// A proposal that arrives on an older history page shows its card too.
#[gpui_kit::test]
fn brief_proposal_from_an_older_history_page_shows_its_card(cx: &mut TestAppContext) {
    let (window, app) = mount(cx, thread_of(snapshot(None, Some("older"))));
    assert!(model(cx, &app).is_none());

    let mut thread = cx.read(|cx| app.read(cx).selected_timeline().cloned().expect("thread"));
    let mut row = proposal_row(proposal_json(), 1);
    row["position"] = json!(-1);
    thread.prepend_history_page(
        from_json(json!({
            "snapshotSequence": 1, "items": [row], "hasMoreHistory": false, "nextCursor": null
        }))
        .expect("history page"),
    );
    assert!(thread.brief_proposal(ITEM).is_some());
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_thread_for_test(THREAD.into(), thread, cx)
        })
    });
    reveal(cx, window, &app);
    let model = model(cx, &app).expect("model from the older page");
    assert_eq!(model.base_commit, BASE_COMMIT);
    assert!(labelled(cx, window, CARD));
    assert!(cx.read(|cx| {
        app.read(cx)
            .selected_timeline()
            .is_some_and(|t| t.task_links.links.is_empty())
    }));
}

// Save draft and Save and start.

use std::sync::atomic::{AtomicUsize, Ordering};

use crate::chat::BriefSubmitStatus;

const SAVED_TASK: i64 = 812;

/// A Gateway that answers `POST /tasks` from a queue, records each body, and can hold every
/// answer until the test releases it. `None` is no answer (a network failure).
struct HubDrafts {
    replies: std::sync::Mutex<std::collections::VecDeque<Option<(u16, serde_json::Value)>>>,
    bodies: std::sync::Mutex<Vec<serde_json::Value>>,
    gate: tokio::sync::Semaphore,
    answered: AtomicUsize,
}

impl HubDrafts {
    fn new(replies: Vec<Option<(u16, serde_json::Value)>>, held: bool) -> std::sync::Arc<Self> {
        std::sync::Arc::new(Self {
            replies: std::sync::Mutex::new(replies.into()),
            bodies: std::sync::Mutex::default(),
            gate: tokio::sync::Semaphore::new(if held { 0 } else { 1 << 20 }),
            answered: AtomicUsize::new(0),
        })
    }

    fn bodies(&self) -> Vec<serde_json::Value> {
        self.bodies.lock().expect("bodies").clone()
    }

    fn release(&self) {
        self.gate.add_permits(1 << 20);
    }
}

impl conn_desktop::orbit::GatewayTransport for HubDrafts {
    fn send(
        &self,
        request: conn_desktop::orbit::GatewayRequest,
    ) -> futures::future::BoxFuture<
        '_,
        Result<conn_desktop::orbit::GatewayResponse, conn_desktop::orbit::GatewayError>,
    > {
        assert_eq!(request.path, "/tasks");
        let body = serde_json::from_str(request.body.as_deref().unwrap_or("null")).expect("JSON");
        self.bodies.lock().expect("bodies").push(body);
        let reply = self.replies.lock().expect("replies").pop_front().flatten();
        Box::pin(async move {
            if let Ok(permit) = self.gate.acquire().await {
                permit.forget();
            }
            self.answered.fetch_add(1, Ordering::SeqCst);
            match reply {
                Some((status, body)) => Ok(conn_desktop::orbit::GatewayResponse {
                    status,
                    body: body.to_string(),
                }),
                None => Err(conn_desktop::orbit::GatewayError::Network(
                    "connection reset".to_owned(),
                )),
            }
        })
    }
}

/// Hub's `201` for the saved task, with its todo readiness and start.
fn saved_reply(start_requested: bool) -> Option<(u16, serde_json::Value)> {
    Some((
        201,
        json!({"data": {
            "id": SAVED_TASK, "title": TITLE, "status": "backlog",
            "project": {"id": 78, "slug": "orbit", "name": "Orbit"},
            "todo_readiness": {"ready": false, "issues": [
                {"code": "tasks.brief_invalid", "message": "Task brief contains an unresolved <Owner: question marker."}]},
            "start_requested_at": if start_requested { json!("2026-12-19T10:00:00Z") } else { json!(null) },
        }}),
    ))
}

fn refusal(
    status: u16,
    code: &str,
    message: &str,
    details: serde_json::Value,
) -> Option<(u16, serde_json::Value)> {
    Some((
        status,
        json!({"error": {"code": code, "message": message, "details": details}}),
    ))
}

/// Mounts the proposal thread, submitting through `hub`, with the chat on `environment`.
fn mount_submitting(
    cx: &mut TestAppContext,
    hub: &std::sync::Arc<HubDrafts>,
    environment: Option<&str>,
) -> (AnyWindowHandle, Entity<ConnApp>) {
    mount_proposal(cx, hub, environment, proposal_json())
}

fn mount_proposal(
    cx: &mut TestAppContext,
    hub: &std::sync::Arc<HubDrafts>,
    environment: Option<&str>,
    proposal: serde_json::Value,
) -> (AnyWindowHandle, Entity<ConnApp>) {
    // The Gateway call runs on the shared runtime's threads.
    cx.executor().allow_parking();
    let (window, app) = mount(cx, thread_of(snapshot(Some(proposal), None)));
    let client = conn_desktop::orbit::OrbitTasksClient::new(hub.clone());
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_brief_submission_client_for_test(client);
            if let Some(environment) = environment {
                app.learn_primary_environment_for_test(environment, cx);
                let config = server_config_of(environment);
                app.chat_for_test()
                    .update(cx, |chat, cx| chat.set_server_config(config, cx));
            }
        })
    });
    reveal(cx, window, &app);
    (window, app)
}

/// Pumps until `hub` answered `answers` requests and the card shows no request out.
fn settle(
    cx: &mut TestAppContext,
    window: AnyWindowHandle,
    app: &Entity<ConnApp>,
    hub: &HubDrafts,
    answers: usize,
) {
    for _ in 0..300 {
        render_frames(cx, window);
        let done = hub.answered.load(Ordering::SeqCst) >= answers
            && !model(cx, app).is_some_and(|m| m.submission.in_flight());
        if done {
            reveal(cx, window, app);
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("the submission never settled");
}

fn submission(
    cx: &mut TestAppContext,
    app: &Entity<ConnApp>,
) -> (String, Option<serde_json::Value>) {
    let (id, sent) = cx
        .read(|cx| app.read(cx).brief_submission_for_test(THREAD, ITEM))
        .expect("a submission");
    (
        id,
        sent.map(|d| json!({"title": d.title, "brief": d.brief, "id": d.submission_id})),
    )
}

fn assert_parent_objectives(body: &serde_json::Value) {
    assert_eq!(body["objectives"], proposal_fixture()["objectives"]);
    for field in ["parent_id", "subtasks", "deliverables"] {
        assert!(body.get(field).is_none(), "unexpected legacy field {field}");
    }
}

#[gpui_kit::test]
fn brief_proposal_native_objectives_show_exactly_what_save_and_start_sends(
    cx: &mut TestAppContext,
) {
    let mut proposal = proposal_json();
    proposal
        .as_object_mut()
        .expect("proposal object")
        .remove("subtasks");
    let command = json!({"id":"tests","position":1,"title":"Test checkout","area":"Cart",
        "verify_command":"cargo test","directory":"shop","verify_note":"Inspect failures"});
    let note = json!({"id":"card","position":2,"title":"Check card","verify_note":"Open the card"});
    proposal["objectives"] = json!([note, command]);
    let hub = HubDrafts::new(vec![saved_reply(true)], false);
    let (window, app) = mount_proposal(cx, &hub, None, proposal);
    let preview = model(cx, &app).expect("card model");
    assert!(labelled(cx, window, "Objectives, 2"));
    assert_eq!(
        preview.work,
        ProposedWork::Objectives(vec![
            "1. Test checkout [tests] · Cart\nRun in shop\ncargo test\nInspect failures".into(),
            "2. Check card [card]\nOpen the card".into(),
        ])
    );
    click(cx, window, &app, "Save and start");
    settle(cx, window, &app, &hub, 1);
    let body = &hub.bodies()[0];
    assert_eq!(body["objectives"], json!([command, note]));
    assert_eq!(body["start"], true);
}

/// Save draft sends the validated card once, as a Backlog draft from the proposal's Project id
/// with no source link while the chat names no environment, then locks the card and shows the
/// saved task, Hub's own readiness and Open task.
#[gpui_kit::test]
fn brief_proposal_save_draft_sends_the_card_and_locks_it(cx: &mut TestAppContext) {
    let hub = HubDrafts::new(vec![saved_reply(false)], false);
    let (window, app) = mount_submitting(cx, &hub, None);
    let before = model(cx, &app).expect("model");
    assert!(before.can_save_draft && before.can_save_and_start);

    click(cx, window, &app, "Save draft");
    settle(cx, window, &app, &hub, 1);
    let bodies = hub.bodies();
    assert_eq!(bodies.len(), 1);
    let body = &bodies[0];
    assert_eq!(body["project_id"], 78);
    assert_eq!(body["title"], TITLE);
    assert_eq!(body["brief"], before.brief);
    assert_eq!(body["status"], "backlog");
    assert_eq!(body["repo"], "hardimpactdev/orbit");
    assert_eq!(body["base_ref"], "main");
    assert_eq!(body["base_commit"], BASE_COMMIT);
    assert!(body.get("start").is_none(), "Save draft does not start");
    assert!(
        body.get("source_link").is_none(),
        "no environment, no source link"
    );
    assert_parent_objectives(body);
    let id = body["submission_id"].as_str().expect("an id");
    assert!(uuid::Uuid::parse_str(id).is_ok_and(|u| !u.is_nil()));
    for marker in [
        PRIVATE_CHAT,
        PRIVATE_OUTPUT,
        PRIVATE_INPUT,
        PRIVATE_ATTACHMENT,
    ] {
        assert!(!body.to_string().contains(marker), "{marker} was sent");
    }

    let saved = model(cx, &app).expect("model");
    assert!(saved.locked && !saved.can_save_draft && saved.can_save_and_start);
    assert!(labelled(
        cx,
        window,
        &format!("Saved as #{SAVED_TASK} · Backlog")
    ));
    assert!(labelled(cx, window, "Hub: not ready for todo · 1 issue"));
    assert!(labelled(
        cx,
        window,
        "Hub tasks.brief_invalid: Task brief contains an unresolved <Owner: question marker."
    ));
    assert!(!labelled(cx, window, "Start requested"));
    assert!(
        !labelled(cx, window, "Edit brief"),
        "a saved card is read-only"
    );
    assert!(!labelled(cx, window, "Save draft"));

    click(cx, window, &app, "Open task");
    let opened = cx.read(|cx| {
        app.read(cx)
            .right_panel_for_test()
            .read(cx)
            .selected_task_for_test(cx)
    });
    assert_eq!(opened, Some(SAVED_TASK));
}

/// Save and start sends the same single request with `start: true` and the chat's source link;
/// once Hub reports the start requested, nothing more can be sent.
#[gpui_kit::test]
fn brief_proposal_save_and_start_requests_the_start(cx: &mut TestAppContext) {
    let hub = HubDrafts::new(vec![saved_reply(true)], false);
    let (window, app) = mount_submitting(cx, &hub, Some("env-main"));
    click(cx, window, &app, "Save and start");
    settle(cx, window, &app, &hub, 1);
    let body = &hub.bodies()[0];
    assert_parent_objectives(body);
    assert_eq!(body["start"], true);
    assert_eq!(
        body["source_link"],
        format!("orbit://thread/env-main/{THREAD}")
    );

    let started = model(cx, &app).expect("model");
    let saved = started.submission.saved.clone().expect("saved");
    assert!(saved.start_requested);
    assert!(saved.todo_readiness.is_some_and(|r| !r.ready));
    assert!(started.locked && !started.can_save_draft && !started.can_save_and_start);
    assert!(labelled(cx, window, "Start requested"));
    assert!(!labelled(cx, window, "Save and start"));
    // Open source thread checks access again, then opens the proposal's own thread.
    click(cx, window, &app, "Open source thread");
    let error = cx.read(|cx| app.read(cx).chat_for_test().read(cx).error_for_test());
    assert_eq!(error, None);
    assert_eq!(
        cx.read(|cx| app.read(cx).selected_thread_for_test().map(str::to_owned)),
        Some(THREAD.to_owned())
    );
    // A stray submit (a stale click) sends nothing.
    cx.update(|cx| app.update(cx, |app, cx| app.submit_brief(THREAD, ITEM, true, cx)));
    render_frames(cx, window);
    assert_eq!(hub.bodies().len(), 1);
}

/// A second click while the first request is out sends nothing, and the editor stays locked.
#[gpui_kit::test]
fn brief_proposal_double_click_sends_one_request(cx: &mut TestAppContext) {
    let hub = HubDrafts::new(vec![saved_reply(false), saved_reply(false)], true);
    let (window, app) = mount_submitting(cx, &hub, None);
    click(cx, window, &app, "Save draft");
    let out = model(cx, &app).expect("model");
    assert!(out.submission.in_flight() && out.locked);
    assert!(!out.can_save_draft && !out.can_save_and_start);
    assert!(labelled(cx, window, "Saving draft…"));
    click(cx, window, &app, "Save draft");
    cx.update(|cx| app.update(cx, |app, cx| app.submit_brief(THREAD, ITEM, true, cx)));
    render_frames(cx, window);
    hub.release();
    settle(cx, window, &app, &hub, 1);
    assert_eq!(
        hub.bodies().len(),
        1,
        "one request for any number of clicks"
    );
    assert!(model(cx, &app).expect("model").submission.saved.is_some());
}

/// No answer locks the card on the exact request: Retry resends it byte for byte with the same
/// `submission_id`. Only Discard and start over unlocks the editor, and the next request has a
/// new `submission_id`.
#[gpui_kit::test]
fn brief_proposal_unreachable_locks_until_retry_or_discard(cx: &mut TestAppContext) {
    let hub = HubDrafts::new(vec![None, None, saved_reply(false)], false);
    let (window, app) = mount_submitting(cx, &hub, None);
    click(cx, window, &app, "Edit brief");
    set_field(cx, window, &app, "title", "Rebuild proposals after restart");
    click(cx, window, &app, "Save draft");
    settle(cx, window, &app, &hub, 1);
    let lost = model(cx, &app).expect("model");
    assert!(matches!(
        lost.submission.status,
        BriefSubmitStatus::Unreachable { .. }
    ));
    assert!(lost.locked && !lost.editing, "the editor closes and locks");
    assert!(!lost.can_save_draft && !lost.can_save_and_start);
    assert!(labelled(cx, window, "Retry"));
    assert!(labelled(cx, window, "Discard and start over"));
    assert!(labelled(
        cx,
        window,
        "Discard and start over sends a new request: the earlier one may already have created a Backlog task."
    ));
    assert!(!labelled(cx, window, "Edit brief"));
    assert!(!labelled(cx, window, "Discard brief edits"));
    // Edit and Cancel are refused while locked.
    cx.update_window(window, |_, window, cx| {
        let chat = app.read(cx).chat_for_test();
        chat.update(cx, |chat, cx| {
            chat.start_brief_edit(ITEM, window, cx);
            chat.cancel_brief_edit(ITEM, cx);
        });
    })
    .expect("mounted window");
    let still = model(cx, &app).expect("model");
    assert!(!still.editing && still.title == "Rebuild proposals after restart");
    let (first_id, _) = submission(cx, &app);

    click(cx, window, &app, "Retry");
    settle(cx, window, &app, &hub, 2);
    let bodies = hub.bodies();
    assert_eq!(bodies[1], bodies[0], "Retry resends the exact request");
    assert_eq!(bodies[1]["submission_id"], first_id.as_str());
    assert_eq!(bodies[1]["title"], "Rebuild proposals after restart");

    click(cx, window, &app, "Discard and start over");
    let open = model(cx, &app).expect("model");
    assert!(
        !open.locked && open.can_save_draft,
        "only Discard unlocks the editor"
    );
    assert!(labelled(cx, window, "Edit brief"));
    click(cx, window, &app, "Save draft");
    settle(cx, window, &app, &hub, 3);
    let bodies = hub.bodies();
    assert_ne!(
        bodies[2]["submission_id"],
        first_id.as_str(),
        "a new id after Discard"
    );
    assert!(model(cx, &app).expect("model").submission.saved.is_some());
}

/// Save and start after a confirmed Save resends that exact draft with the same id and
/// `start: true`.
#[gpui_kit::test]
fn brief_proposal_save_then_save_and_start_replays_the_draft(cx: &mut TestAppContext) {
    let hub = HubDrafts::new(vec![saved_reply(false), saved_reply(true)], false);
    let (window, app) = mount_submitting(cx, &hub, None);
    click(cx, window, &app, "Save draft");
    settle(cx, window, &app, &hub, 1);
    assert!(model(cx, &app).expect("model").can_save_and_start);
    click(cx, window, &app, "Save and start");
    settle(cx, window, &app, &hub, 2);
    let bodies = hub.bodies();
    let mut replay = bodies[1].clone();
    assert_eq!(replay["start"], true);
    replay.as_object_mut().expect("object").remove("start");
    assert_eq!(replay, bodies[0], "the same draft and submission id");
    let done = model(cx, &app).expect("model");
    assert!(
        done.submission
            .saved
            .as_ref()
            .is_some_and(|s| s.start_requested)
    );
    assert!(!done.can_save_draft && !done.can_save_and_start);
}

/// A submission conflict shows the existing task and Open existing task, keeps the editor open,
/// and keeps the `submission_id`.
#[gpui_kit::test]
fn brief_proposal_conflict_opens_the_existing_task(cx: &mut TestAppContext) {
    let conflict = refusal(
        409,
        "tasks.submission_conflict",
        "This submission already saved another draft.",
        json!({"task_id": 77}),
    );
    let hub = HubDrafts::new(vec![conflict.clone(), conflict], false);
    let (window, app) = mount_submitting(cx, &hub, None);
    click(cx, window, &app, "Save draft");
    settle(cx, window, &app, &hub, 1);
    let refused = model(cx, &app).expect("model");
    assert!(!refused.locked && refused.can_save_draft);
    assert!(labelled(
        cx,
        window,
        "This submission already saved another draft. Existing task #77."
    ));
    assert!(labelled(cx, window, "Edit brief"));
    click(cx, window, &app, "Open existing task");
    let opened = cx.read(|cx| {
        app.read(cx)
            .right_panel_for_test()
            .read(cx)
            .selected_task_for_test(cx)
    });
    assert_eq!(opened, Some(77));
    click(cx, window, &app, "Save draft");
    settle(cx, window, &app, &hub, 2);
    let bodies = hub.bodies();
    assert_eq!(
        bodies[1]["submission_id"], bodies[0]["submission_id"],
        "never a new id after a conflict"
    );
}

/// Validation, repository mismatch, a Node access refusal and any other refusal are definitive:
/// each shows and the editor stays open.
#[gpui_kit::test]
fn brief_proposal_definitive_refusals_keep_the_editor_open(cx: &mut TestAppContext) {
    let replies = vec![
        refusal(
            422,
            "validation_failed",
            "title: is too long",
            json!({"fields": {"title": ["is too long"]}}),
        ),
        refusal(
            422,
            "tasks.repository_mismatch",
            "Not the Project's repository.",
            json!({}),
        ),
        refusal(
            403,
            "node_access.required",
            "This Node has no Gateway access.",
            json!({}),
        ),
        refusal(429, "rate_limited", "Slow down.", json!({})),
    ];
    let expected = [
        "title: is too long",
        "Not the Project's repository.",
        "This Node has no Gateway access. (node_access.required)",
        "Slow down. (429 rate_limited)",
    ];
    let hub = HubDrafts::new(replies, false);
    let (window, app) = mount_submitting(cx, &hub, None);
    for (i, line) in expected.into_iter().enumerate() {
        click(cx, window, &app, "Save draft");
        settle(cx, window, &app, &hub, i + 1);
        let refused = model(cx, &app).expect("model");
        assert!(
            matches!(refused.submission.status, BriefSubmitStatus::Refused(_)),
            "{:?}",
            refused.submission
        );
        assert!(!refused.locked && refused.can_save_draft, "{line}");
        assert!(labelled(cx, window, line), "{line}");
        assert!(labelled(cx, window, "Edit brief"), "{line}");
    }
    let bodies = hub.bodies();
    assert!(
        bodies
            .windows(2)
            .all(|w| w[0]["submission_id"] == w[1]["submission_id"])
    );
}

/// A malformed edit disables both submit actions and nothing goes out, not even the last valid
/// draft.
#[gpui_kit::test]
fn brief_proposal_local_errors_disable_submit(cx: &mut TestAppContext) {
    let hub = HubDrafts::new(vec![saved_reply(false)], false);
    let (window, app) = mount_submitting(cx, &hub, None);
    click(cx, window, &app, "Edit brief");
    set_field(cx, window, &app, "guardrails", "Never a task.");
    let invalid = model(cx, &app).expect("model");
    assert!(!invalid.errors.is_empty());
    assert!(!invalid.can_save_draft && !invalid.can_save_and_start);
    click(cx, window, &app, "Save draft");
    cx.update(|cx| app.update(cx, |app, cx| app.submit_brief(THREAD, ITEM, true, cx)));
    render_frames(cx, window);
    assert!(
        hub.bodies().is_empty(),
        "an invalid edit is never submitted"
    );
}

/// A read-only chat (a task agent's page) offers no submit action and refuses one.
#[gpui_kit::test]
fn brief_proposal_read_only_chat_refuses_submission(cx: &mut TestAppContext) {
    let hub = HubDrafts::new(vec![saved_reply(false)], false);
    let (window, app) = mount_submitting(cx, &hub, None);
    cx.update(|cx| {
        let chat = app.read(cx).chat_for_test();
        chat.update(cx, |chat, cx| chat.set_read_only(true, cx));
    });
    reveal(cx, window, &app);
    let read_only = model(cx, &app).expect("model");
    assert!(!read_only.can_save_draft && !read_only.can_save_and_start);
    assert!(!labelled(cx, window, "Save draft"));
    assert!(!labelled(cx, window, "Save and start"));
    cx.update(|cx| app.update(cx, |app, cx| app.submit_brief(THREAD, ITEM, false, cx)));
    render_frames(cx, window);
    assert!(hub.bodies().is_empty());
}

/// An answer that arrives after the Orbit profile binding changed is dropped: the card of the
/// new account shows nothing of it.
#[gpui_kit::test]
fn brief_proposal_stale_account_answer_is_dropped(cx: &mut TestAppContext) {
    let hub = HubDrafts::new(vec![saved_reply(false)], true);
    let (window, app) = mount_submitting(cx, &hub, None);
    click(cx, window, &app, "Save draft");
    assert!(model(cx, &app).expect("model").submission.in_flight());
    cx.update(|cx| app.update(cx, |app, cx| app.switch_orbit_binding_for_test(cx)));
    reveal(cx, window, &app);
    assert_eq!(
        model(cx, &app).expect("model").submission,
        crate::chat::BriefSubmissionView::default(),
        "another account sees no submission"
    );
    hub.release();
    settle(cx, window, &app, &hub, 1);
    for _ in 0..10 {
        render_frames(cx, window);
        std::thread::sleep(Duration::from_millis(10));
    }
    let after = model(cx, &app).expect("model");
    assert!(
        after.submission.saved.is_none(),
        "the stale answer is not applied"
    );
    assert!(!after.locked && after.can_save_draft);
    assert!(!labelled(
        cx,
        window,
        &format!("Saved as #{SAVED_TASK} · Backlog")
    ));
}
