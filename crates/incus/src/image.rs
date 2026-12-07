//! Read the fingerprint pinned by one local Incus image alias.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{connect, input, Failure, NAME};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    socket: Option<String>,
    project: String,
    alias: String,
    timeout_ms: u64,
}

/// One local container image identity.
#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct Image {
    alias: String,
    fingerprint: String,
}

pub(crate) fn full_fingerprint(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
}

/// Read a local container image alias and independently check the referenced image.
///
/// # Errors
/// Refuses a malformed alias, a missing image, or an alias of another image type.
pub fn image_read(raw: &Value) -> Result<Image, Failure> {
    let order: Input = input(raw)?;
    if !NAME.is_match(&order.alias) {
        return Err(Failure::new("incus.input_invalid", "invalid image alias"));
    }
    let client = connect(order.socket.as_deref(), order.timeout_ms, &[&order.project])?;
    let path = format!(
        "/1.0/images/aliases/{}?project={}",
        order.alias, order.project
    );
    let absent = || {
        Failure::new(
            "incus.image_missing",
            "local container image alias is missing",
        )
    };
    let (alias, _) = client.get(&path)?.ok_or_else(absent)?;
    let fingerprint = alias["target"]
        .as_str()
        .filter(|target| full_fingerprint(target))
        .ok_or_else(absent)?;
    let path = format!("/1.0/images/{fingerprint}?project={}", order.project);
    if alias["name"] != order.alias
        || alias["type"] != "container"
        || !client.get(&path)?.is_some_and(|(image, _)| {
            image["fingerprint"] == fingerprint && image["type"] == "container"
        })
    {
        return Err(absent());
    }
    Ok(Image {
        alias: order.alias,
        fingerprint: fingerprint.to_owned(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake::Fake;
    use serde_json::json;

    #[test]
    fn resolves_only_a_complete_existing_local_container_image() {
        let fake = Fake::new();
        let fingerprint = "b".repeat(64);
        let alias = "/1.0/images/aliases/base?project=dev";
        let input =
            json!({"socket":fake.socket(), "project":"dev", "alias":"base", "timeout_ms":5000});
        assert_eq!(image_read(&input).unwrap_err().code, "incus.image_missing");
        fake.insert(
            alias,
            json!({"name":"base", "target":fingerprint, "type":"container"}),
        );
        assert_eq!(image_read(&input).unwrap_err().code, "incus.image_missing");
        fake.insert(
            &format!("/1.0/images/{fingerprint}?project=dev"),
            json!({"type":"container", "fingerprint":fingerprint}),
        );
        assert_eq!(image_read(&input).unwrap().fingerprint, fingerprint);
        fake.insert(
            alias,
            json!({"name":"base", "target":fingerprint, "type":"virtual-machine"}),
        );
        assert_eq!(image_read(&input).unwrap_err().code, "incus.image_missing");
    }
}
