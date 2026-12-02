use std::{future::Future, time::Duration};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::Mutex;

use crate::{activity_http::gateway_db, engine};

use super::{
    vault_result::{SetupVerified, SyncVerified},
    vault_session::Session,
};

static VAULT: Mutex<()> = Mutex::const_new(());
const DELIVERY_WAIT: Duration = Duration::from_secs(1);
const WORKER_BUDGET: Duration = Duration::from_secs(90);

pub(super) fn for_kind(kind: &str) -> bool {
    matches!(kind, "vault.setup" | "vault.sync")
}

fn invalid() -> laravel::Error {
    engine::fail("vault.binding_invalid")
}

#[derive(laravel::db::FromRow)]
struct Metadata {
    gateway: i64,
    version: i64,
    parent: Option<i64>,
}

struct Run {
    id: i64,
    kind: String,
    lock: String,
    input: Value,
    state: Value,
    configuration: Value,
}

impl Run {
    async fn load(id: i64) -> laravel::Result<Option<Self>> {
        let _writer = engine::WRITER.lock().await;
        let mut tx = gateway_db()?.begin().await?;
        engine::claim(&mut tx, id).await?;
        let row = engine::operation(&mut tx, id).await?.ok_or_else(invalid)?;
        let state = engine::state_of(&row);
        if engine::TERMINAL.contains(&row.status.as_str())
            || state["engine"]["receipt_outcome"].is_object()
        {
            return Ok(None);
        }
        let metadata = tx.query("select target_id as gateway, operation_version as version, parent_operation_id as parent
            from operations where id=? and target_type='vault' and target_id=node_id")
            .bind(id).select_one_as::<Metadata>().await?.ok_or_else(invalid)?;
        let lock = format!("vault:{}", metadata.gateway);
        if metadata.version != 1
            || metadata.parent.is_some()
            || !for_kind(&row.kind)
            || state["swamp_run_id"] != format!("engine-{id}")
            || state["engine"]["owner"] != "rust"
            || state["engine"]["local_plan"] != format!("{}.r1", row.kind)
            || state["engine"]["receipt_plan"]["kind"] != row.kind
            || state["engine"]["receipt_plan"]["fence"] != lock
            || row.lock_key.as_deref() != Some(&lock)
            || !state["engine"]["deadline_ms"]
                .as_i64()
                .is_some_and(|ms| ms > 0)
        {
            return Err(invalid());
        }
        let ciphertext = tx
            .query(
                "select value from settings where scope_type='gateway' and scope_id=0
            and key=? and is_secret=1 and value is not null",
            )
            .bind(format!("vault.operation.{id}"))
            .scalar::<String>()
            .await?
            .ok_or_else(invalid)?;
        if state["engine"]["vault_snapshot"] != hex::encode(Sha256::digest(ciphertext.as_bytes())) {
            return Err(invalid());
        }
        let plaintext = laravel::crypt::decrypt_string(&ciphertext).map_err(|_| invalid())?;
        let configuration = serde_json::from_str(&plaintext).map_err(|_| invalid())?;
        let input = serde_json::from_str(&row.input).map_err(|_| invalid())?;
        tx.commit().await?;
        Ok(Some(Self {
            id,
            kind: row.kind,
            lock,
            input,
            state,
            configuration,
        }))
    }

    fn effects(&self) -> &Value {
        &self.state["engine"]["vault_effects"]
    }

    fn unresolved(&self) -> bool {
        self.effects().as_object().is_some_and(|effects| {
            effects
                .values()
                .any(|effect| effect["phase"] != "confirmed")
        })
    }

    async fn stop(&self) -> laravel::Result<Option<&'static str>> {
        let mut tx = gateway_db()?.begin().await?;
        let row = engine::operation(&mut tx, self.id)
            .await?
            .ok_or_else(invalid)?;
        Ok(self.stop_for(&row))
    }

