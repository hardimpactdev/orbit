//! A thread's token usage by model, read from its stored provider turns, for a sidecar that
//! pulls it (Orbit's agent; `GET /api/orbit/threads/{threadId}/usage` in `conn-server`).
//!
//! - Tokens come from each provider turn's `turnTokenUsage`: the main agent's tokens for that
//!   turn, plus `otherUsage` (a subagent or a background task the provider counted apart). The
//!   provider mappers write it as `partial` while the turn runs, each time the provider reports
//!   tokens, and replace it with the final one when the turn ends. A turn is one row, so it
//!   counts once either way.
//! - A turn names its `model`; a turn without one counts under `"unknown"`. A turn whose
//!   usage is `unavailable`, or that has none yet (it runs and its provider reported no token),
//!   counts in `turnsWithoutUsage` and adds no tokens.
//! - Cost: a provider thread's `contextUsage.cost` in USD is what a provider reported for that
//!   session (ACP). Their sum is `costUsd`; with none, `costUsd` is null and `costSource`
//!   is `unreported`, so the reader prices the tokens itself.
//!
//! Nothing here reads message text: only counts, model names and provider names.

use std::collections::BTreeMap;

use serde_json::{Value, json};

use crate::store::{StoreRead, StoreResult};

/// Token counts. Every field is a sum of non-negative counts.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Totals {
    input: u64,
    cached_input: u64,
    cache_creation: u64,
    output: u64,
    reasoning: u64,
    other_input: u64,
    other_output: u64,
    turns: u64,
}

impl Totals {
    fn add(&mut self, usage: &Value) {
        let n = |v: &Value| v.as_i64().map_or(0, |n| u64::try_from(n).unwrap_or(0));
        self.input += n(&usage["inputTokens"]);
        self.cached_input += n(&usage["cachedInputTokens"]);
        self.cache_creation += n(&usage["cacheCreationTokens"]);
        self.output += n(&usage["outputTokens"]);
        self.reasoning += n(&usage["reasoningTokens"]);
        self.other_input += n(&usage["otherUsage"]["inputTokens"]);
        self.other_output += n(&usage["otherUsage"]["outputTokens"]);
        self.turns += 1;
    }

    fn json(&self) -> Value {
        json!({
            "inputTokens": self.input,
            "cachedInputTokens": self.cached_input,
            "cacheCreationTokens": self.cache_creation,
            "outputTokens": self.output,
            "reasoningTokens": self.reasoning,
            "otherInputTokens": self.other_input,
            "otherOutputTokens": self.other_output,
            "turns": self.turns,
        })
    }
}

/// The usage document for one thread from its `providerTurns` and `providerThreads` rows.
pub(crate) fn summarize(thread_id: &str, turns: &[Value], provider_threads: &[Value]) -> Value {
    let driver_of = |provider_thread_id: &Value| {
        provider_threads
            .iter()
            .find(|pt| pt["id"] == *provider_thread_id)
            .and_then(|pt| pt["driver"].as_str())
            .unwrap_or("unknown")
            .to_owned()
    };
    let mut total = Totals::default();
    let mut by_model: BTreeMap<(String, String), Totals> = BTreeMap::new();
    let mut without_usage = 0u64;
    for turn in turns {
        let usage = &turn["turnTokenUsage"];
        let counted = usage.is_object() && usage["usageStatus"] != "unavailable";
        if !counted {
            without_usage += 1;
            continue;
        }
        let model = turn["model"]
            .as_str()
            .or_else(|| usage["models"].get(0).and_then(Value::as_str))
            .unwrap_or("unknown")
            .to_owned();
        let provider = driver_of(&turn["providerThreadId"]);
        total.add(usage);
        by_model.entry((provider, model)).or_default().add(usage);
    }
    let costs: Vec<f64> = provider_threads
        .iter()
        .filter_map(|pt| {
            let cost = &pt["contextUsage"]["cost"];
            (cost["currency"].as_str()?.eq_ignore_ascii_case("usd"))
                .then(|| cost["amount"].as_f64())
                .flatten()
                .filter(|a| a.is_finite() && *a >= 0.0)
        })
        .collect();
    let (cost, source) = if costs.is_empty() {
        (Value::Null, "unreported")
    } else {
        (json!(costs.iter().sum::<f64>()), "provider_reported")
    };
    json!({
        "threadId": thread_id,
        "totals": total.json(),
        "models": by_model
            .into_iter()
            .map(|((provider, model), totals)| {
                let mut row = totals.json();
                row["provider"] = json!(provider);
                row["model"] = json!(model);
                row
            })
            .collect::<Vec<_>>(),
        "turnsWithoutUsage": without_usage,
        "costUsd": cost,
        "costSource": source,
    })
}

