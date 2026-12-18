//! Every Conn conversation a task agent ran in, kept for good. An agent's `task_agents` row names only its current
//! conversation and that conversation's metrics; a correction or conflict round starts a new conversation on the same
//! row. Each conversation keeps its own record here, with its own latest metrics, so starting a new one never erases an
//! earlier attempt.
//!
//! Conn's usage and line diff are cumulative for a conversation, so a record keeps the latest snapshot and an agent's
//! usage is the sum of its conversations' snapshots, each counted once.

use std::collections::BTreeMap;

use chrono::Utc;
use orbit_extension::HostResult;
use orbit_proto::conn::{CostSource, LineDiff, ModelUsage, Tokens, Usage};
use serde::Serialize;
use serde_json::{Value, json};

use crate::{
    store::{sql, ts},
    workflow::store::{invalid_record, metric},
};

/// Records that `agent` ran a turn in `conversation` on `environment`, with the selection the agent's thread launched
/// with. A later turn in the same conversation keeps the first record. Called inside the turn's acceptance.
pub(crate) async fn accept(agent: i64, environment: &str, conversation: &str) -> HostResult<()> {
    sql("INSERT INTO task_agent_conversations
            (agent_id, environment_id, conversation_id, provider, model, effort, accepted_at)
         SELECT id, ?2, ?3, provider, model, NULLIF(effort, ''), ?4 FROM task_agents WHERE id = ?1
         ON CONFLICT (agent_id, environment_id, conversation_id) DO NOTHING")?
    .bind(agent)
    .bind(environment)
    .bind(conversation)
    .bind(ts(Utc::now()))
    .statement()
    .await
    .map_err(crate::database_error)?;
    Ok(())
}

/// Stores the metrics Conn reported for exactly `agent`'s `conversation` on `environment`. A reply about any other
/// conversation than the agent's current one is stale, from an earlier attempt, and changes nothing.
pub(crate) async fn save_metrics(
    agent: i64,
    environment: &str,
    conversation: &str,
    usage: Option<&str>,
    diff: Option<&str>,
) -> HostResult<()> {
    sql(
        "UPDATE task_agent_conversations
         SET usage = coalesce(?4, usage), line_diff = coalesce(?5, line_diff), metrics_updated_at = ?6
         WHERE agent_id = ?1 AND environment_id = ?2 AND conversation_id = ?3
           AND EXISTS (SELECT 1 FROM task_agents
                       WHERE id = ?1 AND environment_id = ?2 AND conversation_id = ?3)",
    )?
    .bind(agent)
    .bind(environment)
    .bind(conversation)
    .bind(usage)
    .bind(diff)
    .bind(ts(Utc::now()))
    .statement()
    .await
    .map_err(crate::database_error)?;
    Ok(())
}

/// One kept conversation of an agent.
#[derive(Debug, Clone)]
pub(crate) struct Conversation {
    agent_id: i64,
    environment_id: String,
    thread_id: String,
    provider: String,
    model: String,
    effort: Option<String>,
    accepted_at: Option<String>,
    usage: Option<Usage>,
    line_diff: Option<LineDiff>,
    metrics_updated_at: Option<String>,
}

impl Conversation {
    fn from_row(row: &laravel::db::Row) -> HostResult<Self> {
        use crate::database_error as db;
        Ok(Self {
            agent_id: row.try_get(0).map_err(db)?,
            environment_id: row.try_get(1).map_err(db)?,
            thread_id: row.try_get(2).map_err(db)?,
            provider: row.try_get(3).map_err(db)?,
            model: row.try_get(4).map_err(db)?,
            effort: row.try_get(5).map_err(db)?,
            accepted_at: row.try_get(6).map_err(db)?,
            usage: metric(row, 7)?,
            line_diff: metric(row, 8)?,
            metrics_updated_at: row.try_get(9).map_err(db)?,
        })
    }

    pub(crate) fn agent_id(&self) -> i64 {
        self.agent_id
    }

    /// The conversation as `task:agent:list` and `task:show` show it. `conn` names it as an agent's `conn` does.
    pub(crate) fn view(&self) -> Value {
        let (environment, conversation) = (&self.environment_id, &self.thread_id);
        json!({
            "conn": {
                "environment_id": environment,
                "thread_id": conversation,
                "link": format!("conn://thread/{environment}/{conversation}"),
            },
            "provider": self.provider,
            "model": self.model,
            "effort": self.effort,
            "accepted_at": self.accepted_at,
            "usage": self.usage,
            "line_diff": self.line_diff,
            "metrics_updated_at": self.metrics_updated_at,
        })
    }
}

/// The kept conversations of `agents`, oldest first.
pub(crate) async fn of_agents(agents: &[i64]) -> HostResult<Vec<Conversation>> {
    let ids = serde_json::to_string(agents).map_err(invalid_record)?;
    sql(
        "SELECT agent_id, environment_id, conversation_id, provider, model, effort, accepted_at, usage, line_diff,
                metrics_updated_at
         FROM task_agent_conversations WHERE agent_id IN (SELECT value FROM json_each(?1))
         ORDER BY agent_id, id",
    )?
    .bind(ids)
    .select()
    .await
    .map_err(crate::database_error)?
    .iter()
    .map(Conversation::from_row)
    .collect()
}

/// The usage of several conversations, each conversation's latest cumulative snapshot counted once.
///
/// A conversation Conn reported no usage for counts in `conversationsWithoutUsage` and adds nothing. The cost is the
/// sum of the conversations' costs only while each conversation with usage has one: a conversation whose cost is
/// unreported leaves the total cost `null` and `unreported`, so a partial sum never reads as the whole. An estimate
/// in any part makes the total `estimated`.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct UsageTotal {
    conversations: u64,
    conversations_without_usage: u64,
    totals: Tokens,
    models: Vec<ModelUsage>,
    turns_without_usage: u64,
    cost_usd: Option<f64>,
    cost_source: CostSource,
}