    fn stop_for(&self, row: &engine::OpRow) -> Option<&'static str> {
        if row.cancel_requested_at.is_some() {
            Some("operation.cancelled")
        } else if engine::now_ms()
            >= self.state["engine"]["deadline_ms"]
                .as_i64()
                .unwrap_or_default()
        {
            Some("operation.timed_out")
        } else {
            None
        }
    }

    async fn save(
        &mut self,
        update: impl FnOnce(&mut Value),
        allow_stopped: bool,
    ) -> laravel::Result<bool> {
        let _writer = engine::WRITER.lock().await;
        let mut tx = gateway_db()?.begin().await?;
        engine::claim(&mut tx, self.id).await?;
        let row = engine::operation(&mut tx, self.id)
            .await?
            .ok_or_else(invalid)?;
        if row.lock_key.as_deref() != Some(&self.lock) || engine::state_of(&row) != self.state {
            return Err(invalid());
        }
        if !allow_stopped && self.stop_for(&row).is_some() {
            return Ok(false);
        }
        update(&mut self.state);
        engine::change(&mut tx, self.id, false, "state=?", vec![self.state.clone()]).await?;
        tx.commit().await?;
        Ok(true)
    }

    async fn issue(
        &mut self,
        name: &str,
        scope: &Scope,
        cipher: Option<&str>,
        cleanup: bool,
    ) -> laravel::Result<bool> {
        self.save(|state| {
            state["engine"]["vault_effects"][name] = json!({"phase":"issued", "organization":scope.organization_id,
                "collection":scope.collection_id, "cipher":cipher});
        }, cleanup).await
    }

    async fn confirm(&mut self, name: &str, cipher: &str) -> laravel::Result<()> {
        self.save(
            |state| {
                let claim = &mut state["engine"]["vault_effects"][name];
                claim["phase"] = json!("confirmed");
                claim["cipher"] = json!(cipher);
            },
            true,
        )
        .await?;
        Ok(())
    }

    async fn issue_cipher(
        &mut self,
        name: &str,
        scope: &Scope,
        cipher: &str,
        revision: &str,
    ) -> laravel::Result<bool> {
        self.save(|state| {
            state["engine"]["vault_effects"][name] = json!({"phase":"issued", "organization":scope.organization_id,
                "collection":scope.collection_id, "cipher":cipher,"revision":revision});
        }, false).await
    }

    async fn finish(&mut self, outcome: Outcome) -> laravel::Result<()> {
        if self.unresolved() || matches!(outcome, Outcome::Pending) {
            return Err(engine::fail("vault.effect_unconfirmed"));
        }
        let (status, error, result) = match outcome {
            Outcome::Success(result) => ("succeeded", None, result),
            Outcome::Refused("operation.cancelled") => ("cancelled", None, json!([])),
            Outcome::Refused(code) => ("failed", Some(code), json!({"error_code":code})),
            Outcome::Pending => unreachable!(),
        };
        let now = engine::now_ms();
        self.save(
            |state| {
                let engine = &mut state["engine"];
                if engine["started_ms"].is_null() {
                    engine["started_ms"] = json!(now);
                }
                engine["finished_ms"] = json!(now);
                engine["start_pending"] = json!(false);
                engine["receipt_outcome"] =
                    json!({"status":status,"error_code":error,"result":result});
            },
            true,
        )
        .await?;
        Ok(())
    }

    async fn reserve_workspace(&mut self) -> laravel::Result<()> {
        let now = engine::now_ms();
        if self.state["engine"]["vault_workspace_until"]
            .as_i64()
            .is_some_and(|expires| expires > now)
        {
            return Err(engine::fail("vault.worker_pending"));
        }
        let lease = now + (WORKER_BUDGET.as_millis() as i64) + 5_000;
        self.save(
            |state| {
                let engine = &mut state["engine"];
                if engine["started_ms"].is_null() {
                    engine["started_ms"] = json!(now);
                }
                engine["vault_workspace_until"] = json!(lease);
            },
            true,
        )
        .await?;
        Ok(())
    }

    async fn release_workspace(&mut self) -> laravel::Result<()> {
        self.save(
            |state| state["engine"]["vault_workspace_until"] = Value::Null,
            true,
        )
        .await?;
        Ok(())
    }
}

enum Outcome {
    Success(Value),
    Refused(&'static str),
    Pending,
}

struct Scope {
    organization_id: String,
    organization_name: String,
    collection_id: String,
    collection_name: String,
}

fn row_text<'a>(row: &'a Value, field: &str) -> std::result::Result<&'a str, &'static str> {
    row[field]
        .as_str()
        .filter(|value| !value.is_empty() && value.len() <= 1024)
        .ok_or("vault.result_invalid")
}