impl StoreRead<'_> {
    /// [`summarize`] for a stored thread; `None` when it does not exist or was deleted.
    pub(crate) fn thread_usage(&self, thread_id: &str) -> StoreResult<Option<Value>> {
        if !self.thread_exists(thread_id)? {
            return Ok(None);
        }
        let turns = self.entities(thread_id, "providerTurns")?;
        let provider_threads = self.entities(thread_id, "providerThreads")?;
        Ok(Some(summarize(thread_id, &turns, &provider_threads)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usage_sums_turns_by_provider_and_model() {
        let turns = vec![
            json!({"providerThreadId": "pt1", "model": "claude-opus-5-5", "turnTokenUsage": {
                "usageScope": "main_agent", "hasSubagents": true, "usageStatus": "complete",
                "inputTokens": 100, "cachedInputTokens": 40, "cacheCreationTokens": 10,
                "outputTokens": 20, "reasoningTokens": 5,
                "otherUsage": {"inputTokens": 7, "outputTokens": 3}}}),
            json!({"providerThreadId": "pt1", "model": "claude-opus-5-5", "turnTokenUsage": {
                "usageScope": "main_agent", "hasSubagents": false, "usageStatus": "partial",
                "inputTokens": 50, "outputTokens": 5}}),
            json!({"providerThreadId": "pt2", "turnTokenUsage": {
                "usageScope": "main_agent", "hasSubagents": false, "usageStatus": "complete",
                "models": ["gpt-6"], "inputTokens": 1, "outputTokens": 2}}),
            // Still running: the provider reported no token yet.
            json!({"providerThreadId": "pt1", "model": "claude-opus-5-5"}),
            json!({"providerThreadId": "pt1", "model": "claude-opus-5-5", "turnTokenUsage": {
                "usageScope": "main_agent", "hasSubagents": false, "usageStatus": "unavailable"}}),
        ];
        let provider_threads = vec![
            json!({"id": "pt1", "driver": "claudeAgent"}),
            json!({"id": "pt2", "driver": "codex"}),
        ];
        let usage = summarize("t1", &turns, &provider_threads);
        assert_eq!(
            usage,
            json!({
                "threadId": "t1",
                "totals": {"inputTokens": 151, "cachedInputTokens": 40,
                    "cacheCreationTokens": 10, "outputTokens": 27, "reasoningTokens": 5,
                    "otherInputTokens": 7, "otherOutputTokens": 3, "turns": 3},
                "models": [
                    {"provider": "claudeAgent", "model": "claude-opus-5-5", "inputTokens": 150,
                     "cachedInputTokens": 40, "cacheCreationTokens": 10, "outputTokens": 25,
                     "reasoningTokens": 5, "otherInputTokens": 7, "otherOutputTokens": 3,
                     "turns": 2},
                    {"provider": "codex", "model": "gpt-6", "inputTokens": 1,
                     "cachedInputTokens": 0, "cacheCreationTokens": 0, "outputTokens": 2,
                     "reasoningTokens": 0, "otherInputTokens": 0, "otherOutputTokens": 0,
                     "turns": 1},
                ],
                "turnsWithoutUsage": 2,
                "costUsd": null,
                "costSource": "unreported",
            })
        );
    }

    /// A running turn is one row: without tokens it changes no count of the completed turns, its
    /// partial usage adds to them, and its final usage stands in for the partial one.
    #[test]
    fn a_running_turn_adds_what_it_used_so_far_and_ends_exact() {
        let turn = |status: &str, usage: Value| {
            json!({"providerThreadId": "pt1", "model": "m", "status": status,
                "turnTokenUsage": usage})
        };
        let used = |status: &str, input: u64, output: u64| {
            json!({"usageScope": "main_agent", "hasSubagents": false, "usageStatus": status,
                "inputTokens": input, "outputTokens": output})
        };
        let read = |last: Option<Value>| {
            let turns: Vec<Value> = [turn("completed", used("complete", 100, 10))]
                .into_iter()
                .chain(last)
                .collect();
            summarize("t1", &turns, &[])
        };
        let counts = |usage: &Value| {
            let totals = &usage["totals"];
            [
                &totals["inputTokens"],
                &totals["outputTokens"],
                &totals["turns"],
                &usage["turnsWithoutUsage"],
            ]
            .map(|count| count.as_u64().unwrap())
        };

        let before = read(None);
        let waiting = read(Some(turn("running", Value::Null)));
        assert_eq!(waiting["totals"], before["totals"]);
        assert_eq!(waiting["models"], before["models"]);
        assert_eq!(counts(&waiting), [100, 10, 1, 1]);
        let live = read(Some(turn("running", used("partial", 40, 4))));
        assert_eq!(counts(&live), [140, 14, 2, 0]);
        let ended = read(Some(turn("completed", used("complete", 38, 6))));
        assert_eq!(counts(&ended), [138, 16, 2, 0]);
    }

    #[test]
    fn reported_usd_costs_are_summed_and_others_ignored() {
        let provider_threads = vec![
            json!({"id": "a", "driver": "grok", "contextUsage": {"usedTokens": 1,
                "cost": {"amount": 0.25, "currency": "USD"}}}),
            json!({"id": "b", "driver": "grok", "contextUsage": {"usedTokens": 1,
                "cost": {"amount": 0.5, "currency": "usd"}}}),
            json!({"id": "c", "driver": "grok", "contextUsage": {"usedTokens": 1,
                "cost": {"amount": 9.0, "currency": "EUR"}}}),
            json!({"id": "d", "driver": "grok", "contextUsage": null}),
        ];
        let usage = summarize("t", &[], &provider_threads);
        assert_eq!(usage["costUsd"], json!(0.75));
        assert_eq!(usage["costSource"], "provider_reported");
        assert_eq!(usage["totals"]["turns"], 0);
    }

    #[test]
    fn negative_counts_never_subtract() {
        let turns = vec![json!({"model": "m", "turnTokenUsage": {
            "usageStatus": "complete", "inputTokens": -5, "outputTokens": 3}})];
        let usage = summarize("t", &turns, &[]);
        assert_eq!(usage["totals"]["inputTokens"], 0);
        assert_eq!(usage["models"][0]["provider"], "unknown");
    }

    /// Codex names a model only when it changes, so most turns of a resumed or rerouted
    /// thread end without a notification of their own.
    #[test]
    fn codex_turns_after_a_resume_and_a_reroute_have_no_unknown_model() {
        use conn_contract::from_json;
        use conn_provider_codex::mapper::{Mapper, Out};
        use conn_provider_codex::protocol::Inbound;
        use conn_provider_support::ids::SystemEnv;

        let selection = json!({"instanceId": "codex", "model": "gpt-6-luna"});
        let provider_thread = json!({
            "id": "pt1", "driver": "codex", "providerInstanceId": "codex",
            "providerSessionId": "s1", "appThreadId": "t1", "ownerNodeId": null,
            "nativeThreadRef": {"driver": "codex", "nativeId": "th", "strength": "strong"},
            "nativeConversationHeadRef": null, "status": "idle", "firstRunOrdinal": null,
            "lastRunOrdinal": null, "handoffIds": [], "forkedFrom": null,
            "createdAt": "x", "updatedAt": "x",
        });
        let app_thread = json!({
            "createdBy": "user", "creationSource": "web", "id": "t1", "projectId": "p1",
            "title": "T", "providerInstanceId": "codex", "modelSelection": selection,
            "runtimeMode": "full-access", "interactionMode": "default", "branch": null,
            "worktreePath": null, "activeProviderThreadId": null,
            "lineage": {"parentThreadId": null, "relationshipToParent": null,
                "rootThreadId": "t1"},
            "forkedFrom": null, "createdAt": "x", "updatedAt": "x", "archivedAt": null,
        });
        let run_turn = |mapper: &mut Mapper<SystemEnv>, n: u32, rerouted: Option<&str>| {
            let id = format!("tu{n}");
            mapper.begin_turn(
                "th",
                &conn_provider::TurnInput {
                    context_window: None,
                    native_thread_has_turns: None,
                    restart_continuation_of_run_id: None,
                    app_context: vec![],
                    app_thread: from_json(app_thread.clone()).unwrap(),
                    thread_id: "t1".into(),
                    run_id: format!("r{n}").as_str().into(),
                    run_ordinal: n,
                    provider_turn_ordinal: n,
                    attempt_id: format!("a{n}").as_str().into(),
                    root_node_id: format!("n{n}").as_str().into(),
                    provider_thread: from_json(provider_thread.clone()).unwrap(),
                    message: conn_provider::TurnMessage::user("m".into(), "hi".into(), vec![]),
                    model_selection: from_json(selection.clone()).unwrap(),
                    runtime_policy: from_json(json!({"runtimeMode": "full-access",
                        "interactionMode": "default", "cwd": "/tmp"}))
                    .unwrap(),
                },
            );
            let _ = mapper.turn_start_result("th", &json!({"turn": {"id": id}}));
            let reroute = rerouted.map(|model| {
                json!({"method": "model/rerouted",
                    "params": {"threadId": "th", "turnId": id, "toModel": model}})
            });
            let total = u64::from(n) * 100;
            let usage = json!({"method": "thread/tokenUsage/updated", "params": {
                "threadId": "th", "turnId": id, "tokenUsage": {
                    "total": {"totalTokens": total, "inputTokens": total, "outputTokens": 0},
                    "last": {"totalTokens": 100, "inputTokens": 100, "outputTokens": 0}}}});
            let done = json!({"method": "turn/completed", "params": {"threadId": "th",
                "turn": {"id": id, "status": "completed", "completedAt": 3}}});
            reroute
                .into_iter()
                .chain([usage, done])
                .flat_map(|frame| mapper.handle(Inbound::from_value(frame)))
                .filter_map(|out| match out {
                    Out::Event(event) => Some(serde_json::to_value(event).unwrap()),
                    _ => None,
                })
                .find(|event| event["providerTurn"]["status"] == "completed")
                .map(|event| event["providerTurn"].clone())
                .expect("the completed provider turn")
        };

        // A session per server start: each resumes the thread.
        let mut turns = Vec::new();
        let mut mapper = Mapper::new(SystemEnv);
        mapper.root_thread_loaded("th", &json!({"model": "gpt-6-luna"}));
        turns.push(run_turn(&mut mapper, 1, None));
        turns.push(run_turn(&mut mapper, 2, Some("gpt-6-astra")));
        turns.push(run_turn(&mut mapper, 3, None));
        let mut mapper = Mapper::new(SystemEnv);
        turns.push(run_turn(&mut mapper, 4, None));

        let usage = summarize("t1", &turns, &[provider_thread]);
        let rows: Vec<_> = usage["models"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| (row["model"].as_str().unwrap(), row["turns"].as_u64()))
            .collect();
        assert_eq!(rows, [("gpt-6-astra", Some(2)), ("gpt-6-luna", Some(2))]);
        let by_model: u64 = usage["models"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|row| row["inputTokens"].as_u64())
            .sum();
        assert!(by_model > 0);
        assert_eq!(usage["totals"]["inputTokens"], by_model);
        assert_eq!(usage["turnsWithoutUsage"], 0);
    }
}
