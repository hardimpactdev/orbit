//! Each Conn conversation an agent runs in keeps its own record and metrics in `task_agent_conversations`, so a new
//! conversation on the same agent never erases an earlier attempt, a stale metrics reply changes nothing, and the
//! agent's usage sums each conversation's latest snapshot once.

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
        store::save_metrics(agent, ("env", "first"), Some(&reported), None)
            .await
            .unwrap();
    }
    store::new_conversation(agent).await.unwrap();
    accept_in(agent, "second").await;
    // A late reply about the first conversation: stale, it changes neither record nor the agent.
    let late = usage("first", 9, paid(9.0));
    store::save_metrics(agent, ("env", "first"), Some(&late), None)
        .await
        .unwrap();
    let second = usage("second", 3, Some((0.5, CostSource::Estimated)));
    store::save_metrics(agent, ("env", "second"), Some(&second), None)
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
    let unpriced = usage("second", 1, None);
    store::save_metrics(agent, ("env", "second"), Some(&unpriced), None)
        .await
        .unwrap();
    store::new_conversation(agent).await.unwrap();
    accept_in(agent, "third").await;
    let priced = usage("third", 2, Some((1.0, CostSource::ProviderReported)));
    store::save_metrics(agent, ("env", "third"), Some(&priced), None)
        .await
        .unwrap();

    let total = &list(group.id).await.unwrap()[0]["usage_total"];
    assert_eq!(total["conversations"], 3, "{total}");
    assert_eq!(total["conversationsWithoutUsage"], 1);
    assert_eq!(total["totals"], json!(tokens(3)));
    assert_eq!(total["costUsd"], Value::Null);
    assert_eq!(total["costSource"], "unreported");
}