fn select<'a>(
    list: &'a Value,
    refusal: &'static str,
    mut matches: impl FnMut(&Value) -> bool,
) -> std::result::Result<&'a Value, &'static str> {
    let rows = list
        .as_array()
        .filter(|rows| rows.len() <= 16_384)
        .ok_or("vault.result_invalid")?;
    let mut matching = rows.iter().filter(|row| matches(row));
    let chosen = matching.next().ok_or(refusal)?;
    if matching.next().is_some() {
        return Err(refusal);
    }
    Ok(chosen)
}

impl Scope {
    async fn resolve(
        session: &Session,
        configuration: &Value,
        configure: bool,
    ) -> std::result::Result<Self, &'static str> {
        let organizations = session.json(&["list", "organizations"]).await?;
        let requested = &configuration[if configure {
            "organization"
        } else {
            "organization_id"
        }];
        let organization = select(&organizations, "vault.organization_missing", |row| {
            &row["id"] == requested || (configure && &row["name"] == requested)
        })?;
        let organization_id = row_text(organization, "id")?;
        let collections = session.json(&["list", "collections"]).await?;
        let requested = &configuration[if configure {
            "collection"
        } else {
            "collection_id"
        }];
        let collection = select(&collections, "vault.collection_missing", |row| {
            row["organizationId"] == organization_id
                && (&row["id"] == requested || (configure && &row["name"] == requested))
        })?;
        let collection_id = row_text(collection, "id")?;
        if configuration["published"] == true
            && (configuration["previous"]["organization_id"] != organization_id
                || configuration["previous"]["collection_id"] != collection_id)
        {
            return Err("vault.items_published");
        }
        if collection["readOnly"] == true {
            return Err("vault.collection_read_only");
        }
        Ok(Self {
            organization_id: organization_id.into(),
            organization_name: row_text(organization, "name")?.into(),
            collection_id: collection_id.into(),
            collection_name: row_text(collection, "name")?.into(),
        })
    }

    async fn probe(
        &self,
        session: &Session,
        marker: &str,
    ) -> std::result::Result<Option<String>, &'static str> {
        let (active, trash) = self.inventory(session).await?;
        let mut selected = None;
        for item in active
            .into_iter()
            .chain(trash)
            .filter(|item| item["name"] == marker)
        {
            if item["organizationId"] != self.organization_id
                || item["collectionIds"] != json!([self.collection_id])
                || item["type"] != 2
                || selected.is_some()
            {
                return Err("vault.effect_ambiguous");
            }
            let id = row_text(&item, "id")?;
            uuid::Uuid::parse_str(id).map_err(|_| "vault.result_invalid")?;
            selected = Some(id.to_owned());
        }
        Ok(selected)
    }

    async fn inventory(
        &self,
        session: &Session,
    ) -> std::result::Result<(Vec<Value>, Vec<Value>), &'static str> {
        self.read_inventory(session, true).await
    }

    async fn read_inventory(
        &self,
        session: &Session,
        collection_only: bool,
    ) -> Result<(Vec<Value>, Vec<Value>), &'static str> {
        session.command(&["sync"]).await?;
        let mut query = vec!["--organizationid", self.organization_id.as_str()];
        if collection_only {
            query.extend(["--collectionid", self.collection_id.as_str()]);
        }
        let mut active = session
            .json(&[&["list", "items"][..], &query].concat())
            .await?;
        let mut trash = session
            .json(&[&["list", "items", "--trash"][..], &query].concat())
            .await?;
        let take = |value: &mut Value| {
            value
                .as_array_mut()
                .filter(|items| items.len() <= 16_384)
                .map(std::mem::take)
                .ok_or("vault.result_invalid")
        };
        Ok((take(&mut active)?, take(&mut trash)?))
    }
}

