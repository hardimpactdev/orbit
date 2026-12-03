//! Strict public Route target selection.

use laravel::db::AnyTransaction;
use serde_json::{Map, Value};

use super::{add, identifier_value, validation};
use crate::{activity_http::Answer, public_http::strict_body};

const INSTANCE: &str = "select id from instances where id=?";
const ROUTE: &str = "select id from routes where id=?";

#[derive(Debug, PartialEq, Eq)]
pub enum Targets {
    One(i64),
    Set {
        instances: Vec<i64>,
        dispositions: Vec<Disposition>,
    },
}

#[derive(Debug, PartialEq, Eq)]
pub struct Disposition {
    pub instance: i64,
    pub route: Option<i64>,
    pub remove: bool,
}

pub async fn decode(
    tx: &mut AnyTransaction<'_>,
    bytes: &[u8],
) -> laravel::Result<Result<Targets, Answer>> {
    let fields = match strict_body(bytes, &["instance_id", "targets", "dispositions"], false) {
        Ok(fields) => fields,
        Err(answer) => return Ok(Err(answer)),
    };
    let mut errors = Map::new();
    let instance = fields.get("instance_id");
    let targets = fields.get("targets");
    let has_instance = !empty(instance);
    let has_targets = !empty(targets);
    if !has_instance && !has_targets {
        add(
            &mut errors,
            "instance_id",
            "The instance id field is required when targets is not present.",
        );
        add(
            &mut errors,
            "targets",
            "The targets field is required when instance id is not present.",
        );
    } else if has_instance && has_targets {
        add(
            &mut errors,
            "instance_id",
            "The instance id field prohibits targets from being present.",
        );
    }
    let instance = identifier_value(
        tx,
        instance.filter(|value| !value.as_str().is_some_and(|text| text.trim().is_empty())),
        "instance_id",
        INSTANCE,
        false,
        &mut errors,
    )
    .await?;
    let mut ids = Vec::new();
    for (key, value) in entries(
        targets.filter(|value| !value.as_str().is_some_and(|text| text.trim().is_empty())),
        "targets",
        &mut errors,
    ) {
        if let Some(id) = identifier_value(
            tx,
            Some(value),
            &format!("targets.{key}"),
            INSTANCE,
            false,
            &mut errors,
        )
        .await?
        {
            ids.push(id);
        }
    }

    let mut dispositions = Vec::new();
    for (key, value) in entries(fields.get("dispositions"), "dispositions", &mut errors) {
        let field = format!("dispositions.{key}");
        let instance = identifier_value(
            tx,
            value.get("instance_id"),
            &format!("{field}.instance_id"),
            INSTANCE,
            true,
            &mut errors,
        )
        .await?;
        let route = identifier_value(
            tx,
            value.get("route_id"),
            &format!("{field}.route_id"),
            ROUTE,
            false,
            &mut errors,
        )
        .await?;
        let remove = value.get("remove");
        if let Some(remove) = remove
            && !remove.is_boolean()
            && !matches!(remove.as_i64(), Some(0 | 1))
            && !matches!(remove.as_str(), Some("0" | "1"))
        {
            add(
                &mut errors,
                &format!("{field}.remove"),
                &format!("The {field}.remove field must be true or false."),
            );
        }
        if let Some(instance) = instance {
            dispositions.push(Disposition {
                instance,
                route,
                remove: remove == Some(&Value::Bool(true)),
            });
        }
    }

    if !errors.is_empty() {
        return Ok(Err(validation(Value::Object(errors))));
    }
    if targets.is_some() {
        return Ok(Ok(Targets::Set {
            instances: ids,
            dispositions,
        }));
    }
    Ok(Ok(Targets::One(
        instance.expect("validated instance target"),
    )))
}

fn empty(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => true,
        Some(Value::String(value)) => value.trim().is_empty(),
        Some(Value::Array(value)) => value.is_empty(),
        Some(Value::Object(value)) => value.is_empty(),
        _ => false,
    }
}

fn entries<'a>(
    value: Option<&'a Value>,
    field: &str,
    errors: &mut Map<String, Value>,
) -> Vec<(String, &'a Value)> {
    match value {
        None => Vec::new(),
        Some(Value::Array(array)) => array
            .iter()
            .enumerate()
            .map(|(key, value)| (key.to_string(), value))
            .collect(),
        Some(Value::Object(object)) => object
            .iter()
            .map(|(key, value)| (key.clone(), value))
            .collect(),
        Some(_) => {
            add(
                errors,
                field,
                &format!("The {field} field must be an array."),
            );
            Vec::new()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn target_selection_resolves_existing_ids_and_preserves_input_order()
    -> laravel::Result<()> {
        let file = tempfile::NamedTempFile::new()?;
        let path = format!("sqlite://{}", file.path().display());
        let app = laravel::Application::configure()
            .with_config(move |config, _| {
                config.database.add_connection(
                    "gateway",
                    laravel::config::database::ConnectionConfig::new(path),
                );
            })
            .create();
        app.scope(async || {
            let db = crate::activity_http::gateway_db()?;
            for sql in [
                "create table instances (id integer primary key)",
                "create table routes (id integer primary key)",
                "insert into instances values (2),(3),(4)",
                "insert into routes values (5)",
            ] {
                db.query(sql).statement().await?;
            }
            let mut tx = db.begin().await?;
            assert_eq!(decode(&mut tx, br#"{"instance_id": "2"}"#).await?.unwrap(), Targets::One(2));
            let set = br#"{"targets":{"west":4,"east":2},"dispositions":[{"instance_id":3,"route_id":5,"remove":"1"}]}"#;
            assert_eq!(
                decode(&mut tx, set).await?.unwrap(),
                Targets::Set {
                    instances: vec![4, 2],
                    dispositions: vec![Disposition { instance: 3, route: Some(5), remove: false }],
                }
            );
            let (_, body, _) = decode(&mut tx, br#"{"targets":[9]}"#).await?.unwrap_err();
            assert_eq!(body["error"]["details"]["targets.0"][0], "The selected targets.0 is invalid.");
            assert!(decode(&mut tx, br#"{"instance_id":2,"targets":[3]}"#).await?.is_err());
            Ok(())
        })
        .await
    }
}
