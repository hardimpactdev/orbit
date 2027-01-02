//! What an ended task adds to the Hub's durable event counters ([`orbit_extension::counters`]): one result, how long a
//! completed one took, and the final tokens of its conversations by the model their usage names.
//!
//! Every conversation of the task's agents counts once, by its latest snapshot, also one that a retry left behind. One with a
//! turn whose usage is missing counts nothing, as in task insights.

use std::collections::BTreeMap;

use orbit_extension::{
    HostResult,
    counters::{CycleEnd, EndedTask, ModelLabel, TaskResult, TokenCounts},
};
use orbit_proto::conn::{ModelUsage, Tokens, Usage};

use crate::{maintenance::insights::complete, store::sql};

/// What Conn calls a provider or a model that it does not know.
const UNKNOWN: &str = "unknown";

/// What top-level task `task` of `project` adds as it ends with `result`. Called inside the transaction that ends it.
pub(crate) async fn ended(task: i64, project: i64, result: TaskResult) -> HostResult<EndedTask> {
    // An agent's own row repeats its current conversation, so it counts only for an agent that kept none.
    let rows = sql("SELECT CASE WHEN c.id IS NULL THEN a.usage ELSE c.usage END
         FROM task_agents a LEFT JOIN task_agent_conversations c ON c.agent_id = a.id
         WHERE a.task_id = ?1")?
    .bind(task)
    .select()
    .await
    .map_err(crate::database_error)?;
    let mut tokens = BTreeMap::new();
    let mut unattributed = TokenCounts::default();
    for row in rows {
        let usage: Option<String> = row.try_get(0).map_err(crate::database_error)?;
        if let Some(usage) = usage.and_then(|text| serde_json::from_str::<Usage>(&text).ok())
            && complete(&usage)
        {
            add(&usage, &mut tokens, &mut unattributed);
        }
    }
    let cycle_ms = match result {
        TaskResult::Completed => cycle_ms(task, CycleEnd::Completion).await?,
        TaskResult::Cancelled => None,
    };
    Ok(EndedTask {
        project_id: project,
        result,
        cycle_ms,
        tokens: tokens.into_iter().collect(),
        unattributed,
    })
}

/// The milliseconds from the start of `task` to `end`. `None` when either is not on record or they are reversed, as in the
/// cycle times of task insights.
pub(crate) async fn cycle_ms(task: i64, end: CycleEnd) -> HostResult<Option<u64>> {
    let row = sql(
        "SELECT CAST(round(unixepoch(started_at, 'subsec') * 1000) AS INTEGER),
                CAST(round(unixepoch(merged_at, 'subsec') * 1000) AS INTEGER),
                CAST(round(unixepoch(ended_at, 'subsec') * 1000) AS INTEGER)
         FROM tasks WHERE id = ?1",
    )?
    .bind(task)
    .select_one()
    .await
    .map_err(crate::database_error)?;
    let Some(row) = row else { return Ok(None) };
    let time = |column| {
        row.try_get::<Option<i64>>(column)
            .map_err(crate::database_error)
    };
    let ended = match end {
        CycleEnd::Merge => time(1)?,
        CycleEnd::Completion => time(2)?,
    };
    Ok(time(0)?
        .zip(ended)
        .and_then(|(started, ended)| u64::try_from(ended - started).ok()))
}

/// The provider and model pairs that `usage` names.
pub(crate) fn models(usage: &Usage) -> Vec<ModelLabel> {
    usage.models.iter().filter_map(label).collect()
}

/// Adds one conversation. What its models do not account for has no model, and neither has any of it when they claim more
/// than its totals.
fn add(
    usage: &Usage,
    tokens: &mut BTreeMap<ModelLabel, TokenCounts>,
    unattributed: &mut TokenCounts,
) {
    let named: Vec<_> = usage
        .models
        .iter()
        .filter_map(|row| Some((label(row)?, counts(&row.tokens))))
        .collect();
    let mut sum = TokenCounts::default();
    for (_, part) in &named {
        sum.add(*part);
    }
    let totals = counts(&usage.totals);
    let Some(rest) = totals.without(sum) else {
        unattributed.add(totals);
        return;
    };
    for (model, part) in named {
        tokens.entry(model).or_default().add(part);
    }
    unattributed.add(rest);
}

fn label(row: &ModelUsage) -> Option<ModelLabel> {
    let known = |name: &str| !name.is_empty() && name != UNKNOWN;
    (known(&row.provider) && known(&row.model)).then(|| ModelLabel {
        provider: row.provider.clone(),
        model: row.model.clone(),
    })
}

/// Cached input is part of the input and reasoning part of the output, so neither counts again.
fn counts(tokens: &Tokens) -> TokenCounts {
    TokenCounts {
        input: tokens.input_tokens,
        output: tokens.output_tokens,
        other_input: tokens.other_input_tokens,
        other_output: tokens.other_output_tokens,
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;

    fn tokens(input: u64, output: u64) -> Value {
        json!({"inputTokens": input, "cachedInputTokens": input / 2, "cacheCreationTokens": 1, "outputTokens": output,
               "reasoningTokens": output / 2, "otherInputTokens": 3, "otherOutputTokens": 2, "turns": 1})
    }

    fn counted(totals: &Value, models: &[(&str, &str, Value)]) -> (Vec<(String, u64)>, u64) {
        let models: Vec<_> = models
            .iter()
            .map(|(provider, model, tokens)| {
                let mut row = tokens.clone();
                row["provider"] = json!(provider);
                row["model"] = json!(model);
                row
            })
            .collect();
        let usage: Usage = serde_json::from_value(
            json!({"threadId": "t", "totals": totals, "models": models, "turnsWithoutUsage": 0,
                   "costUsd": null, "costSource": "unreported"}),
        )
        .unwrap();
        let (mut tokens, mut rest) = (BTreeMap::new(), TokenCounts::default());
        add(&usage, &mut tokens, &mut rest);
        let sum = |counts: TokenCounts| counts.values().iter().sum();
        (
            tokens
                .into_iter()
                .map(|(label, counts)| (label.model, sum(counts)))
                .collect(),
            sum(rest),
        )
    }

    #[test]
    fn only_what_the_models_account_for_is_attributed() {
        // Cached input and reasoning are in the input and output already.
        let one = [("codex", "gpt", tokens(100, 20))];
        assert_eq!(
            counted(&tokens(100, 20), &one),
            (vec![("gpt".into(), 125)], 0)
        );
        // The rest of the totals has no model.
        assert_eq!(
            counted(&tokens(150, 20), &one),
            (vec![("gpt".into(), 125)], 50)
        );
        assert_eq!(counted(&tokens(100, 20), &[]), (vec![], 125));
        assert_eq!(
            counted(&tokens(100, 20), &[("codex", "unknown", tokens(100, 20))]),
            (vec![], 125)
        );
        // Models that claim more than the totals explain nothing.
        assert_eq!(counted(&tokens(90, 20), &one), (vec![], 115));
    }
}