async fn setup(run: &mut Run, session: &Session) -> laravel::Result<Outcome> {
    let account = async {
        Ok::<_, &'static str>((
            session.email().await?,
            Scope::resolve(session, &run.configuration, true).await?,
        ))
    }
    .await;
    let (email, scope) = match account {
        Ok(account) => account,
        Err(code) => return Ok(Outcome::Refused(code)),
    };
    let revision = row_text(&run.state["engine"], "vault_snapshot").map_err(engine::fail)?;
    let marker = format!("Orbit setup check {} {}", run.id, &revision[..12]);
    let create = "probe-create";
    let delete = "probe-delete";
    if run.effects()[create].is_null() {
        if !matches!(scope.probe(session, &marker).await, Ok(None)) {
            return Ok(Outcome::Refused("vault.effect_ambiguous"));
        }
        if !run.issue(create, &scope, None, false).await? {
            return Ok(Outcome::Refused(
                run.stop().await?.unwrap_or("operation.cancelled"),
            ));
        }
        let item = json!({"type":2,"secureNote":{"type":0},"name":marker,"organizationId":scope.organization_id,
            "collectionIds":[scope.collection_id]});
        let _ = session.write(&["create", "item"], &item).await;
    }
    if run.effects()[create]["organization"] != scope.organization_id
        || run.effects()[create]["collection"] != scope.collection_id
    {
        return Ok(Outcome::Pending);
    }
    if run.effects()[create]["phase"] != "confirmed" {
        let Ok(Some(cipher)) = scope.probe(session, &marker).await else {
            return Ok(Outcome::Pending);
        };
        run.confirm(create, &cipher).await?;
    }
    let cipher = row_text(&run.effects()[create], "cipher")
        .map_err(engine::fail)?
        .to_owned();
    if run.effects()[delete]["phase"] != "confirmed" {
        let observed = match scope.probe(session, &marker).await {
            Ok(observed) => observed,
            Err(_) => return Ok(Outcome::Pending),
        };
        if run.effects()[delete].is_null() {
            run.issue(delete, &scope, Some(&cipher), true).await?;
        }
        if observed.as_deref().is_some_and(|id| id != cipher) {
            return Ok(Outcome::Pending);
        }
        if observed.is_some() {
            let _ = session
                .command(&["delete", "item", &cipher, "--permanent"])
                .await;
            if !matches!(scope.probe(session, &marker).await, Ok(None)) {
                return Ok(Outcome::Pending);
            }
        }
        run.confirm(delete, &cipher).await?;
    }
    if let Some(stop) = run.stop().await? {
        return Ok(Outcome::Refused(stop));
    }
    let private = ["client_secret", "master_password"]
        .map(|key| run.configuration[key].as_str().unwrap_or_default());
    let verified = SetupVerified {
        email,
        organization_id: scope.organization_id,
        organization_name: scope.organization_name,
        collection_id: scope.collection_id,
        collection_name: scope.collection_name,
    };
    Ok(verified
        .project(&private)
        .map(Outcome::Success)
        .unwrap_or(Outcome::Refused("vault.result_invalid")))
}

fn fields(item: &Value, saved: bool) -> std::result::Result<Vec<Value>, &'static str> {
    let rows = item["fields"]
        .as_array()
        .filter(|rows| rows.len() <= 64)
        .ok_or("vault.result_invalid")?;
    let mut fields = rows.iter().map(|field| {
        let name = row_text(field, "name")?;
        let value = field["value"].as_str().filter(|value| value.len() <= 32_768).ok_or("vault.result_invalid")?;
        let kind = if saved { field["type"].as_u64() } else { field["hidden"].as_bool().map(u64::from) };
        Ok(json!({"name":name,"value":value,"type":kind.filter(|kind| *kind <= 1).ok_or("vault.result_invalid")?}))
    }).collect::<std::result::Result<Vec<_>, &'static str>>()?;
    fields.sort_by(|left, right| left["name"].as_str().cmp(&right["name"].as_str()));
    if fields
        .windows(2)
        .any(|pair| pair[0]["name"] == pair[1]["name"])
    {
        return Err("vault.result_invalid");
    }
    Ok(fields)
}

