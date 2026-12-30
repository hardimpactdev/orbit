//! Each Conn conversation an agent runs in keeps its own record and metrics in `task_agent_conversations`, so a new
//! conversation on the same agent never erases an earlier attempt, a stale metrics reply changes nothing, and the
//! agent's usage sums each conversation's latest snapshot once. A read estimates a cost stored as unreported.

use laravel::Application;
use orbit_proto::conn::{CostSource, ModelUsage, Tokens};

use super::review_guard_tests::group_task;
use super::tests::app;
use super::*;

fn tokens(sample: u64) -> Tokens {
    Tokens {
        input_tokens: 1000 * sample,
        cached_input_tokens: 300 * sample,
        cache_creation_tokens: 0,
        output_tokens: 200 * sample,
        reasoning_tokens: 0,
        other_input_tokens: 0,
        other_output_tokens: 0,
        turns: sample,
    }
}

fn usage(thread: &str, sample: u64, cost: Option<(f64, CostSource)>) -> Usage {
    Usage {
        thread_id: thread.into(),
        totals: tokens(sample),
        models: vec![ModelUsage {
            provider: "codex".into(),
            model: "gpt-6.2-sol".into(),
            tokens: tokens(sample),
        }],
        turns_without_usage: 0,
        cost_usd: cost.map(|(usd, _)| usd),
        cost_source: cost.map_or(CostSource::Unreported, |(_, source)| source),
    }
}

async fn accept_in(agent: i64, thread: &str) {
    store::accept(
        agent,
        &AcceptedTaskTurn {
            environment_id: "env".into(),
            thread_id: thread.into(),
            run_id: format!("run-{thread}"),
        },
    )
    .await
    .unwrap();
}

async fn implementer(task: i64) -> i64 {
    match store::workflow(task).await.unwrap().unwrap().step {
        Step::Agent(active) => active.id,
        step => panic!("expected an agent turn, found {step:?}"),
    }
}

/// A correction-style new conversation keeps the first conversation's record and usage. Later turns in one conversation
/// keep one record whose cumulative usage is replaced, not added; a reply about the earlier conversation is stale.
#[laravel::test(app = app)]
async fn task_agent_conversations_keep_every_attempt_and_sum_each_once(_app: Application) {
    let group = group_task().await;
    let agent = implementer(group.id).await;
    let paid = |usd| Some((usd, CostSource::ProviderReported));

    accept_in(agent, "first").await;
    accept_in(agent, "first").await;
    for sample in [1, 2] {
        let reported = usage(
            "first",
            sample,
            paid(f64::from(u32::try_from(sample).unwrap())),
        );
        store::save_metrics(agent, ("env", "first"), Some(&reported), None, Utc::now())
            .await
            .unwrap();
    }
    store::new_conversation(agent).await.unwrap();
    accept_in(agent, "second").await;
    // A late reply about the first conversation: stale, it changes neither record nor the agent.
    let late = usage("first", 9, paid(9.0));
    store::save_metrics(agent, ("env", "first"), Some(&late), None, Utc::now())
        .await
        .unwrap();
    let second = usage("second", 3, Some((0.5, CostSource::Estimated)));
    store::save_metrics(agent, ("env", "second"), Some(&second), None, Utc::now())
        .await
        .unwrap();

    let listed = list(group.id).await.unwrap();
    let view = &listed[0];
    assert_eq!(view["conn"]["thread_id"], "second", "{view}");
    assert_eq!(view["usage"], json!(second));
    let conversations = view["conversations"].as_array().unwrap();
    assert_eq!(conversations.len(), 2, "{view}");
    assert_eq!(conversations[0]["conn"]["thread_id"], "first");
    assert_eq!(
        conversations[0]["usage"],
        json!(usage("first", 2, paid(2.0)))
    );
    assert_eq!(conversations[0]["provider"], view["provider"]);
    assert!(conversations[0]["accepted_at"].is_string());
    assert_eq!(conversations[1]["usage"], json!(second));
    let total = &view["usage_total"];
    assert_eq!(total["conversations"], 2, "{total}");
    assert_eq!(total["conversationsWithoutUsage"], 0);
    // The first conversation's latest snapshot (2) and the second's (3), each once.
    assert_eq!(total["totals"], json!(tokens(5)));
    assert_eq!(total["models"][0]["inputTokens"], 5000);
    assert_eq!(total["costUsd"], 2.5);
    assert_eq!(total["costSource"], "estimated");
}

/// A conversation without usage adds nothing and is counted; one with an unreported cost leaves the total cost
/// unknown rather than partial. With no usage at all there is no total.
#[laravel::test(app = app)]
async fn task_agent_conversations_preserve_missing_usage_and_partial_cost(_app: Application) {
    let group = group_task().await;
    let agent = implementer(group.id).await;
    accept_in(agent, "first").await;
    assert_eq!(list(group.id).await.unwrap()[0]["usage_total"], Value::Null);

    store::new_conversation(agent).await.unwrap();
    accept_in(agent, "second").await;
    let mut unpriced = usage("second", 1, None);
    unpriced.models[0].model = "unknown".into();
    store::save_metrics(agent, ("env", "second"), Some(&unpriced), None, Utc::now())
        .await
        .unwrap();
    store::new_conversation(agent).await.unwrap();
    accept_in(agent, "third").await;
    let priced = usage("third", 2, Some((1.0, CostSource::ProviderReported)));
    store::save_metrics(agent, ("env", "third"), Some(&priced), None, Utc::now())
        .await
        .unwrap();

    let total = &list(group.id).await.unwrap()[0]["usage_total"];
    assert_eq!(total["conversations"], 3, "{total}");
    assert_eq!(total["conversationsWithoutUsage"], 1);
    assert_eq!(total["totals"], json!(tokens(3)));
    assert_eq!(total["costUsd"], Value::Null);
    assert_eq!(total["costSource"], "unreported");
}

