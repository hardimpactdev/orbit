//! Reserve a native role Operation before capturing its operation-bound inputs.
use laravel::{axum::http::StatusCode, db::AnyTransaction};
use serde_json::{Value, json};

use crate::activity_http::{Answer, error};

#[derive(Clone, Copy)]
pub(super) enum Kind {
    Add,
    Converge,
    Remove,
}

impl Kind {
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Add => "node.role_add",
            Self::Converge => "node.role_converge",
            Self::Remove => "node.role_remove",
        }
    }

    fn workflow(self) -> &'static str {
        match self {
            Self::Add | Self::Converge => "operation-node-role-add",
            Self::Remove => "node-role-remove",
        }
    }

    fn snapshot(self) -> (&'static str, &'static str) {
        match self {
            Self::Add | Self::Converge => ("_role", "native_role"),
            Self::Remove => ("_role_remove", "intent"),
        }
    }
}

pub(super) struct Identity<'a> {
    pub(super) kind: Kind,
    pub(super) node_id: i64,
    pub(super) request_id: &'a str,
    pub(super) key: Option<&'a str>,
    pub(super) fingerprint: Option<&'a str>,
}

pub(super) struct ReservedRole {
    pub(super) id: i64,
    node_id: i64,
    kind: Kind,
}

pub(super) async fn reserve(
    tx: &mut AnyTransaction<'_>,
    identity: Identity<'_>,
    public_input: &Value,
) -> laravel::Result<Result<ReservedRole, Answer>> {
    let Identity {
        kind,
        node_id,
        request_id,
        key,
        fingerprint,
    } = identity;
    let fence = format!("node:{node_id}");
    if tx
        .query("select id from operations where lock_key = ? limit 1")
        .bind(&fence)
        .scalar::<i64>()
        .await?
        .is_some()
    {
        return Ok(Err(error(
            StatusCode::CONFLICT,
            "operation.target_busy",
            "Another Operation owns this target.",
            json!({}),
        )));
    }
    if tx
        .query("select 1 from deprecated_operation_versions where kind=? and version=1")
        .bind(kind.name())
        .scalar::<i64>()
        .await?
        .is_some()
    {
        return Ok(Err(error(
            StatusCode::CONFLICT,
            "operation.version_deprecated",
            "This Gateway cannot admit the selected Operation version.",
            json!({}),
        )));
    }

    let at = crate::firewall::now();
    let id = tx.query("insert into operations
        (operation_version,child_versions,kind,target_type,target_id,node_id,lock_key,input,state,
            status,sequence,attempts,triggered_by,request_id,idempotency_key,idempotency_fingerprint,created_at,updated_at)
        values (1,'[]',?,'node',?,?,?,?,'[]','queued',1,0,'operator',?,?,?,?,?) returning id")
        .bind(kind.name()).bind(node_id).bind(node_id).bind(fence).bind(public_input.to_string())
        .bind(request_id).bind(key).bind(fingerprint).bind(&at).bind(&at)
        .insert_returning_id().await?.ok_or_else(|| crate::engine::fail("Node role admission vanished"))?;
    tx.query("update nodes set converge_digests = null, converge_digests_full = 0 where id = ?")
        .bind(node_id)
        .statement()
        .await?;
    crate::firewall_notices::operation(tx, id, true, true).await?;
    Ok(Ok(ReservedRole { id, node_id, kind }))
}

impl ReservedRole {
    /// The caller captures its snapshots after reserving the Operation. Consume this
    /// handle to bind the full input exactly once before the start can be dispatched.
    pub(super) async fn bind(
        self,
        tx: &mut AnyTransaction<'_>,
        input: &Value,
    ) -> laravel::Result<i64> {
        let (snapshot, intent) = self.kind.snapshot();
        if input["node_id"] != self.node_id
            || !input[snapshot].is_object()
            || !input[intent].is_object()
            || !input["participant_node_ids"].as_array().is_some_and(|ids| {
                ids.iter().any(|id| id == self.node_id)
                    && ids.iter().all(|id| id.as_i64().is_some_and(|id| id > 0))
            })
        {
            return Err(crate::engine::fail(
                "Native role input is not bound to the admitted Node",
            ));
        }
        let wrote = tx
            .query(
                "update operations set input=?,sequence=sequence+1,updated_at=?
             where id=? and node_id=? and kind=? and status='queued' and sequence=1",
            )
            .bind(input.to_string())
            .bind(crate::firewall::now())
            .bind(self.id)
            .bind(self.node_id)
            .bind(self.kind.name())
            .statement()
            .await?;
        if wrote.rows_affected() != 1 {
            return Err(crate::engine::fail(
                "Native role admission changed before binding",
            ));
        }
        crate::firewall_notices::operation(tx, self.id, false, false).await?;
        crate::firewall_swamp::start(tx, self.id, self.node_id, Some(self.kind.workflow())).await?;
        Ok(self.id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use laravel::{
        config::database::{ConnectionConfig, Database},
        db::DatabaseManager,
    };

    #[tokio::test]
    async fn dispatches_only_after_the_role_input_is_bound() -> laravel::Result<()> {
        let db = DatabaseManager::new(&Database::default(), ".")
            .connect(ConnectionConfig::new("sqlite::memory:"))?;
        let mut tx = db.begin().await?;
        for statement in [
            "create table operations (id integer primary key, operation_version integer, child_versions text, kind text,
                target_type text,target_id integer,node_id integer,lock_key text,input text,state text,status text,sequence integer,
                attempts integer,triggered_by text,request_id text,idempotency_key text,idempotency_fingerprint text,created_at text,
                updated_at text,current_step text)",
            "create table deprecated_operation_versions (kind text, version integer)",
            "create table rust_firewall_starts (operation_id integer)",
            "create table rust_firewall_notices (type text,fleet integer,notice text)",
            "create table nodes (id integer primary key,converge_digests text,converge_digests_full integer)",
            "insert into nodes values (2,'old',1)",
        ] {
            tx.query(statement).statement().await?;
        }
        let public = json!({"node_id":2,"role":"ingress","converge":true});
        let operation = reserve(
            &mut tx,
            Identity {
                kind: Kind::Converge,
                node_id: 2,
                request_id: "fixture",
                key: None,
                fingerprint: None,
            },
            &public,
        )
        .await?
        .unwrap();
        assert_eq!(operation.id, 1);
        assert!(
            tx.query("select operation_id from rust_firewall_starts")
                .scalar::<i64>()
                .await?
                .is_none()
        );

        let input = json!({"node_id":2,"role":"ingress","converge":true,
            "_role":{},"native_role":{"node_id":2},"participant_node_ids":[1,2]});
        operation.bind(&mut tx, &input).await?;
        assert_eq!(
            tx.query("select operation_id from rust_firewall_starts")
                .scalar::<i64>()
                .await?,
            Some(1)
        );
        assert_eq!(
            tx.query("select sequence from operations where id=1")
                .scalar::<i64>()
                .await?,
            Some(2)
        );
        assert_eq!(
            tx.query(
                "select json_extract(state,'$.swamp_start.workflow') from operations where id=1"
            )
            .scalar::<String>()
            .await?
            .as_deref(),
            Some("operation-node-role-add"),
        );
        assert_eq!(
            tx.query("select converge_digests_full from nodes where id=2")
                .scalar::<i64>()
                .await?,
            Some(0)
        );
        Ok(())
    }
}