fn sync_record(
    source: &str,
    fingerprint: &str,
    payload: &Value,
    active: &[Value],
    trash: &[Value],
) -> std::result::Result<Option<Value>, &'static str> {
    let matches = |item: &Value| source_matches(item, source);
    if trash.iter().any(matches) {
        return Err("vault.effect_ambiguous");
    }
    let mut marker = active.iter().filter(|item| matches(item));
    let Some(item) = marker.next() else {
        return Ok(None);
    };
    if marker.next().is_some()
        || [
            "type",
            "organizationId",
            "collectionIds",
            "name",
            "notes",
            "secureNote",
        ]
        .iter()
        .any(|key| item[key] != payload[key])
        || json!(fields(item, true)?) != payload["fields"]
    {
        return Err("vault.effect_ambiguous");
    }
    let cipher = row_text(item, "id")?;
    uuid::Uuid::parse_str(cipher).map_err(|_| "vault.result_invalid")?;
    let revision = row_text(item, "revisionDate")?;
    if !revision.bytes().all(|char| {
        char.is_ascii_digit() || matches!(char, b'T' | b'Z' | b'-' | b':' | b'.' | b'+')
    }) {
        return Err("vault.result_invalid");
    }
    SyncVerified {
        sources: vec![source.into()],
        cipher_ids: vec![cipher.into()],
        revisions: vec![revision.into()],
        fingerprints: vec![fingerprint.into()],
    }
    .project()
    .map(Some)
    .map_err(|_| "vault.result_invalid")
}

fn source_matches(item: &Value, source: &str) -> bool {
    item["fields"].as_array().is_some_and(|fields| {
        fields
            .iter()
            .any(|field| field["name"] == "orbit.source" && field["value"] == source)
    })
}

struct LedgerItem {
    source: String,
    cipher: String,
}

impl LedgerItem {
    fn parse(value: &Value) -> Result<Self, &'static str> {
        let cipher = row_text(value, "cipher_id")?;
        uuid::Uuid::parse_str(cipher).map_err(|_| "vault.result_invalid")?;
        Ok(Self {
            source: row_text(value, "source")?.into(),
            cipher: cipher.into(),
        })
    }

    fn find<'a>(
        &self,
        scope: &Scope,
        live: &'a [Value],
        trash: &'a [Value],
    ) -> Result<Option<(&'a Value, bool)>, &'static str> {
        let mut exact = live
            .iter()
            .map(|row| (row, false))
            .chain(trash.iter().map(|row| (row, true)))
            .filter(|(row, _)| row["id"] == self.cipher);
        let Some((item, deleted)) = exact.next() else {
            return Ok(None);
        };
        if exact.next().is_some()
            || !source_matches(item, &self.source)
            || item["type"] != 2
            || item["organizationId"] != scope.organization_id
        {
            return Err("vault.effect_ambiguous");
        }
        if item["collectionIds"] != json!([scope.collection_id]) {
            return Err("vault.item_shared");
        }
        Ok(Some((item, deleted)))
    }

    fn claim_matches(&self, effect: &Value, scope: &Scope) -> bool {
        effect["cipher"] == self.cipher
            && effect["organization"] == scope.organization_id
            && effect["collection"] == scope.collection_id
    }
}

async fn sync_delete(
    run: &mut Run,
    session: &Session,
    scope: &Scope,
    ledger: Option<&LedgerItem>,
) -> laravel::Result<Outcome> {
    if let Some(ledger) = ledger {
        let delete = "cipher-delete";
        let read = scope
            .read_inventory(session, false)
            .await
            .and_then(|(active, trash)| {
                ledger.find(scope, &active, &trash).and_then(|found| {
                    found
                        .map(|(item, _)| row_text(item, "revisionDate").map(str::to_owned))
                        .transpose()
                })
            });
        let observed = match read {
            Ok(value) => value,
            Err(code) => return Ok(Outcome::Refused(code)),
        };
        if let Some(revision) = observed {
            if !run.effects()[delete].is_null() {
                // A repeated event resolves the issued delete by absence, never by blindly issuing a second delete.
                return Ok(Outcome::Pending);
            }
            if !run
                .issue_cipher(delete, scope, &ledger.cipher, &revision)
                .await?
            {
                return Ok(Outcome::Refused(
                    run.stop().await?.unwrap_or("operation.cancelled"),
                ));
            }
            let _ = session
                .command(&["delete", "item", &ledger.cipher, "--permanent"])
                .await;
            let Ok((active, trash)) = scope.read_inventory(session, false).await else {
                return Ok(Outcome::Pending);
            };
            if !matches!(ledger.find(scope, &active, &trash), Ok(None)) {
                return Ok(Outcome::Pending);
            }
        }
        if run.effects()[delete]["phase"] == "issued" {
            if !ledger.claim_matches(&run.effects()[delete], scope) {
                return Ok(Outcome::Pending);
            }
            run.confirm(delete, &ledger.cipher).await?;
        }
    }
    let verified = SyncVerified {
        sources: vec![],
        cipher_ids: vec![],
        revisions: vec![],
        fingerprints: vec![],
    };
    Ok(run.stop().await?.map(Outcome::Refused).unwrap_or_else(|| {
        verified
            .project()
            .map(Outcome::Success)
            .unwrap_or(Outcome::Refused("vault.result_invalid"))
    }))
}

