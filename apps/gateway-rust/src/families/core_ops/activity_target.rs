//! Process owners and Schedule targets recorded by CommandActivityTargetResolver.
use serde_json::Value;

use crate::activity_http::gateway_db;

pub(super) type Subject = (&'static str, i64, Option<i64>);

pub(super) enum Target<'a> {
    Process(&'a str),
    Schedule(&'a str),
    ProcessInput(&'a Value, &'a Value),
    ScheduleCreate(&'a Value),
}

impl Target<'_> {
    // Capture the route model before destroy can remove it.
    pub(super) async fn subject(self) -> Option<Subject> {
        match self.resolve().await {
            Ok(subject) => subject,
            Err(_) => {
                tracing::error!("Activity target resolution failed");
                None
            }
        }
    }

    async fn resolve(self) -> laravel::Result<Option<Subject>> {
        let db = gateway_db()?;
        let owner = match self {
            Self::Process(id) => {
                db.query("select owner_type,owner_id from processes where id=?")
                    .bind(id)
                    .select_one_as::<(String, i64)>()
                    .await?
            }
            Self::Schedule(id) => {
                db.query("select target_type,target_id from schedules where id=?")
                    .bind(id)
                    .select_one_as::<(String, i64)>()
                    .await?
            }
            Self::ProcessInput(kind, value) => {
                let Some(kind) = input_type(kind) else {
                    return Ok(None);
                };
                // Request::integer casts numeric prefixes, including decimal and exponent forms.
                let id = match value {
                    Value::String(text) => {
                        db.query("select cast(cast(? as numeric) as integer)")
                            .bind(text)
                            .scalar::<i64>()
                            .await?
                    }
                    Value::Number(number) => number
                        .as_i64()
                        .or_else(|| number.as_f64().map(|n| n as i64)),
                    Value::Bool(v) => Some(i64::from(*v)),
                    Value::Array(values) => Some(i64::from(!values.is_empty())),
                    Value::Object(values) => Some(i64::from(!values.is_empty())),
                    Value::Null => None,
                };
                id.map(|id| (kind.to_owned(), id))
            }
            Self::ScheduleCreate(fields) => input_type(&fields["target_type"])
                .zip(fields["target_id"].as_i64().filter(|id| *id > 0))
                .map(|(kind, id)| (kind.to_owned(), id)),
        };
        let Some((kind, id)) = owner else {
            return Ok(None);
        };
        match kind.as_str() {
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
}

fn input_type(kind: &Value) -> Option<&'static str> {
    match kind.as_str()? {
        "node" => Some(r"App\Models\Node"),
        "instance" => Some("instance"),
        _ => None,
    }
}
