//! Typed PostgreSQL ACL reads and mutations on authenticated, identified resources.
use std::{cell::Cell, path::Path};

use orbit_executor_core::order::VerifiedOrder;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio_postgres::Client;

use crate::database_run::{self, Login, Run, Target};
use crate::postgres_create::{check_role, commit, lock_roles, stale, within_write, Cluster};
use crate::postgres_managed::{check_login, login_service, query_failed, validate_names, within};
use crate::postgres_removal::{database_oid, owner_oid, validate_role};
use crate::{invalid, Failure};

const LIMIT: i64 = 65;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Read {
    run: Target,
    cluster: Cluster,
    database: String,
    owner: String,
    schema: String,
    #[serde(rename = "sealed")]
    _sealed: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Acl {
    run: Target,
    cluster: Cluster,
    database: String,
    owner: String,
    schema: String,
    identity: Identity,
    role: String,
    role_oid: u32,
    resource: Resource,
    #[serde(rename = "sealed")]
    _sealed: String,
}

#[derive(Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
#[expect(clippy::struct_field_names, reason = "Match the signed Postgres identity fields")]
struct Identity {
    database_oid: u32,
    owner_oid: u32,
    schema_oid: u32,
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Kind {
    Table,
    Sequence,
}

impl Kind {
    fn acl_code(self) -> &'static str {
        match self {
            Self::Table => "r",
            Self::Sequence => "S",
        }
    }

    fn sql(self) -> &'static str {
        match self {
            Self::Table => "TABLE",
            Self::Sequence => "SEQUENCE",
        }
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Relation {
    oid: u32,
    name: String,
    kind: Kind,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Resource {
    Database,
    Schema,
    Relation { relation: Relation },
    Default { object: Kind },
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Restriction {
    DatabasePublic,
    SchemaPublic,
    SchemaOwner,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Restrict {
    run: Target,
    cluster: Cluster,
    database: String,
    database_oid: u32,
    owner: String,
    owner_oid: u32,
    schema_oid: Option<u32>,
    restriction: Restriction,
    #[serde(rename = "sealed")]
    _sealed: String,
}

/// Applies and reads back one database or public-schema ACL change.
///
/// # Errors
///
/// The cluster, owner, database, schema, ACL or commit could not be verified.
pub fn postgres_acl_restrict(order: &VerifiedOrder, key: &Path) -> Result<Value, Failure> {
    let input: Restrict = database_run::input(order)?;
    validate_role(&input.run, &input.owner)?;
    validate_names(&[&input.database])?;
    let login: Login = database_run::secret(order, key)?;
    let run = Run::attach(&input.run)?;
    let submitted = Cell::new(false);
    within_write(&run, &submitted, async {
        let client = session(&run, &input.database, &login.password).await?;
        input.cluster.check(&client).await?;
        lock_roles(&client).await?;
        check_role(&client, &input.owner, input.owner_oid).await?;
        if database_oid(&client, &input.database, input.owner_oid).await? != Some(input.database_oid) {
            return Err(stale());
        }
        let schema_oid: u32 = client.query_one(
            "SELECT n.oid FROM pg_namespace n JOIN pg_roles r ON r.oid=n.nspowner
             WHERE n.nspname='public' AND (r.oid=$1 OR r.rolname='pg_database_owner')",
            &[&input.owner_oid],
        ).await.map_err(|_| stale())?.try_get(0).map_err(|_| query_failed())?;
        if input.schema_oid.is_some_and(|expected| expected != schema_oid) {
            return Err(stale());
        }
        let (sql, verify, target) = match input.restriction {
            Restriction::DatabasePublic => (
                format!("REVOKE ALL ON DATABASE \"{}\" FROM PUBLIC", input.database),
                "SELECT NOT EXISTS (SELECT FROM pg_database d, LATERAL aclexplode(d.datacl)
                   WHERE d.oid=$1 AND grantee=$2)",
                input.database_oid,
            ),
            Restriction::SchemaPublic => (
                "REVOKE CREATE ON SCHEMA public FROM PUBLIC".to_owned(),
                "SELECT NOT EXISTS (SELECT FROM pg_namespace n, LATERAL aclexplode(n.nspacl)
                   WHERE n.oid=$1 AND grantee=$2 AND privilege_type='CREATE')",
                schema_oid,
            ),
            Restriction::SchemaOwner => (
                format!("GRANT ALL ON SCHEMA public TO \"{}\"", input.owner),
                "SELECT count(DISTINCT privilege_type)=2 FROM pg_namespace n,
                   LATERAL aclexplode(n.nspacl) WHERE n.oid=$1 AND grantee=$2
                   AND privilege_type IN ('CREATE','USAGE')",
                schema_oid,
            ),
        };
        let grantee = if matches!(input.restriction, Restriction::SchemaOwner) {
            input.owner_oid
        } else {
            0
        };
        client.batch_execute(&sql).await.map_err(|_| query_failed())?;
        let applied = client.query_one(verify, &[&target, &grantee]).await
            .map_err(|_| query_failed())?.try_get::<_,bool>(0).map_err(|_| query_failed())?;
        if !applied {
            return Err(stale());
        }
        submitted.set(true);
        commit(&client, &run).await?;
        Ok(json!({"cluster": input.cluster,"database_oid":input.database_oid,
            "owner_oid":input.owner_oid,"schema_oid":schema_oid}))
    })
}

async fn session(run: &Run<'_>, database: &str, password: &str) -> Result<Client, Failure> {
    let client = login_service(run, database, "postgres", password).await?;
    check_login(&client, database, "postgres").await?;
    client
        .batch_execute("SET search_path = pg_catalog, pg_temp; SET lock_timeout = '3s'")
        .await
        .map_err(|_| query_failed())?;
    Ok(client)
}

async fn identity(
    client: &Client,
    database: &str,
    owner: &str,
    schema: &str,
) -> Result<Identity, Failure> {
    let owner_oid = owner_oid(client, owner).await?.ok_or_else(stale)?;
    let database_oid = database_oid(client, database, owner_oid)
        .await?
        .ok_or_else(stale)?;
    let schema_oid = client.query_one(
        "SELECT n.oid FROM pg_namespace n JOIN pg_roles r ON r.oid=n.nspowner
         WHERE n.nspname=$1 AND (r.oid=$2 OR r.rolname='pg_database_owner')
           AND NOT EXISTS (SELECT FROM aclexplode(coalesce(n.nspacl, acldefault('n', n.nspowner)))
                           WHERE grantee=0 AND (privilege_type <> 'USAGE' OR is_grantable))
           AND NOT EXISTS (SELECT FROM pg_database d, LATERAL aclexplode(coalesce(d.datacl, acldefault('d', d.datdba)))
                           WHERE d.oid=$3 AND grantee=0)
           AND NOT EXISTS (SELECT FROM pg_default_acl d, LATERAL aclexplode(d.defaclacl)
                           WHERE d.defaclrole=$2 AND d.defaclnamespace IN (0,n.oid)
                             AND d.defaclobjtype IN ('r','S') AND grantee=0)",
        &[&schema, &owner_oid, &database_oid],
    ).await.map_err(|_| stale())?.try_get(0).map_err(|_| query_failed())?;
    Ok(Identity {
        database_oid,
        owner_oid,
        schema_oid,
    })
}

/// Reads the scope of one schema and its bounded, owner-controlled relation inventory.
///
/// # Errors
///
/// The order, run, login or supported schema scope could not be established.
pub fn postgres_schema_acl_read(order: &VerifiedOrder, key: &Path) -> Result<Value, Failure> {
    let input: Read = database_run::input(order)?;
    validate_names(&[&input.database, &input.owner, &input.schema])?;
    if input.run.user != "postgres" {
        return Err(invalid("invalid administrative PostgreSQL login"));
    }
    let login: Login = database_run::secret(order, key)?;
    let run = Run::attach(&input.run)?;
    within(run.deadline, async {
        let client = session(&run, &input.database, &login.password).await?;
        input.cluster.check(&client).await?;
        let identity = identity(&client, &input.database, &input.owner, &input.schema).await?;
        let rows = client.query(
            "SELECT c.oid, c.relname::text, c.relkind::text, c.relowner=$2 AND NOT c.relrowsecurity
                      AND NOT EXISTS (SELECT FROM aclexplode(c.relacl) WHERE grantee=0)
                      AND NOT EXISTS (SELECT FROM pg_attribute a, LATERAL aclexplode(a.attacl)
                                      WHERE a.attrelid=c.oid AND grantee=0)
             FROM pg_class c WHERE c.relnamespace=$1 AND c.relkind NOT IN ('i','I','t','c')
             ORDER BY c.oid LIMIT $3",
            &[&identity.schema_oid, &identity.owner_oid, &LIMIT],
        ).await.map_err(|_| query_failed())?;
        if rows.len() >= usize::try_from(LIMIT).map_err(|_| query_failed())? {
            return Err(stale());
        }
        let mut relations = Vec::with_capacity(rows.len());
        for row in rows {
            let name: String = row.get(1);
            validate_names(&[&name])?;
            let kind = match (row.get::<_, &str>(2), row.get::<_, bool>(3)) {
                ("r", true) => Kind::Table,
                ("S", true) => Kind::Sequence,
                _ => return Err(stale()),
            };
            relations.push(Relation {
                oid: row.get(0),
                name,
                kind,
            });
        }
        run.check()?;
        Ok(json!({"cluster": input.cluster, "identity": identity, "relations": relations}))
    })
}

impl Acl {
    fn validate(&self) -> Result<(), Failure> {
        validate_role(&self.run, &self.role)?;
        validate_names(&[&self.database, &self.owner, &self.schema])?;
        if self.role_oid == self.identity.owner_oid {
            return Err(invalid("the ACL grantee is the resource owner"));
        }
        if let Resource::Relation { relation } = &self.resource {
            validate_names(&[&relation.name])?;
        }
        Ok(())
    }

    async fn facts(&self, client: &Client) -> Result<(bool, bool), Failure> {
        let role = &self.role_oid;
        let ids = &self.identity;
        let default_kind = match self.resource {
            Resource::Default { object } => object.acl_code(),
            _ => "",
        };
        let (sql, params): (_, Vec<&(dyn tokio_postgres::types::ToSql + Sync)>) = match &self.resource {
            Resource::Database => (
                "SELECT count(*)=1, count(*) <= 1 AND coalesce(bool_and(privilege_type='CONNECT' AND NOT is_grantable),true)
                 FROM pg_database d, LATERAL aclexplode(d.datacl) WHERE d.oid=$1 AND grantee=$2",
                vec![&ids.database_oid, role],
            ),
            Resource::Schema => (
                "SELECT count(*)=1, count(*) <= 1 AND coalesce(bool_and(privilege_type='USAGE' AND NOT is_grantable),true)
                 FROM pg_namespace n, LATERAL aclexplode(n.nspacl) WHERE n.oid=$1 AND grantee=$2",
                vec![&ids.schema_oid, role],
            ),
            Resource::Relation { relation } => {
                let found: bool = client.query_one(
                    "SELECT EXISTS (SELECT FROM pg_class WHERE oid=$1 AND relname=$2 AND relnamespace=$3
                                    AND relowner=$4 AND relkind::text=CASE WHEN $5='S' THEN 'S' ELSE 'r' END AND NOT relrowsecurity)",
                    &[&relation.oid, &relation.name, &ids.schema_oid, &ids.owner_oid, &relation.kind.acl_code()],
                ).await.map_err(|_| query_failed())?.get(0);
                if !found {
                    return Err(stale());
                }
                (
                    "SELECT count(*)=1, count(*) <= 1 AND coalesce(bool_and(privilege_type='SELECT' AND NOT is_grantable),true)
                     FROM pg_class c, LATERAL aclexplode(c.relacl)
                     WHERE c.oid=$1 AND grantee=$2",
                    vec![&relation.oid, role],
                )
            }
            Resource::Default { .. } => (
                "SELECT count(*)=1, count(*) <= 1 AND coalesce(bool_and(privilege_type='SELECT' AND NOT is_grantable),true)
                 FROM pg_default_acl d, LATERAL aclexplode(d.defaclacl)
                 WHERE d.defaclrole=$1 AND d.defaclobjtype::text=$2 AND grantee IN (0,$3)
                   AND (d.defaclnamespace=$4 OR d.defaclnamespace=0)
                 HAVING coalesce(bool_and(grantee=$3 AND grantor=$1 AND d.defaclnamespace=$4),true)",
                vec![&ids.owner_oid, &default_kind, role, &ids.schema_oid],
            ),
        };
        let row = client.query_one(sql, &params).await.map_err(|_| stale())?;
        Ok((row.get(0), row.get(1)))
    }

    fn grant(&self) -> String {
        let role = &self.role;
        let schema = &self.schema;
        match &self.resource {
            Resource::Database => format!("GRANT CONNECT ON DATABASE \"{}\" TO \"{role}\"", self.database),
            Resource::Schema => format!("GRANT USAGE ON SCHEMA \"{schema}\" TO \"{role}\""),
            Resource::Relation { relation } => format!(
                "GRANT SELECT ON {} \"{schema}\".\"{}\" TO \"{role}\"",
                relation.kind.sql(), relation.name,
            ),
            Resource::Default { object } => format!(
                "ALTER DEFAULT PRIVILEGES FOR ROLE \"{}\" IN SCHEMA \"{schema}\" GRANT SELECT ON {}S TO \"{role}\"",
                self.owner, object.sql(),
            ),
        }
    }
}

#[expect(clippy::fn_params_excessive_bools, reason = "Read and write use the same validated database transaction")]
fn acl(order: &VerifiedOrder, key: &Path, write: bool) -> Result<Value, Failure> {
    let input: Acl = database_run::input(order)?;
    input.validate()?;
    let login: Login = database_run::secret(order, key)?;
    let run = Run::attach(&input.run)?;
    within(run.deadline, async {
        let client = session(&run, &input.database, &login.password).await?;
        input.cluster.check(&client).await?;
        lock_roles(&client).await?;
        if identity(&client, &input.database, &input.owner, &input.schema).await? != input.identity
        {
            return Err(stale());
        }
        check_role(&client, &input.role, input.role_oid).await?;
        let (present, exact) = input.facts(&client).await?;
        if !exact {
            return Err(stale());
        }
        if write && !present {
            client
                .batch_execute(&input.grant())
                .await
                .map_err(|_| query_failed())?;
            if input.facts(&client).await? != (true, true) {
                return Err(stale());
            }
        }
        commit(&client, &run).await?;
        Ok(
            json!({"identity": input.identity, "role_oid": input.role_oid, "present": present || write}),
        )
    })
}

/// Reads the direct ACL of a single identified resource.
///
/// # Errors
///
/// The identity could not be established or the entry has unexpected privileges.
pub fn postgres_acl_read(order: &VerifiedOrder, key: &Path) -> Result<Value, Failure> {
    acl(order, key, false)
}

/// Grants one typed privilege and reads it back on the same identified resource.
///
/// # Errors
///
/// The identity, existing ACL or commit could not be established.
pub fn postgres_acl_ensure(order: &VerifiedOrder, key: &Path) -> Result<Value, Failure> {
    acl(order, key, true)
}
