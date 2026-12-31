//! Selections and expiring previews are separate. Only a consumed preview grants ownership.
use chrono::Utc;
use laravel::{crypt::Encrypted, model::FillValue};
use orbit_extension::{HostResult, Refusal, Secret};
use orbit_hub_core::db::{self, sql};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
    SLUG, paused,
    policy::{Approvals, Profile, StoredWebApproval, WebContext},
    provider::Policy,
    stale, storage,
};

pub(super) struct Credentials {
    pub token: Secret,
    pub generation: String,
    pub manage: bool,
}

pub(super) struct Selection {
    pub node: String,
    pub id: String,
    pub profile: Profile,
    pub approvals: Option<Approvals>,
    pub web_context: WebContext,
}

fn missing() -> Refusal {
    Refusal::conflict(
        "upcloud.not_configured",
        "Save a scoped UpCloud token first.",
    )
}

pub(super) async fn credentials() -> HostResult<Credentials> {
    let row = sql("SELECT token,generation,manage FROM upcloud_settings")
        .map_err(storage)?
        .select_one()
        .await
        .map_err(storage)?
        .ok_or_else(missing)?;
    let token: Encrypted<String> = row.try_get(0).map_err(storage)?;
    Ok(Credentials {
        token: Secret::new(token.into_inner()),
        generation: row.try_get(1).map_err(storage)?,
        manage: row.try_get(2).map_err(storage)?,
    })
}

pub(super) async fn connection(generation: &str, status: &str) -> HostResult<()> {
    sql("UPDATE upcloud_settings SET connection=?2 WHERE generation=?1")
        .map_err(storage)?
        .bind(generation)
        .bind(status)
        .statement()
        .await
        .map_err(storage)?;
    Ok(())
}

pub(super) async fn pause() -> HostResult<()> {
    sql("UPDATE upcloud_settings SET manage=0, generation=?1")
        .map_err(storage)?
        .bind(Uuid::new_v4().to_string())
        .statement()
        .await
        .map_err(storage)?;
    sql("DELETE FROM upcloud_previews")
        .map_err(storage)?
        .delete()
        .await
        .map_err(storage)?;
    sql("DELETE FROM upcloud_firewalls")
        .map_err(storage)?
        .delete()
        .await
        .map_err(storage)?;
    Ok(())
}