async fn sync_edit(
    run: &mut Run,
    session: &Session,
    scope: &Scope,
    ledger: &LedgerItem,
    fingerprint: &str,
    payload: &Value,
) -> laravel::Result<Outcome> {
    let edit = "cipher-edit";
    let read = || async {
        let (active, trash) = scope.read_inventory(session, false).await?;
        match ledger.find(scope, &active, &trash)? {
            Some((item, false)) => Ok(item.clone()),
            _ => Err("vault.cipher_missing"),
        }
    };
    let current = match read().await {
        Ok(item) => item,
        Err(code) => return Ok(Outcome::Refused(code)),
    };
    let verify = |item: &Value| {
        sync_record(
            &ledger.source,
            fingerprint,
            payload,
            std::slice::from_ref(item),
            &[],
        )
        .ok()
        .flatten()
    };
    let observed = match verify(&current) {
        Some(verified) => verified,
        None if run.effects()[edit].is_null() => {
            let revision = row_text(&current, "revisionDate").map_err(engine::fail)?;
            if !run
                .issue_cipher(edit, scope, &ledger.cipher, revision)
                .await?
            {
                return Ok(Outcome::Refused(
                    run.stop().await?.unwrap_or("operation.cancelled"),
                ));
            }
            let mut change = payload.clone();
            change["revisionDate"] = json!(revision);
            let _ = session
                .write(&["edit", "item", &ledger.cipher], &change)
                .await;
            let Ok(item) = read().await else {
                return Ok(Outcome::Pending);
            };
            let Some(verified) = verify(&item) else {
                return Ok(Outcome::Pending);
            };
            verified
        }
        None => return Ok(Outcome::Pending),
    };
    if run.effects()[edit]["phase"] == "issued" {
        if !ledger.claim_matches(&run.effects()[edit], scope) {
            return Ok(Outcome::Pending);
        }
        run.confirm(edit, &ledger.cipher).await?;
    }
    Ok(run
        .stop()
        .await?
        .map(Outcome::Refused)
        .unwrap_or(Outcome::Success(observed)))
}

