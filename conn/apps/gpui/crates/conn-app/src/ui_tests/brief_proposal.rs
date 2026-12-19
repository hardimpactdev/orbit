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

fn proposal_json() -> serde_json::Value {
    json!({
        "contract_version": 1,
        "project": {"id": 78, "slug": "orbit", "name": "Orbit"},
        "repo": "hardimpactdev/orbit",
        "base_ref": "main",
        "base_commit": BASE_COMMIT,
        "title": TITLE,
        "problem": ["Proposals vanish on restart."],
        "expected_outcome": ["The feed rebuilds them."],
        "guardrails": [{"kind": "must_hold", "text": "Never a task."}],
        "subtasks": [
            {"title": "Rebuild the feed", "slice": "conn-state", "deliverables": [
                {"type": "command", "id": "state", "description": "State tests pass",
                 "command": "cargo test -p conn-state", "directory": "."}]},
            {"title": "Show the card", "slice": "conn-app", "deliverables": [
                {"type": "review", "id": "card", "description": "The card shows"}]},
        ],
    })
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
    assert!(
        !model.readiness.ready,
        "the review-only subtask needs a command or Proof"
    );
    assert!(labelled(cx, window, &format!("Base commit {BASE_COMMIT}")));
    assert!(labelled(cx, window, "Not ready · 1 issue"));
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
    assert!(edited.readiness.ready, "a Proof step makes it ready");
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
