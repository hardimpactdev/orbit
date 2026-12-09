use std::fmt;

use orbit_redact::REDACTED;
use serde::{Deserialize, Deserializer, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;
use zeroize::Zeroizing;

/// Personal API key for the Vaultwarden account that owns the CLI session.
#[derive(Clone, Copy)]
pub struct ApiKey<'a> {
    /// Personal API client ID.
    pub client_id: &'a str,
    /// Personal API client secret.
    pub client_secret: &'a str,
}

impl fmt::Debug for ApiKey<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("ApiKey").field(&REDACTED).finish()
    }
}

/// An organization collection visible to the Vaultwarden account.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Collection {
    /// Collection ID.
    pub id: Uuid,
    /// ID of the organization that owns the collection.
    pub organization_id: Uuid,
}

/// An item returned by the CLI, reduced to the metadata needed for reconciliation.
#[derive(Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Item {
    /// Stable item ID.
    pub id: Uuid,
    /// Organization that owns the item, if shared.
    pub organization_id: Option<Uuid>,
    /// Collections that contain the item.
    pub collection_ids: Vec<Uuid>,
    /// Server revision timestamp, when available.
    pub revision_date: Option<String>,
    /// Source recorded in Orbit's custom field, when present.
    pub source: Option<String>,
    contents: Option<[u8; 32]>,
}

impl Item {
    /// Build metadata for an item by ID, including an item returned by a mock.
    pub fn new(id: Uuid) -> Self {
        Self {
            id,
            organization_id: None,
            collection_ids: Vec::new(),
            revision_date: None,
            source: None,
            contents: None,
        }
    }

    pub(super) fn matches(&self, desired: &DatabaseItem<'_>) -> bool {
        let fields = desired.fields.iter().map(|field| match *field {
            Field::Text(name, value) => (0, name, value),
            Field::Hidden(name, value) => (1, name, value),
        });
        self.contents == Some(contents(desired.name, desired.notes, fields))
    }
}

impl fmt::Debug for Item {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("Item").field(&REDACTED).finish()
    }
}

/// A custom field in a database credential item.
#[non_exhaustive]
pub enum Field<'a> {
    /// A visible field with a name and value.
    Text(&'a str, &'a str),
    /// A field whose value is masked in Vaultwarden.
    Hidden(&'a str, &'a str),
}

impl fmt::Debug for Field<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("Field").field(&REDACTED).finish()
    }
}

/// The content of an Orbit-managed database credential item.
///
/// Vaultwarden stores these items as secure notes with custom fields. On edit
/// this replaces the managed content for the given item ID.
pub struct DatabaseItem<'a> {
    /// Name shown in Vaultwarden.
    pub name: &'a str,
    /// Notes shown in Vaultwarden.
    pub notes: &'a str,
    /// Custom fields, including any hidden credentials and the `orbit.source` marker.
    pub fields: &'a [Field<'a>],
}

impl fmt::Debug for DatabaseItem<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("DatabaseItem").field(&REDACTED).finish()
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ItemRequest<'a> {
    #[serde(rename = "type")]
    item_type: u8,
    organization_id: Uuid,
    #[serde(skip_serializing_if = "Option::is_none")]
    collection_ids: Option<[Uuid; 1]>,
    name: &'a str,
    notes: &'a str,
    favorite: bool,
    secure_note: SecureNote,
    fields: Vec<FieldRequest<'a>>,
}

#[derive(Serialize)]
struct SecureNote {
    #[serde(rename = "type")]
    note_type: u8,
}

#[derive(Serialize)]
struct FieldRequest<'a> {
    #[serde(rename = "type")]
    field_type: u8,
    name: &'a str,
    value: &'a str,
}

pub(super) fn item_json(
    organization_id: Uuid,
    collection_id: Option<Uuid>,
    item: &DatabaseItem<'_>,
) -> serde_json::Result<Zeroizing<Vec<u8>>> {
    let fields = item
        .fields
        .iter()
        .map(|field| {
            let (field_type, name, value) = match *field {
                Field::Text(name, value) => (0, name, value),
                Field::Hidden(name, value) => (1, name, value),
            };
            FieldRequest {
                field_type,
                name,
                value,
            }
        })
        .collect();
    let request = ItemRequest {
        item_type: 2,
        organization_id,
        collection_ids: collection_id.map(|id| [id]),
        name: item.name,
        notes: item.notes,
        favorite: false,
        secure_note: SecureNote { note_type: 0 },
        fields,
    };
    let mut json = Zeroizing::new(Vec::new());
    serde_json::to_writer(&mut *json, &request)?;
    Ok(json)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct ItemResponse {
    id: Uuid,
    organization_id: Option<Uuid>,
    collection_ids: Option<Vec<Uuid>>,
    revision_date: Option<String>,
    #[serde(rename = "type")]
    item_type: Option<u8>,
    #[serde(default, deserialize_with = "secret_string")]
    name: Option<Zeroizing<String>>,
    #[serde(default, deserialize_with = "secret_string")]
    notes: Option<Zeroizing<String>>,
    fields: Option<Vec<FieldResponse>>,
}

// Only retain the value for Orbit's marker. Wipe other decoded field values
// even if deserializing a later part of the response fails.
#[derive(Deserialize)]
struct FieldResponse {
    #[serde(rename = "type")]
    field_type: Option<u8>,
    #[serde(default, deserialize_with = "secret_string")]
    name: Option<Zeroizing<String>>,
    #[serde(default, deserialize_with = "secret_string")]
    value: Option<Zeroizing<String>>,
}

fn secret_string<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Zeroizing<String>>, D::Error> {
    Option::<String>::deserialize(deserializer).map(|value| value.map(Zeroizing::new))
}

impl From<ItemResponse> for Item {
    fn from(response: ItemResponse) -> Self {
        let fields = response.fields.unwrap_or_default();
        let content = match (response.item_type, response.name, response.notes) {
            (Some(2), Some(name), Some(notes))
                if fields.iter().all(|field| {
                    field.field_type.is_some() && field.name.is_some() && field.value.is_some()
                }) =>
            {
                Some(contents(
                    &name,
                    &notes,
                    fields.iter().filter_map(|field| {
                        Some((
                            field.field_type?,
                            field.name.as_ref()?.as_str(),
                            field.value.as_ref()?.as_str(),
                        ))
                    }),
                ))
            }
            _ => None,
        };
        let mut source = None;
        for field in fields {
            if field.name.as_ref().map(|name| name.as_str()) == Some("orbit.source") {
                source = field.value.map(|source| source.to_string());
            }
        }
        Self {
            id: response.id,
            organization_id: response.organization_id,
            collection_ids: response.collection_ids.unwrap_or_default(),
            revision_date: response.revision_date,
            source,
            contents: content,
        }
    }
}

// Compare decrypted content within one run. The digest never leaves memory.
fn contents<'a>(
    name: &str,
    notes: &str,
    fields: impl Iterator<Item = (u8, &'a str, &'a str)>,
) -> [u8; 32] {
    let mut digest = Sha256::new();
    let mut text = |value: &str| {
        digest.update(value.len().to_le_bytes());
        digest.update(value.as_bytes());
    };
    text(name);
    text(notes);
    for (field_type, name, value) in fields {
        // Encode type as a fixed width prefix before the length-prefixed strings.
        digest.update([field_type]);
        for value in [name, value] {
            digest.update(value.len().to_le_bytes());
            digest.update(value.as_bytes());
        }
    }
    digest.finalize().into()
}