async fn sync(run: &mut Run, session: &Session) -> laravel::Result<Outcome> {
    let plan = async {
        session.email().await?;
        let scope = Scope::resolve(session, &run.configuration, false).await?;
        let wanted = run.configuration["wanted"].as_array().filter(|items| items.len() <= 1).ok_or("vault.intent_changed")?;
        let ledger = run.configuration["ledger"].as_array().filter(|items| items.len() <= 1).ok_or("vault.intent_changed")?;
        if run.configuration["ledger"] != run.input["intent"]["ledger"]
            || run.input["intent"]["organization_id"] != scope.organization_id || run.input["intent"]["collection_id"] != scope.collection_id {
            return Err("vault.intent_changed");
        }
        let ledger = ledger.first().map(LedgerItem::parse).transpose()?;
        let Some(wanted) = wanted.first() else {
            if run.input["intent"]["wanted"] != json!([]) { return Err("vault.intent_changed"); }
            return Ok((scope, ledger, None));
        };
        let source = row_text(wanted, "source")?.to_owned();
        let fingerprint = row_text(wanted, "fingerprint")?.to_owned();
        if ledger.as_ref().is_some_and(|item| item.source != source) || run.input["intent"]["wanted"] != json!([{"source":source,"fingerprint":fingerprint}]) {
            return Err("vault.intent_changed");
        }
        let cipher = &wanted["cipher"];
        let fields = fields(cipher, false)?;
        if !fields.iter().any(|field| field["name"] == "orbit.source" && field["value"] == source) {
            return Err("vault.intent_changed");
        }
        let payload = json!({"type":2,"organizationId":scope.organization_id,"collectionIds":[scope.collection_id],
            "folderId":null,"name":row_text(cipher,"name")?,"notes":cipher["notes"],"secureNote":{"type":0},"favorite":false,"reprompt":0,"fields":fields});
        Ok((scope, ledger, Some((source, fingerprint, payload))))
    }.await;
    let (scope, ledger, wanted) = match plan {
        Ok(plan) => plan,
        Err(code) => return Ok(Outcome::Refused(code)),
    };
    let Some((source, fingerprint, payload)) = wanted else {
        return sync_delete(run, session, &scope, ledger.as_ref()).await;
    };
    if let Some(ledger) = ledger {
        return sync_edit(run, session, &scope, &ledger, &fingerprint, &payload).await;
    }
    let create = "cipher-create";
    let observe = || async {
        let (live, trash) = scope.inventory(session).await?;
        sync_record(&source, &fingerprint, &payload, &live, &trash)
    };
    let record = match observe().await {
        Ok(Some(record)) => record,
        Ok(None) if run.effects()[create].is_null() => {
            if !run.issue(create, &scope, None, false).await? {
                return Ok(Outcome::Refused(
                    run.stop().await?.unwrap_or("operation.cancelled"),
                ));
            }
            let _ = session.write(&["create", "item"], &payload).await;
            match observe().await {
                Ok(Some(record)) => record,
                _ => return Ok(Outcome::Pending),
            }
        }
        Ok(None) => return Ok(Outcome::Pending),
        Err(code) => return Ok(Outcome::Refused(code)),
    };
    if run.effects()[create]["phase"] == "issued" {
        if run.effects()[create]["organization"] != scope.organization_id
            || run.effects()[create]["collection"] != scope.collection_id
        {
            return Ok(Outcome::Pending);
        }
        let cipher = record["data"]["cipher_ids"][0]
            .as_str()
            .ok_or_else(invalid)?;
        run.confirm(create, cipher).await?;
    }
    Ok(run
        .stop()
        .await?
        .map(Outcome::Refused)
        .unwrap_or(Outcome::Success(record)))
}

pub(super) async fn advance(id: i64, deadline: bool) -> laravel::Result<()> {
    let guard = VAULT
        .try_lock()
        .map_err(|_| engine::fail("vault.worker_pending"))?;
    deliver(async move {
        let _guard = guard;
        advance_one(id, deadline).await
    })
    .await
}

async fn deliver(
    work: impl Future<Output = laravel::Result<()>> + Send + 'static,
) -> laravel::Result<()> {
    let context = laravel::context::Context::current().ok_or_else(invalid)?;
    let task = tokio::spawn(context.scope(async move {
        tokio::time::timeout(WORKER_BUDGET, work)
            .await
            .map_err(|_| engine::fail("vault.worker_budget_exceeded"))?
    }));
    // Dropping the join handle lets the bounded attempt complete. JetStream retries the delivery until its effects settle.
    tokio::time::timeout(DELIVERY_WAIT, task)
        .await
        .map_err(|_| engine::fail("vault.worker_pending"))?
        .map_err(|_| engine::fail("vault.worker_unavailable"))?
}