pub(super) async fn configure(token: Option<String>, manage: Option<bool>) -> HostResult<()> {
    orbit_extension::transaction(storage, async {
        if !db::extensions::is_enabled(SLUG).await.map_err(storage)? {
            return Err(paused());
        }
        if let Some(token) = token {
            pause().await?;
            let encrypted = FillValue::<Encrypted<String>>::fill(token).await.map_err(storage)?;
            sql("INSERT INTO upcloud_settings(id,token,generation) VALUES (1,?1,?2)
                ON CONFLICT(id) DO UPDATE SET token=excluded.token, generation=excluded.generation, connection='unverified'")
            .map_err(storage)?
            .bind(encrypted)
            .bind(Uuid::new_v4().to_string())
            .statement()
            .await
            .map_err(storage)?;
        }
        match manage {
            Some(false) => pause().await?,
            Some(true) if sql("UPDATE upcloud_settings SET manage=1").map_err(storage)?.update().await.map_err(storage)? == 0 => return Err(missing()),
            _ => (),
        }
        Ok(())
    })
    .await
}

pub(super) async fn settings() -> laravel::Result<Value> {
    let row = sql("SELECT manage,connection FROM upcloud_settings")?
        .select_one()
        .await?;
    let (manage, connection) = match &row {
        Some(r) => (r.try_get::<bool>(0)?, r.try_get::<String>(1)?),
        None => (false, "not_configured".into()),
    };
    let mut nodes = Vec::new();
    for r in sql("SELECT (SELECT name FROM nodes WHERE id = node),uuid,status,last_error,checked_at,submitted_at,pending FROM upcloud_firewalls ORDER BY (SELECT name FROM nodes WHERE id = node)")?
        .select()
        .await?
    {
        nodes.push(json!({"node":r.try_get::<String>(0)?,"uuid":r.try_get::<String>(1)?,
            "pending_allow_ids":serde_json::from_str::<Vec<i64>>(&r.try_get::<String>(6)?).map_err(|_|laravel::Error::msg("invalid UpCloud pending rules"))?,
            "status":r.try_get::<String>(2)?,"last_error":r.try_get::<Option<String>>(3)?,
            "checked_at":r.try_get::<Option<i64>>(4)?,"submitted_at":r.try_get::<Option<i64>>(5)?}));
    }
    Ok(
        json!({"configured":row.is_some(),"connection":connection,"manage_firewalls":manage,"nodes":nodes}),
    )
}

pub(super) async fn history(node: &str) -> laravel::Result<Value> {
    let mut changes = vec![];
    for row in sql("SELECT uuid,recorded_at,snapshot,outcome,attempts FROM upcloud_changes WHERE node=(SELECT id FROM nodes WHERE name = ?1) ORDER BY id DESC LIMIT 10")?
        .bind(node)
        .select()
        .await?
    {
        let snapshot: Encrypted<Value> = row.try_get(2)?;
        let (before, after): (Policy, Policy) = serde_json::from_value(snapshot.into_inner()).map_err(|_| laravel::Error::msg("invalid UpCloud snapshot"))?;
        changes.push(json!({"uuid":row.try_get::<String>(0)?,"recorded_at":row.try_get::<i64>(1)?,
            "before":before.visible(),"desired":after.visible(),"attempts":row.try_get::<i64>(4)?,"outcome":row.try_get::<String>(3)?}));
    }
    let settings = settings().await?;
    let selection = settings["nodes"]
        .as_array()
        .and_then(|nodes| nodes.iter().find(|r| r["node"] == node));
    Ok(json!({"node":node,"selected":selection.is_some(),"selection":selection,"changes":changes}))
}

pub(super) async fn forget(node: &str) -> HostResult<()> {
    orbit_extension::transaction(storage, async {
        sql("DELETE FROM upcloud_previews WHERE node=(SELECT id FROM nodes WHERE name = ?1)")
            .map_err(storage)?
            .bind(node)
            .delete()
            .await
            .map_err(storage)?;
        sql("DELETE FROM upcloud_firewalls WHERE node=(SELECT id FROM nodes WHERE name = ?1)")
            .map_err(storage)?
            .bind(node)
            .delete()
            .await
            .map_err(storage)?;
        Ok(())
    })
    .await
}

pub(super) async fn preview(
    selection: &Selection,
    generation: &str,
    fingerprint: &str,
) -> HostResult<i64> {
    let expires = Utc::now().timestamp() + 600;
    let saved = sql("INSERT INTO upcloud_previews(node,nonce,expires,profile,fingerprint)
        SELECT (SELECT id FROM nodes WHERE name = ?1),?2,?3,?4,?5 FROM upcloud_settings WHERE generation=?6
        ON CONFLICT(node) DO UPDATE SET nonce=excluded.nonce,expires=excluded.expires,profile=excluded.profile,fingerprint=excluded.fingerprint")
    .map_err(storage)?
    .bind(&selection.node)
    .bind(&selection.id)
    .bind(expires)
    .bind(json!(selection.profile).to_string())
    .bind(fingerprint)
    .bind(generation)
    .update()
    .await
    .map_err(storage)?;
    if saved != 1 {
        return Err(stale());
    }
    Ok(expires)
}

pub(super) async fn pending(node: String, id: String) -> HostResult<(Selection, String)> {
    let row = sql("SELECT profile,fingerprint FROM upcloud_previews WHERE node=(SELECT id FROM nodes WHERE name = ?1) AND nonce=?2 AND expires>unixepoch()")
        .map_err(storage)?
        .bind(&node)
        .bind(&id)
        .select_one()
        .await
        .map_err(storage)?
        .ok_or_else(stale)?;
    let profile =
        serde_json::from_str(&row.try_get::<String>(0).map_err(storage)?).map_err(|_| stale())?;
    Ok((
        Selection {
            node,
            id,
            profile,
            approvals: None,
            web_context: WebContext::New,
        },
        row.try_get(1).map_err(storage)?,
    ))
}

pub(super) async fn own(
    s: &Selection,
    generation: &str,
    approvals: &Approvals,
    web_approval: StoredWebApproval,
) -> HostResult<()> {
    let public_web = match web_approval {
        StoredWebApproval::Private
        | StoredWebApproval::Ingress
        | StoredWebApproval::DirectRoutes => web_approval
            .to_db()
            .expect("non-legacy approval has db representation"),
        StoredWebApproval::Legacy | StoredWebApproval::LegacyEnforceDirect => return Err(stale()),
    };
    orbit_extension::transaction(storage, async {
        let consumed = sql("DELETE FROM upcloud_previews WHERE node=(SELECT id FROM nodes WHERE name = ?1) AND nonce=?2 AND expires>unixepoch()
            AND EXISTS (SELECT 1 FROM upcloud_settings WHERE manage AND generation=?3)")
        .map_err(storage)?
        .bind(&s.node)
        .bind(&s.id)
        .bind(generation)
        .delete()
        .await
        .map_err(storage)?;
        if consumed != 1 {
            return Err(stale());
        }
        // The host's mode is about to change, and only the profiles from before that were checked for it.
        if db::firewall::retiring(&s.node).await.map_err(storage)? {
            return Err(Refusal::conflict(
                "upcloud.host",
                "Wait until the retirement of ufw on this Node has ended.",
            ));
        }
        let conflict = sql("SELECT 1 FROM upcloud_firewalls WHERE (node=(SELECT id FROM nodes WHERE name = ?1) AND uuid!=?2) OR (node IS NOT (SELECT id FROM nodes WHERE name = ?1) AND uuid=?2)")
            .map_err(storage)?
            .bind(&s.node)
            .bind(&s.profile.uuid)
            .select_one()
            .await
            .map_err(storage)?;
        if conflict.is_some() {
            return Err(Refusal::conflict("upcloud.bound", "Deselect the existing Node binding first."));
        }
        sql(
            "INSERT INTO upcloud_firewalls(node,uuid,selection,profile,approvals,public_web,status) VALUES ((SELECT id FROM nodes WHERE name = ?1),?2,?3,?4,?5,?6,'pending')
            ON CONFLICT(node) DO UPDATE SET selection=excluded.selection,profile=excluded.profile,approvals=excluded.approvals,public_web=excluded.public_web,status='pending',
            last_error=NULL,checked_at=NULL,submitted_at=NULL,staged_hub=NULL,staged_at=NULL",
        )
        .map_err(storage)?
        .bind(&s.node)
        .bind(&s.profile.uuid)
        .bind(&s.id)
        .bind(json!(s.profile).to_string())
        .bind(json!(approvals).to_string())
        .bind(public_web)
        .statement()
        .await
        .map_err(storage)?;
        Ok(())
    })
    .await
}

pub(super) async fn selected(node: Option<&str>) -> laravel::Result<Vec<Selection>> {
    sql("SELECT (SELECT name FROM nodes WHERE id = node),selection,profile,approvals,public_web FROM upcloud_firewalls WHERE (?1 IS NULL OR node=(SELECT id FROM nodes WHERE name = ?1))
        AND EXISTS(SELECT 1 FROM upcloud_settings WHERE manage)")?
    .bind(node)
    .select()
    .await?
    .iter()
    .map(|r| {
        let web_approval = StoredWebApproval::from_db(r.try_get::<Option<i64>>(4)?)?;
        Ok(Selection {
            node: r.try_get(0)?,
            id: r.try_get(1)?,
            profile: serde_json::from_str(&r.try_get::<String>(2)?).map_err(|_| laravel::Error::msg("invalid UpCloud profile"))?,
            approvals: Some(serde_json::from_str(&r.try_get::<String>(3)?).map_err(|_| laravel::Error::msg("invalid UpCloud approvals"))?),
            web_context: WebContext::Stored(web_approval),
        })
    })
    .collect()
}

/// Has the profile of `node` follow the host, where Orbit's own table decides now. It is a selection of its own from then on, so a
/// check that began with the former mode writes nothing more.
pub(super) async fn enforce(node: &str) -> HostResult<()> {
    let row = sql(
        "SELECT profile FROM upcloud_firewalls WHERE node=(SELECT id FROM nodes WHERE name = ?1)",
    )
    .map_err(storage)?
    .bind(node)
    .scalar::<String>()
    .await
    .map_err(storage)?;
    let Some(profile) = row else {
        return Ok(());
    };
    let profile: Profile = serde_json::from_str(&profile)
        .map_err(|_| storage(laravel::Error::msg("invalid UpCloud profile")))?;
    sql(
        "UPDATE upcloud_firewalls SET selection=?2,profile=?3,status='pending',last_error=NULL
        WHERE node=(SELECT id FROM nodes WHERE name = ?1)",
    )
    .map_err(storage)?
    .bind(node)
    .bind(Uuid::new_v4().to_string())
    .bind(json!(profile.enforced()).to_string())
    .update()
    .await
    .map_err(storage)?;
    Ok(())
}

pub(super) async fn persist_web_approval(
    s: &Selection,
    approval: StoredWebApproval,
) -> HostResult<()> {
    let clear_web = approval == StoredWebApproval::Private && s.profile.has_web();
    if s.web_context == WebContext::Stored(approval) && !clear_web {
        return Ok(());
    }
    let flag = approval.to_db().ok_or_else(stale)?;
    if clear_web {
        let profile = s.profile.without_web();
        sql("UPDATE upcloud_firewalls SET public_web=?2, profile=?3 WHERE selection=?1")
            .map_err(storage)?
            .bind(&s.id)
            .bind(flag)
            .bind(json!(profile).to_string())
            .statement()
            .await
            .map_err(storage)?;
    } else {
        sql(
            "UPDATE upcloud_firewalls SET public_web=?2 WHERE selection=?1 AND public_web IS NOT ?2",
        )
        .map_err(storage)?
        .bind(&s.id)
        .bind(flag)
        .statement()
        .await
        .map_err(storage)?;
    }
    Ok(())
}

pub(super) async fn guard(s: &Selection, generation: &str) -> HostResult<()> {
    if sql("SELECT 1 FROM upcloud_firewalls f, upcloud_settings c, extension_switches e
        WHERE f.node=(SELECT id FROM nodes WHERE name = ?1) AND f.uuid=?2 AND f.selection=?3 AND c.manage AND c.generation=?4 AND e.slug=?5")
    .map_err(storage)?
    .bind(&s.node)
    .bind(&s.profile.uuid)
    .bind(&s.id)
    .bind(generation)
    .bind(SLUG)
    .select_one()
    .await
    .map_err(storage)?
    .is_none()
    {
        return Err(paused());
    }
    Ok(())
}

pub(super) async fn snapshot(s: &Selection, before: &Policy, after: &Policy) -> HostResult<i64> {
    let pair = json!([before, after]);
    if let Some(row) = sql("SELECT id,snapshot,outcome FROM upcloud_changes WHERE node=(SELECT id FROM nodes WHERE name = ?1) AND uuid=?2 ORDER BY id DESC LIMIT 1")
        .map_err(storage)?.bind(&s.node).bind(&s.profile.uuid).select_one().await.map_err(storage)?
        && row.try_get::<String>(2).map_err(storage)?.starts_with("upcloud.")
        && row.try_get::<Encrypted<Value>>(1).map_err(storage)?.into_inner() == pair
    {
        let id = row.try_get::<i64>(0).map_err(storage)?;
        sql("UPDATE upcloud_changes SET attempts=attempts+1,recorded_at=unixepoch(),outcome='uncertain' WHERE id=?1")
            .map_err(storage)?.bind(id).statement().await.map_err(storage)?;
        return Ok(id);
    }
    let snapshot = FillValue::<Encrypted<Value>>::fill(pair)
        .await
        .map_err(storage)?;
    sql(
        "INSERT INTO upcloud_changes(node,uuid,recorded_at,snapshot,outcome)
        VALUES((SELECT id FROM nodes WHERE name = ?1),?2,unixepoch(),?3,'uncertain') RETURNING id",
    )
    .map_err(storage)?
    .bind(&s.node)
    .bind(&s.profile.uuid)
    .bind(snapshot)
    .scalar::<i64>()
    .await
    .map_err(storage)?
    .ok_or_else(|| {
        Refusal::new(
            500,
            "upcloud.storage",
            "Could not save the previous policy.",
        )
    })
}

pub(super) async fn outcome(id: i64, result: &str) -> HostResult<()> {
    sql("UPDATE upcloud_changes SET outcome=?2 WHERE id=?1")
        .map_err(storage)?
        .bind(id)
        .bind(result)
        .statement()
        .await
        .map_err(storage)?;
    Ok(())
}

pub(super) async fn status(s: &Selection, status: &str, error: Option<&str>) -> HostResult<()> {
    sql("UPDATE upcloud_firewalls SET status=?2,last_error=?3,checked_at=unixepoch(),
        submitted_at=CASE WHEN ?2='submitted' THEN unixepoch() ELSE submitted_at END WHERE selection=?1")
    .map_err(storage)?
    .bind(&s.id)
    .bind(status)
    .bind(error)
    .statement()
    .await
    .map_err(storage)?;
    Ok(())
}

pub(super) async fn pending_allows(s: &Selection, ids: &[i64]) -> HostResult<()> {
    sql("UPDATE upcloud_firewalls SET pending=?2 WHERE selection=?1 AND pending!=?2")
        .map_err(storage)?
        .bind(&s.id)
        .bind(json!(ids).to_string())
        .statement()
        .await
        .map_err(storage)?;
    Ok(())
}

pub(super) async fn stage(s: &Selection, next: std::net::SocketAddr) -> HostResult<()> {
    sql(
        "UPDATE upcloud_firewalls SET staged_hub=?2, staged_at=unixepoch()
        WHERE selection=?1 AND (staged_hub IS NOT ?2 OR staged_at<=unixepoch()-900)",
    )
    .map_err(storage)?
    .bind(&s.id)
    .bind(next.to_string())
    .statement()
    .await
    .map_err(storage)?;
    Ok(())
}

pub(super) async fn staged(s: &Selection) -> HostResult<Option<std::net::SocketAddr>> {
    sql("SELECT staged_hub FROM upcloud_firewalls WHERE selection=?1 AND staged_at>unixepoch()-900")
        .map_err(storage)?
        .bind(&s.id)
        .scalar::<String>()
        .await
        .map_err(storage)?
        .map(|raw| raw.parse().map_err(|_| crate::policy::vpn_error()))
        .transpose()
}

pub(super) async fn ready(s: &Selection, next: std::net::SocketAddr) -> HostResult<bool> {
    Ok(sql(
        "SELECT 1 FROM upcloud_firewalls WHERE selection=?1 AND staged_hub=?2
        AND status='configuration_matches' AND staged_at>unixepoch()-900
        AND max(staged_at,coalesce(submitted_at,0))<=unixepoch()-120",
    )
    .map_err(storage)?
    .bind(&s.id)
    .bind(next.to_string())
    .select_one()
    .await
    .map_err(storage)?
    .is_some())
}
