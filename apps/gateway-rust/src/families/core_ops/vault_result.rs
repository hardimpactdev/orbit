use std::collections::HashSet;

use serde::Serialize;
use serde_json::{Value, json};

const MAX_STRING_BYTES: usize = 1024;
const MAX_ITEMS: usize = 4096;
const MAX_RESULT_BYTES: usize = 262_144;

#[derive(Debug, PartialEq, Eq)]
pub(super) enum InvalidResult {
    Metadata,
    Ledger,
}

#[derive(Serialize)]
pub(super) struct SetupVerified {
    pub email: String,
    pub organization_id: String,
    pub organization_name: String,
    pub collection_id: String,
    pub collection_name: String,
}

impl SetupVerified {
    pub(super) fn project(&self, private: &[&str]) -> Result<Value, InvalidResult> {
        let fields = [
            &self.email,
            &self.organization_id,
            &self.organization_name,
            &self.collection_id,
            &self.collection_name,
        ];
        if fields.iter().any(|field| {
            field.is_empty()
                || field.len() > MAX_STRING_BYTES
                || private
                    .iter()
                    .any(|secret| !secret.is_empty() && field.contains(secret))
        }) {
            return Err(InvalidResult::Metadata);
        }
        let mut data = json!(self);
        data["backend"] = json!("configured");
        bounded(data)
    }
}

pub(super) struct SyncVerified {
    pub sources: Vec<String>,
    pub cipher_ids: Vec<String>,
    pub revisions: Vec<String>,
    pub fingerprints: Vec<String>,
}

impl SyncVerified {
    pub(super) fn project(&self) -> Result<Value, InvalidResult> {
        let fields = [
            &self.sources,
            &self.cipher_ids,
            &self.revisions,
            &self.fingerprints,
        ];
        let count = self.sources.len();
        if count > MAX_ITEMS
            || fields.iter().any(|field| {
                field.len() != count || field.iter().any(|entry| entry.len() > MAX_STRING_BYTES)
            })
            || self.sources.iter().collect::<HashSet<_>>().len() != count
        {
            return Err(InvalidResult::Ledger);
        }
        bounded(json!({
            "backend": "synced",
            "sources": self.sources,
            "cipher_ids": self.cipher_ids,
            "revisions": self.revisions,
            "fingerprints": self.fingerprints
        }))
    }
}

fn bounded(data: Value) -> Result<Value, InvalidResult> {
    let result = json!({"outcome": "succeeded", "data": data});
    if crate::php_json::encode(&result).len() > MAX_RESULT_BYTES {
        return Err(InvalidResult::Metadata);
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn setup_checks_all_fields_for_private_values_and_returns_only_public_metadata() {
        let verified = SetupVerified {
            email: "fixture@example.test".into(),
            organization_id: "org".into(),
            organization_name: "Organization".into(),
            collection_id: "collection".into(),
            collection_name: "Fixture collection".into(),
        };
        assert_eq!(
            verified.project(&["Fixture", ""]),
            Err(InvalidResult::Metadata)
        );
        let result = verified.project(&["private", ""]).unwrap();
        assert_eq!(result["outcome"], "succeeded");
        assert_eq!(result["data"]["backend"], "configured");
        assert_eq!(result["data"]["email"], "fixture@example.test");
        assert_eq!(result["data"].as_object().unwrap().len(), 6);
    }

    #[test]
    fn sync_accepts_empty_ledger_and_rejects_mismatched_and_duplicate_rows() {
        let mut verified = SyncVerified {
            sources: Vec::new(),
            cipher_ids: Vec::new(),
            revisions: Vec::new(),
            fingerprints: Vec::new(),
        };
        assert_eq!(verified.project().unwrap()["data"]["sources"], json!([]));
        verified.sources = vec!["db".into()];
        assert_eq!(verified.project(), Err(InvalidResult::Ledger));
        verified.sources.push("db".into());
        verified.cipher_ids = vec!["a".into(), "b".into()];
        verified.revisions = vec!["rev".into(); 2];
        verified.fingerprints = vec!["fp".into(); 2];
        assert_eq!(verified.project(), Err(InvalidResult::Ledger));
        verified.sources[1] = "db2".into();
        assert_eq!(
            verified.project().unwrap()["data"]["cipher_ids"],
            json!(["a", "b"])
        );
    }

    #[test]
    fn result_size_counts_php_unicode_and_slash_escapes() {
        assert_eq!(
            bounded(json!({"field": "🧪/".repeat(18_725)})),
            Err(InvalidResult::Metadata)
        );
    }
}