async fn advance_one(id: i64, deadline: bool) -> laravel::Result<()> {
    let Some(mut run) = Run::load(id).await? else {
        return Ok(());
    };
    let stop = run.stop().await?;
    if deadline && stop.is_none() {
        return Ok(());
    }
    if let Some(code) = stop
        && run.effects().is_null()
        && run.state["engine"]["vault_workspace_until"].is_null()
    {
        return run.finish(Outcome::Refused(code)).await;
    }
    run.reserve_workspace().await?;
    if let Some(code) = stop
        && run.effects().is_null()
    {
        Session::discard(&run.configuration, run.id).map_err(engine::fail)?;
        run.release_workspace().await?;
        return run.finish(Outcome::Refused(code)).await;
    }
    let session = match Session::open(&run.configuration, run.id).await {
        Ok(session) => session,
        Err("vault.custody_failed") => return Err(engine::fail("vault.custody_failed")),
        Err("vault.cli_failed" | "vault.cli_timeout") => {
            run.release_workspace().await?;
            return run.finish(Outcome::Refused("vault.login_failed")).await;
        }
        Err(code) => {
            run.release_workspace().await?;
            return run.finish(Outcome::Refused(code)).await;
        }
    };
    let outcome = if run.kind == "vault.setup" {
        setup(&mut run, &session).await
    } else {
        sync(&mut run, &session).await
    };
    let cleanup = session.close().await;
    if cleanup == Err("vault.custody_failed") {
        return Err(engine::fail("vault.custody_failed"));
    }
    run.release_workspace().await?;
    run.finish(match (outcome?, cleanup) {
        (Outcome::Success(_), Err(code)) => Outcome::Refused(code),
        (outcome, _) => outcome,
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn existing_cipher_is_selected_by_id_and_refuses_a_shared_collection() {
        let scope = Scope {
            organization_id: "org".into(),
            organization_name: "Organization".into(),
            collection_id: "owned".into(),
            collection_name: "Owned".into(),
        };
        let id = "05b2ba2f-874f-419e-9ac8-a2e41e3cb4d3";
        let ledger = LedgerItem::parse(&json!({"cipher_id":id,"source":"database:1"})).unwrap();
        let mut item = json!({"id":id,"type":2,"organizationId":"org","collectionIds":["owned"],
            "fields":[{"name":"orbit.source","value":"database:1","type":0}]});
        let alias = json!({"id":"05b2ba2f-874f-419e-9ac8-a2e41e3cb4d4","fields":item["fields"]});
        assert!(
            ledger
                .find(&scope, &[alias.clone()], &[])
                .unwrap()
                .is_none()
        );
        assert!(matches!(
            ledger.find(&scope, &[alias], &[item.clone()]),
            Ok(Some((_, true)))
        ));
        item["collectionIds"] = json!(["owned", "other"]);
        assert_eq!(ledger.find(&scope, &[item], &[]), Err("vault.item_shared"));
    }

    #[test]
    fn sync_accepts_only_the_expected_private_item_in_the_exact_scope() {
        let payload = json!({"type":2,"organizationId":"fixture-org","collectionIds":["fixture-collection"],
        "name":"Database fixture","notes":"Fixture note","secureNote":{"type":0},"fields":[
            {"name":"orbit.source","value":"database:1","type":0},
            {"name":"password","value":"fixture-value","type":1},
        ]});
        let mut observed = payload.clone();
        observed["id"] = json!("05b2ba2f-874f-419e-9ac8-a2e41e3cb4d3");
        observed["revisionDate"] = json!("2026-12-02T20:00:00Z");
        let confirmed = sync_record(
            "database:1",
            "fixture-fingerprint",
            &payload,
            &[observed.clone()],
            &[],
        )
        .unwrap()
        .unwrap();
        assert_eq!(confirmed["data"]["sources"], json!(["database:1"]));
        assert!(!confirmed.to_string().contains("fixture-value"));
        assert!(
            sync_record(
                "database:1",
                "fixture-fingerprint",
                &payload,
                &[],
                &[observed.clone()]
            )
            .is_err()
        );
        assert!(
            sync_record(
                "database:1",
                "fixture-fingerprint",
                &payload,
                &[observed.clone(), observed.clone()],
                &[]
            )
            .is_err()
        );
        observed["fields"][1]["value"] = json!("different-fixture-value");
        assert!(
            sync_record(
                "database:1",
                "fixture-fingerprint",
                &payload,
                &[observed],
                &[]
            )
            .is_err()
        );
    }

    #[tokio::test]
    async fn early_delivery_timeout_leaves_the_attempt_running() {
        let app = laravel::Application::configure()
            .replace_env(laravel::config::Env::default())
            .create();
        app.scope(async || {
            let (release, wait) = tokio::sync::oneshot::channel();
            let (complete, completed) = tokio::sync::oneshot::channel();
            let pending = deliver(async move {
                wait.await.unwrap();
                complete.send(()).unwrap();
                Ok(())
            })
            .await;
            assert!(pending.is_err());
            release.send(()).unwrap();
            tokio::time::timeout(Duration::from_secs(1), completed)
                .await
                .unwrap()
                .unwrap();
        })
        .await;
    }
}