impl UsageTotal {
    /// The sum of `conversations`, or `None` when none of them has usage.
    pub(crate) fn of<'a>(
        conversations: impl IntoIterator<Item = &'a Conversation>,
    ) -> Option<Self> {
        let mut count = 0_u64;
        let mut without = 0_u64;
        let mut totals = zero();
        let mut models: BTreeMap<(String, String), Tokens> = BTreeMap::new();
        let mut turns_without_usage = 0_u64;
        let mut cost = Some(0.0);
        let mut estimated = false;
        let mut any = false;
        for conversation in conversations {
            count += 1;
            let Some(usage) = &conversation.usage else {
                without += 1;
                continue;
            };
            any = true;
            add(&mut totals, &usage.totals);
            for row in &usage.models {
                add(
                    models
                        .entry((row.provider.clone(), row.model.clone()))
                        .or_insert_with(zero),
                    &row.tokens,
                );
            }
            turns_without_usage = turns_without_usage.saturating_add(usage.turns_without_usage);
            match (usage.cost_source, usage.cost_usd) {
                (CostSource::Unreported, _) | (_, None) => cost = None,
                (source, Some(part)) => {
                    estimated |= source == CostSource::Estimated;
                    cost = cost.map(|total| total + part);
                }
            }
        }
        any.then(|| Self {
            conversations: count,
            conversations_without_usage: without,
            totals,
            models: models
                .into_iter()
                .map(|((provider, model), tokens)| ModelUsage {
                    provider,
                    model,
                    tokens,
                })
                .collect(),
            turns_without_usage,
            cost_usd: cost,
            cost_source: match (cost, estimated) {
                (None, _) => CostSource::Unreported,
                (Some(_), true) => CostSource::Estimated,
                (Some(_), false) => CostSource::ProviderReported,
            },
        })
    }
}

fn zero() -> Tokens {
    Tokens {
        input_tokens: 0,
        cached_input_tokens: 0,
        cache_creation_tokens: 0,
        output_tokens: 0,
        reasoning_tokens: 0,
        other_input_tokens: 0,
        other_output_tokens: 0,
        turns: 0,
    }
}

fn add(sum: &mut Tokens, part: &Tokens) {
    sum.input_tokens = sum.input_tokens.saturating_add(part.input_tokens);
    sum.cached_input_tokens = sum
        .cached_input_tokens
        .saturating_add(part.cached_input_tokens);
    sum.cache_creation_tokens = sum
        .cache_creation_tokens
        .saturating_add(part.cache_creation_tokens);
    sum.output_tokens = sum.output_tokens.saturating_add(part.output_tokens);
    sum.reasoning_tokens = sum.reasoning_tokens.saturating_add(part.reasoning_tokens);
    sum.other_input_tokens = sum
        .other_input_tokens
        .saturating_add(part.other_input_tokens);
    sum.other_output_tokens = sum
        .other_output_tokens
        .saturating_add(part.other_output_tokens);
    sum.turns = sum.turns.saturating_add(part.turns);
}
