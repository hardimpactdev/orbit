//! Process owners and Schedule targets recorded by CommandActivityTargetResolver.
use serde_json::Value;

use crate::{activity_http::gateway_db, public_http::CommandAudit};

pub(super) type Subject = (&'static str, i64, Option<i64>);

pub(super) enum Target<'a> {
    Process(&'a str),
    ProcessInput(&'a Value, &'a Value),
}

impl Target<'_> {
    // Capture the route model before destroy can remove it.
    pub(super) async fn subject(self) -> Option<Subject> {
        observed(self.resolve().await)
    }

    async fn resolve(self) -> laravel::Result<Option<Subject>> {
        let owner = match self {
            Self::Process(id) => {
                gateway_db()?
                    .query("select owner_type,owner_id from processes where id=?")
                    .bind(id)
                    .select_one_as::<(String, i64)>()
                    .await?
            }
            Self::ProcessInput(kind, value) => {
                let Some(kind) = input_type(kind) else {
                    return Ok(None);
                };
                Some((kind.to_owned(), crate::public_http::request_integer(value)))
            }
        };
        let Some((kind, id)) = owner else {
            return Ok(None);
        };
        owner_subject(&kind, id).await
    }
}

async fn owner_subject(kind: &str, id: i64) -> laravel::Result<Option<Subject>> {
    let db = gateway_db()?;
    match kind {
        r"App\Models\Node" => Ok(db
            .query("select id from nodes where id=?")
            .bind(id)
            .scalar::<i64>()
            .await?
            .map(|node| (r"App\Models\Node", node, Some(node)))),
        "instance" => Ok(db
            .query("select id,node_id from instances where id=?")
            .bind(id)
            .select_one_as::<(i64, Option<i64>)>()
            .await?
            .map(|(instance, node)| ("instance", instance, node))),
        _ => Ok(None),
    }
}

fn input_type(kind: &Value) -> Option<&'static str> {
    match kind.as_str()? {
        "node" => Some(r"App\Models\Node"),
        "instance" => Some("instance"),
        _ => None,
    }
}

fn observed<T>(result: laravel::Result<Option<T>>) -> Option<T> {
    result.unwrap_or_else(|_| {
        tracing::error!("Activity target resolution failed");
        None
    })
}

/// Keep the bound Schedule identity even when destroy removes its row during admission.
#[derive(laravel::db::FromRow)]
pub(super) struct ScheduleActivity {
    id: Option<String>,
    target_type: String,
    target_id: i64,
}

impl ScheduleActivity {
    pub(super) async fn bound(id: &str) -> Option<Self> {
        let lookup = async {
            gateway_db()?
                .query("select id,target_type,target_id from schedules where id=?")
                .bind(id)
                .select_one_as::<Self>()
                .await
        };
        observed(lookup.await)
    }

    /// Create can resolve the persisted identity only after admission or replay.
    pub(super) async fn created(fields: &Value) -> Option<Self> {
        let target_type = input_type(&fields["target_type"])?;
        let target_id = fields["target_id"].as_i64().filter(|id| *id > 0)?;
        let lookup = async {
            let Some(name) = fields["name"].as_str() else {
                return Ok(None);
            };
            gateway_db()?
                .query("select id from schedules where target_type=? and target_id=? and name=? limit 1")
                .bind(target_type)
                .bind(target_id)
                .bind(name)
                .scalar::<String>()
                .await
        };
        Some(Self {
            id: observed(lookup.await),
            target_type: target_type.to_owned(),
            target_id,
        })
    }
}

impl CommandAudit {
    pub(super) async fn finish_schedule(
        mut self,
        schedule: Option<ScheduleActivity>,
        status: u16,
        body: &Value,
    ) {
        let subject = if let Some(schedule) = schedule {
            if let Some(id) = schedule.id {
                let kind = if schedule.target_type == "instance" {
                    "instance"
                } else {
                    "node"
                };
                self.record_schedule(id, kind, schedule.target_id);
            }
            observed(owner_subject(&schedule.target_type, schedule.target_id).await)
        } else {
            None
        };
        if self.finish_subject(subject, status, body).await.is_err() {
            tracing::error!("Schedule Activity completion failed");
        }
    }
}