async fn price(model: &str, effective_from: &str, input: f64) {
    crate::store::sql(
        "INSERT INTO model_prices (model, effective_from, input, cached_input, cache_creation, output, created_at)
         VALUES (?1, ?2, ?3, 0, 0, 0, 't0')",
    )
    .unwrap()
    .bind(model)
    .bind(effective_from)
    .bind(input)
    .statement()
    .await
    .unwrap();
}

/// A cost stored as unreported is estimated on read once every model has a price from the conversation's own time or
/// earlier, on the agent, its conversations and the task's evidence. Without a metrics time the accepted time decides.
#[laravel::test(app = app)]
async fn task_agent_conversations_estimate_a_stored_cost_once_it_has_a_price(_app: Application) {
    let group = group_task().await;
    let agent = implementer(group.id).await;
    accept_in(agent, "first").await;
    // 700 uncached input tokens per model.
    let mut stored = usage("first", 1, None);
    stored.models[0].model = "late-model".into();
    stored.models.push(stored.models[0].clone());
    stored.models[1].model = "other-model".into();
    store::save_metrics(agent, ("env", "first"), Some(&stored), None, Utc::now())
        .await
        .unwrap();
    for column in [
        "UPDATE task_agent_conversations SET metrics_updated_at = '2026-06-15 12:00:00+00:00',
                accepted_at = '2026-02-01 12:00:00+00:00'",
        "UPDATE task_agent_conversations SET metrics_updated_at = NULL, accepted_at = '2026-06-15 12:00:00+00:00'",
    ] {
        crate::store::sql("DELETE FROM model_prices")
            .unwrap()
            .statement()
            .await
            .unwrap();
        crate::store::sql(column)
            .unwrap()
            .statement()
            .await
            .unwrap();
        price("late-model", "2026-03-01T00:00:00.000000000Z", 1000.0).await;
        price("late-model", "2026-06-15T12:00:00.000000001Z", 9000.0).await;
        price("other-model", "2026-06-15T12:00:00.000000001Z", 9000.0).await;
        // One model has no price yet at that time, so no part of the cost shows.
        let view = list(group.id).await.unwrap()[0].clone();
        assert_eq!(view["usage"], json!(stored), "{view}");
        assert_eq!(view["usage_total"]["costSource"], "unreported");

        price("other-model", "2026-06-15T12:00:00.000000000Z", 2000.0).await;
        let view = list(group.id).await.unwrap()[0].clone();
        let evidence = crate::evidence::of(group.id, None).await.unwrap();
        for shown in [
            &view["usage"],
            &view["conversations"][0]["usage"],
            &view["usage_total"],
            &evidence["conversations"][0]["usage"],
            &evidence["usage"],
        ] {
            assert_eq!(shown["costSource"], "estimated", "{shown}");
            // 0.7 USD and 1.4 USD.
            let cost = shown["costUsd"].as_f64().unwrap();
            assert!((cost - 2.1).abs() < 1e-9, "{shown}");
        }
    }
}

/// A cost Conn reported or an earlier pull estimated stays, whatever the prices say now.
#[laravel::test(app = app)]
async fn task_agent_conversations_never_replace_a_stored_cost(_app: Application) {
    let group = group_task().await;
    let agent = implementer(group.id).await;
    price("gpt-6.2-sol", "2026-01-01T00:00:00.000000000Z", 9000.0).await;
    for (thread, source) in [
        ("first", CostSource::ProviderReported),
        ("second", CostSource::Estimated),
    ] {
        store::new_conversation(agent).await.unwrap();
        accept_in(agent, thread).await;
        let stored = usage(thread, 1, Some((0.25, source)));
        store::save_metrics(agent, ("env", thread), Some(&stored), None, Utc::now())
            .await
            .unwrap();
        let view = list(group.id).await.unwrap()[0].clone();
        assert_eq!(view["usage"], json!(stored));
        let conversations = view["conversations"].as_array().unwrap();
        assert_eq!(conversations.last().unwrap()["usage"], json!(stored));
    }
}

/// Conn names turns it cannot attribute `unknown`. A recorded price for that name never applies, on a pull or a read.
#[laravel::test(app = app)]
async fn task_agent_conversations_never_price_unattributed_usage(_app: Application) {
    let group = group_task().await;
    let agent = implementer(group.id).await;
    accept_in(agent, "first").await;
    for model in ["gpt-6.2-sol", "unknown"] {
        price(model, "2026-01-01T00:00:00.000000000Z", 1000.0).await;
    }
    let mut mixed = usage("first", 1, None);
    mixed.models.push(mixed.models[0].clone());
    mixed.models[1].model = "unknown".into();

    let mut pulled = mixed.clone();
    crate::pricing::estimate_missing(&mut pulled, Utc::now())
        .await
        .unwrap();
    assert_eq!(pulled, mixed);

    store::save_metrics(agent, ("env", "first"), Some(&mixed), None, Utc::now())
        .await
        .unwrap();
    let view = list(group.id).await.unwrap()[0].clone();
    let evidence = crate::evidence::of(group.id, None).await.unwrap();
    for shown in [
        &view["usage"],
        &view["conversations"][0]["usage"],
        &view["usage_total"],
        &evidence["conversations"][0]["usage"],
        &evidence["usage"],
    ] {
        assert_eq!(shown["costUsd"], Value::Null, "{shown}");
        assert_eq!(shown["costSource"], "unreported", "{shown}");
    }
}
