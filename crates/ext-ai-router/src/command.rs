//! The Gateway command dispatcher supplies no serving services. Use the same
//! authenticated HTTP route as a remote operator, without opening the local DB.

use std::{ffi::OsString, time::Duration};

use laravel::Error;
use serde::Deserialize;
use url::Url;

use crate::catalog::{Catalog, Pin};

const HELP: &str = "usage: orbit-gateway ai-router-models <gateway-url> [pin <provider> <family> <model> | clear <provider> <family>]
Uses the calling WireGuard peer's Gateway access. Pin and clear take effect immediately.
";

#[derive(Deserialize)]
struct Answer {
    catalog: Catalog,
}

pub(super) async fn run(args: Vec<OsString>) -> laravel::Result<String> {
    let args = args
        .iter()
        .map(|arg| arg.to_str().ok_or_else(|| Error::msg(HELP)))
        .collect::<Result<Vec<_>, _>>()?;
    if args == ["--help"] {
        return Ok(HELP.to_owned());
    }
    let Some((origin, args)) = args.split_first() else {
        return Err(Error::msg(HELP));
    };
    let mut url = Url::parse(origin).map_err(|_| Error::msg(HELP))?;
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || url.path() != "/"
    {
        return Err(Error::msg(HELP));
    }
    url.set_path("/api/v1/ai-router/models");
    let client = orbit_http::hardened_client(Duration::from_secs(5), Duration::from_secs(10))
        .build()
        .map_err(|_| Error::msg("Could not start the Gateway client."))?;
    let request = match args {
        [] => client.get(url),
        ["pin", provider, family, model] => client.patch(url).json(&Pin {
            provider: (*provider).into(),
            family: (*family).into(),
            model: Some((*model).into()),
        }),
        ["clear", provider, family] => client.patch(url).json(&Pin {
            provider: (*provider).into(),
            family: (*family).into(),
            model: None,
        }),
        _ => return Err(Error::msg(HELP)),
    };
    let response = request
        .send()
        .await
        .map_err(|_| Error::msg("Could not reach the Gateway."))?;
    if !response.status().is_success() {
        return Err(Error::msg(format!(
            "Gateway refused the model request (HTTP {}).",
            response.status().as_u16()
        )));
    }
    let answer: Answer = orbit_http::read_bounded_json(response, 4 * 1024 * 1024)
        .await
        .map_err(|_| Error::msg("Invalid Gateway model response."))?;
    let output = serde_json::to_string_pretty(&answer.catalog)
        .map_err(|_| Error::msg("Could not encode the catalog."))?;
    Ok(format!("{output}\n"))
}
