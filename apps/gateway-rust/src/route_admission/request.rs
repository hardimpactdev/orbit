//! Public Route mutation input before publication planning.

pub mod targets;

use laravel::axum::http::StatusCode;
use serde_json::{Map, Value, json};

use crate::{
    activity_http::{Answer, error},
    public_http::strict_body,
    route_engine::valid_domain,
};

#[derive(Debug, PartialEq, Eq)]
pub enum Publication {
    Private,
    Public,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Update {
    pub domain: Option<String>,
    pub publication: Option<Publication>,
    /// Outer None leaves the web root alone. Inner None clears it.
    pub web_root: Option<Option<String>>,
}

const WEB_ROOT_ERROR: &str = "The web root must be a normalized relative path inside the checkout, such as apps/docs/public. It cannot be ., absolute, or contain ...";

#[derive(Debug, PartialEq, Eq)]
pub struct Create {
    pub domain: String,
    pub publication: Publication,
    pub target: CreateTarget,
}

#[derive(Debug, PartialEq, Eq)]
pub enum CreateTarget {
    App {
        instance: i64,
        web_root: Option<String>,
    },
    Proxy {
        node: Option<i64>,
        ingress: Option<i64>,
        process: Option<i64>,
        upstream: Option<String>,
    },
}

pub async fn create(
    tx: &mut laravel::db::AnyTransaction<'_>,
    bytes: &[u8],
) -> laravel::Result<Result<Create, Answer>> {
    let fields = match strict_body(
        bytes,
        &[
            "domain",
            "publication",
            "instance_id",
            "node_id",
            "cluster_id",
            "ingress_node_id",
            "upstream",
            "process_id",
            "web_root",
        ],
        false,
    ) {
        Ok(fields) => fields,
        Err(answer) => return Ok(Err(answer)),
    };
    let mut errors = Map::new();
    let domain = text(&fields, "domain", 253, true, false, &mut errors)
        .map(|value| value.trim().to_lowercase())
        .unwrap_or_default();
    if fields.get("domain").is_some_and(Value::is_string) && !valid_domain(&domain) {
        add(&mut errors, "domain", "The Route domain is invalid.");
    }
    let publication = match fields.get("publication") {
        None => Publication::Private,
        Some(value) => match value.as_str() {
            Some("private") => Publication::Private,
            Some("public") => Publication::Public,
            _ => {
                add(
                    &mut errors,
                    "publication",
                    "The selected publication is invalid.",
                );
                Publication::Private
            }
        },
    };
    let present = |name| {
        fields.get(name).is_some_and(|value| {
            !value.is_null() && !value.as_str().is_some_and(|text| text.trim().is_empty())
        })
    };
    let proxy = present("upstream") || present("process_id");
    let target = if proxy {
        let node = identifier(
            tx,
            &fields,
            "node_id",
            "select id from nodes where id=?",
            false,
            &mut errors,
        )
        .await?;
        let ingress = identifier(
            tx,
            &fields,
            "ingress_node_id",
            "select id from nodes where id=?",
            false,
            &mut errors,
        )
        .await?;
        let upstream = text(&fields, "upstream", 253, false, false, &mut errors);
        let process = identifier(
            tx,
            &fields,
            "process_id",
            "select id from processes where id=?",
            false,
            &mut errors,
        )
        .await?;
        if present("web_root") {
            add(
                &mut errors,
                "web_root",
                "A custom proxy Route has no web root.",
            );
        }
        if present("instance_id") {
            add(
                &mut errors,
                "scope",
                "A custom proxy Route cannot own an App or Instance.",
            );
        }
        if publication == Publication::Public {
            if fields.contains_key("cluster_id")
                || present("node_id")
                || !present("process_id")
                || present("upstream")
            {
                add(
                    &mut errors,
                    "scope",
                    "A public custom proxy requires a Process and optional Ingress, without Node scope, Cluster scope, or an upstream URL.",
                );
            }
        } else if !present("node_id")
            || fields.contains_key("cluster_id")
            || fields.contains_key("ingress_node_id")
        {
            add(
                &mut errors,
                "scope",
                "A private custom proxy requires a Node and no Cluster.",
            );
        }
        let has_upstream = fields
            .get("upstream")
            .and_then(Value::as_str)
            .is_some_and(|value| !value.trim().is_empty());
        if has_upstream == present("process_id") {
            add(
                &mut errors,
                "upstream",
                "Supply exactly one custom proxy upstream or Process.",
            );
        }
        CreateTarget::Proxy {
            node,
            ingress,
            process,
            upstream,
        }
    } else {
        let instance = identifier(
            tx,
            &fields,
            "instance_id",
            "select id from instances where id=?",
            true,
            &mut errors,
        )
        .await?;
        let web_root = text(&fields, "web_root", 255, false, true, &mut errors);
        if web_root
            .as_deref()
            .is_some_and(|root| !valid_root(root.trim()))
        {
            add(&mut errors, "web_root", WEB_ROOT_ERROR);
        }
        if ["node_id", "cluster_id", "ingress_node_id"]
            .iter()
            .any(|key| fields.contains_key(*key))
        {
            add(
                &mut errors,
                "node_id",
                "An app Route derives its scope from the Instance.",
            );
        }
        CreateTarget::App {
            instance: instance.unwrap_or_default(),
            web_root,
        }
    };
    Ok(if errors.is_empty() {
        Ok(Create {
            domain,
            publication,
            target,
        })
    } else {
        Err(validation(Value::Object(errors)))
    })
}

fn text(
    fields: &Map<String, Value>,
    key: &str,
    max: usize,
    required: bool,
    nullable: bool,
    errors: &mut Map<String, Value>,
) -> Option<String> {
    let label = key.replace('_', " ");
    match fields.get(key) {
        None | Some(Value::Null) if required => {
            add(errors, key, &format!("The {label} field is required."));
            None
        }
        None => None,
        Some(Value::Null) if nullable => None,
        Some(Value::String(value)) => {
            if required && value.trim().is_empty() {
                add(errors, key, &format!("The {label} field is required."));
            } else if value.chars().count() > max {
                add(
                    errors,
                    key,
                    &format!("The {label} field must not be greater than {max} characters."),
                );
            }
            Some(value.clone())
        }
        Some(_) => {
            add(errors, key, &format!("The {label} field must be a string."));
            None
        }
    }
}

async fn identifier(
    tx: &mut laravel::db::AnyTransaction<'_>,
    fields: &Map<String, Value>,
    key: &str,
    existence_query: &'static str,
    required: bool,
    errors: &mut Map<String, Value>,
) -> laravel::Result<Option<i64>> {
    identifier_value(tx, fields.get(key), key, existence_query, required, errors).await
}

async fn identifier_value(
    tx: &mut laravel::db::AnyTransaction<'_>,
    value: Option<&Value>,
    key: &str,
    existence_query: &'static str,
    required: bool,
    errors: &mut Map<String, Value>,
) -> laravel::Result<Option<i64>> {
    let label = if key.contains('.') {
        key.to_owned()
    } else {
        key.replace('_', " ")
    };
    let Some(value) = value else {
        if required {
            add(errors, key, &format!("The {label} field is required."));
        }
        return Ok(None);
    };
    if required && (value.is_null() || value.as_str().is_some_and(|s| s.trim().is_empty())) {
        add(errors, key, &format!("The {label} field is required."));
        return Ok(None);
    }
    let id = match value {
        Value::Bool(true) => Some(1),
        Value::Number(number) => number.as_i64().or_else(|| {
            let number = number.as_f64()?;
            if number.fract() != 0.0 {
                return None;
            }
            format!("{number:.0}").parse::<i64>().ok()
        }),
        Value::String(value) => {
            let value = value.trim();
            value.parse::<i64>().ok().filter(|id| {
                value.strip_prefix('+').unwrap_or(value) == id.to_string() || value == "-0"
            })
        }
        _ => None,
    };
    let Some(id) = id else {
        add(
            errors,
            key,
            &format!("The {label} field must be an integer."),
        );
        return Ok(None);
    };
    if tx
        .query(existence_query)
        .bind(id)
        .scalar::<i64>()
        .await?
        .is_none()
    {
        add(errors, key, &format!("The selected {label} is invalid."));
    }
    Ok(Some(id))
}

pub fn update(bytes: &[u8]) -> Result<Update, Answer> {
    let fields = strict_body(bytes, &["domain", "publication", "web_root"], false)?;
    let mut errors = Map::new();
    if fields.is_empty() {
        add(&mut errors, "body", "Provide at least one Route update.");
    }
    let domain = fields.get("domain").and_then(|value| {
        if let Some(domain) = value.as_str() {
            let normalized = domain.trim().to_lowercase();
            if normalized.is_empty() {
                add(&mut errors, "domain", "The domain field is required.");
            } else if domain.chars().count() > 253 {
                add(
                    &mut errors,
                    "domain",
                    "The domain field must not be greater than 253 characters.",
                );
            }
            if !valid_domain(&normalized) {
                add(&mut errors, "domain", "The Route domain is invalid.");
            }
            Some(normalized)
        } else {
            add(
                &mut errors,
                "domain",
                if value.is_null() {
                    "The domain field is required."
                } else {
                    "The domain field must be a string."
                },
            );
            None
        }
    });
    let publication = fields
        .get("publication")
        .and_then(|value| match value.as_str() {
            Some("private") => Some(Publication::Private),
            Some("public") => Some(Publication::Public),
            other => {
                add(
                    &mut errors,
                    "publication",
                    if value.is_null() || other.is_some_and(|s| s.trim().is_empty()) {
                        "The publication field is required."
                    } else {
                        "The selected publication is invalid."
                    },
                );
                None
            }
        });
    let web_root = fields.get("web_root").map(|value| match value {
        Value::Null => None,
        Value::String(root) => {
            if root.chars().count() > 255 {
                add(
                    &mut errors,
                    "web_root",
                    "The web root field must not be greater than 255 characters.",
                );
            }
            if !valid_root(root.trim()) {
                add(&mut errors, "web_root", WEB_ROOT_ERROR);
            }
            Some(root.clone())
        }
        _ => {
            add(
                &mut errors,
                "web_root",
                "The web root field must be a string.",
            );
            None
        }
    });
    if errors.is_empty() {
        Ok(Update {
            domain,
            publication,
            web_root,
        })
    } else {
        Err(validation(Value::Object(errors)))
    }
}

pub fn offline(bytes: &[u8]) -> Result<bool, Answer> {
    let fields = strict_body(bytes, &["offline", "route"], true)?;
    match fields.get("offline") {
        None => Ok(false),
        Some(Value::Bool(value)) => Ok(*value),
        Some(_) => Err(validation(
            json!({"offline": ["The offline field must be true or false."]}),
        )),
    }
}

pub(crate) fn valid_root(root: &str) -> bool {
    root.len() <= 255
        && root.split('/').all(|segment| {
            !matches!(segment, "" | "." | "..")
                && segment
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
        })
}

fn add(errors: &mut Map<String, Value>, field: &str, message: &str) {
    if let Some(messages) = errors
        .entry(field)
        .or_insert_with(|| json!([]))
        .as_array_mut()
    {
        messages.push(json!(message));
    }
}

fn validation(details: Value) -> Answer {
    error(
        StatusCode::UNPROCESSABLE_ENTITY,
        "validation.failed",
        "The request data is invalid.",
        details,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn create_checks_the_database_identity_for_each_target_type() -> laravel::Result<()> {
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
                "create table nodes (id integer primary key)",
                "create table processes (id integer primary key)",
                "insert into instances values (2)",
                "insert into nodes values (3)",
                "insert into processes values (4)",
            ] {
                db.query(sql).statement().await?;
            }
            let mut tx = db.begin().await?;
            let app = create(&mut tx, br#"{"domain":"Hosted.Example","instance_id":"2","web_root":"docs/public"}"#).await?.unwrap();
            assert_eq!(app.domain, "hosted.example");
            assert_eq!(app.target, CreateTarget::App { instance: 2, web_root: Some("docs/public".into()) });
            let proxy = create(&mut tx, br#"{"domain":"service.example","publication":"public","process_id":4,"ingress_node_id":3}"#).await?.unwrap();
            assert_eq!(proxy.target, CreateTarget::Proxy { node: None, ingress: Some(3), process: Some(4), upstream: None });
            let error = create(&mut tx, br#"{"domain":"service.example","instance_id":4}"#).await?.unwrap_err();
            assert_eq!(error.1["error"]["details"]["instance_id"][0], "The selected instance id is invalid.");
            Ok(())
        }).await
    }

    #[test]
    fn distinguishes_unchanged_web_root_from_explicit_clear() {
        assert_eq!(
            update(br#"{"domain":" NEW.example "}"#).unwrap(),
            Update {
                domain: Some("new.example".into()),
                publication: None,
                web_root: None,
            }
        );
        assert_eq!(
            update(br#"{"web_root":null}"#).unwrap().web_root,
            Some(None)
        );
        assert_eq!(
            update(br#"{"web_root":"docs/public"}"#).unwrap().web_root,
            Some(Some("docs/public".into()))
        );
        assert_eq!(
            update(br#"{"web_root":"../public"}"#).unwrap_err().1["error"]["details"]["web_root"]
                [0],
            WEB_ROOT_ERROR
        );
        assert!(update(b"{}").is_err());
    }

    #[test]
    fn accepts_the_legacy_empty_array_and_rejects_non_boolean_offline() {
        assert!(!offline(b"[]").unwrap());
        assert!(offline(br#"{"offline":true,"route":4}"#).unwrap());
        assert!(offline(br#"{"offline":"true"}"#).is_err());
    }
}
