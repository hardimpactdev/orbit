use std::net::Ipv4Addr;

use laravel::{
    crypt::Encrypted,
    db::{Connection, Row},
    model::FillValue,
};
use orbit_extension::{HostResult, Refusal, Secret};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub(super) struct Stack {
    /// The node it was placed on. A first deployment that did not finish leaves the record, and nothing that keeps the
    /// node, so the node can be gone: only this identity tells whether a peer is the one that was chosen.
    pub node_id: String,
    /// What the node is called now, or its identity once it is gone, which is no node's name.
    pub node: String,
    pub domain: String,
    pub deployment: String,
    pub route_id: Option<i64>,
    pub readiness: Readiness,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum ExporterMode {
    Host,
    Docker,
    External,
}

#[derive(Clone)]
pub(super) struct Exporters {
    pub node: String,
    pub deployment: String,
    pub address: Ipv4Addr,
    pub enabled: bool,
    pub mode: ExporterMode,
    pub port: u16,
    /// While host mode is enabled, whether Docker answered on the node. Otherwise, whether Orbit gave the node's exporter unit an
    /// order that is still to be undone ([`Self::native`]).
    pub docker_available: bool,
    /// The port of Caddy's metrics listener. In a mode other than host, one is only on record while the exporter of a host
    /// enrollment that had succeeded is still to be removed ([`Self::gives_back`]).
    pub caddy_metrics_port: Option<u16>,
    /// Whether cAdvisor runs as a unit of the node, or may still do so. Only a node with Instances and without Docker has one.
    pub cadvisor_unit: bool,
}

impl Exporters {
    /// Whether the node has a native exporter of Orbit, or may still have one.
    pub(super) fn native(&self) -> bool {
        self.mode == ExporterMode::Host || self.docker_available
    }

    /// Whether that exporter's unit runs on as it did before Orbit took it over: the host enrollment that did so never
    /// succeeded. After one that had, the unit is Orbit's to stop.
    pub(super) fn gives_back(&self) -> bool {
        let enrolled = self.mode == ExporterMode::Host && self.enabled;
        !enrolled && self.docker_available && self.caddy_metrics_port.is_none()
    }
}

fn exporter_row(row: &Row) -> HostResult<Exporters> {
    Ok(Exporters {
        node: row.try_get(0).map_err(|_| storage_error())?,
        deployment: row.try_get(1).map_err(|_| storage_error())?,
        address: row
            .try_get::<String>(2)
            .map_err(|_| storage_error())?
            .parse()
            .map_err(|_| storage_error())?,
        enabled: row.try_get(3).map_err(|_| storage_error())?,
        mode: match row
            .try_get::<String>(4)
            .map_err(|_| storage_error())?
            .as_str()
        {
            "host" => ExporterMode::Host,
            "docker" => ExporterMode::Docker,
            "external" => ExporterMode::External,
            _ => return Err(storage_error()),
        },
        port: row
            .try_get::<i64>(5)
            .map_err(|_| storage_error())?
            .try_into()
            .map_err(|_| storage_error())?,
        docker_available: row.try_get(6).map_err(|_| storage_error())?,
        caddy_metrics_port: row
            .try_get::<Option<i64>>(7)
            .map_err(|_| storage_error())?
            .map(u16::try_from)
            .transpose()
            .map_err(|_| storage_error())?,
        cadvisor_unit: row.try_get(8).map_err(|_| storage_error())?,
    })
}

pub(super) async fn exporters(db: &Connection) -> HostResult<Vec<Exporters>> {
    db.query("SELECT (SELECT name FROM nodes WHERE id = node), deployment, address, enabled, mode, port, docker_available, caddy_metrics_port, cadvisor_unit FROM metrics_exporters ORDER BY (SELECT name FROM nodes WHERE id = node)")
        .select()
        .await
        .map_err(|_| storage_error())?
        .iter()
        .map(exporter_row)
        .collect()
}

pub(super) async fn node_exporters(db: &Connection, node: &str) -> HostResult<Option<Exporters>> {
    db.query("SELECT (SELECT name FROM nodes WHERE id = node), deployment, address, enabled, mode, port, docker_available, caddy_metrics_port, cadvisor_unit FROM metrics_exporters WHERE node = (SELECT id FROM nodes WHERE name = ?1)")
        .bind(node)
        .select_one()
        .await
        .map_err(|_| storage_error())?
        .as_ref()
        .map(exporter_row)
        .transpose()
}

pub(super) async fn select_exporters(db: &Connection, selected: &Exporters) -> HostResult<()> {
    db.query(
        "INSERT INTO metrics_exporters
            (node, deployment, address, enabled, mode, port, docker_available, caddy_metrics_port, cadvisor_unit)
         VALUES ((SELECT id FROM nodes WHERE name = ?1), ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
         ON CONFLICT (node) DO UPDATE SET address = excluded.address, enabled = excluded.enabled,
             mode = excluded.mode, port = excluded.port, docker_available = excluded.docker_available,
             caddy_metrics_port = excluded.caddy_metrics_port, cadvisor_unit = excluded.cadvisor_unit",
    )
    .bind(&selected.node)
    .bind(&selected.deployment)
    .bind(selected.address.to_string())
    .bind(selected.enabled)
    .bind(match selected.mode {
        ExporterMode::Host => "host",
        ExporterMode::Docker => "docker",
        ExporterMode::External => "external",
    })
    .bind(i64::from(selected.port))
    .bind(selected.docker_available)
    .bind(selected.caddy_metrics_port.map(i64::from))
    .bind(selected.cadvisor_unit)
    .statement()
    .await
    .map_err(|_| storage_error())?;
    Ok(())
}

pub(super) async fn reject_exporters(db: &Connection, node: &str) -> HostResult<()> {
    // A host enrollment that had succeeded leaves no order to undo: its unit stops, also when only a repeat gets to it.
    db.query("UPDATE metrics_exporters SET enabled = 0, docker_available = CASE WHEN mode = 'host' AND enabled = 1 THEN 0 ELSE docker_available END WHERE node = (SELECT id FROM nodes WHERE name = ?1)")
        .bind(node)
        .statement()
        .await
        .map_err(|_| storage_error())?;
    Ok(())
}

pub(super) async fn clear_exporter_runtime(db: &Connection, node: &str) -> HostResult<()> {
    db.query(
        "UPDATE metrics_exporters SET docker_available = 0, caddy_metrics_port = NULL, cadvisor_unit = 0 WHERE node = (SELECT id FROM nodes WHERE name = ?1)",
    )
        .bind(node)
        .statement()
        .await
        .map_err(|_| storage_error())?;
    Ok(())
}

/// The addresses at which Prometheus keeps the Instances of a node as a whole.
pub(super) async fn whole_instances(db: &Connection) -> HostResult<Vec<Ipv4Addr>> {
    db.query("SELECT whole_instances FROM metrics_exporters WHERE whole_instances IS NOT NULL")
        .select()
        .await
        .map_err(|_| storage_error())?
        .iter()
        .map(|row| {
            let address: String = row.try_get(0).map_err(|_| storage_error())?;
            address.parse().map_err(|_| storage_error())
        })
        .collect()
}

/// Whether Prometheus keeps the Instances of the node of `placement` as a whole at its address.
pub(super) async fn has_whole_instances(
    db: &Connection,
    placement: &Exporters,
) -> HostResult<bool> {
    let row = db
        .query("SELECT 1 FROM metrics_exporters WHERE node = (SELECT id FROM nodes WHERE name = ?1) AND whole_instances = ?2")
        .bind(&placement.node)
        .bind(placement.address.to_string())
        .select_one()
        .await
        .map_err(|_| storage_error())?;
    Ok(row.is_some())
}

/// Records whether the node of `placement` runs cAdvisor as a unit.
pub(super) async fn record_cadvisor_unit(db: &Connection, placement: &Exporters) -> HostResult<()> {
    db.query("UPDATE metrics_exporters SET cadvisor_unit = ?2 WHERE node = (SELECT id FROM nodes WHERE name = ?1)")
        .bind(&placement.node)
        .bind(placement.cadvisor_unit)
        .statement()
        .await
        .map_err(|_| storage_error())?;
    Ok(())
}

/// Records that Prometheus does so. It stays with the node, also while its exporter is disabled.
pub(super) async fn take_whole_instances(db: &Connection, placement: &Exporters) -> HostResult<()> {
    db.query("UPDATE metrics_exporters SET whole_instances = ?2 WHERE node = (SELECT id FROM nodes WHERE name = ?1)")
        .bind(&placement.node)
        .bind(placement.address.to_string())
        .statement()
        .await
        .map_err(|_| storage_error())?;
    Ok(())
}

pub(super) struct Credentials {
    pub username: Secret,
    pub password: Secret,
}

pub(super) async fn stack(db: &Connection) -> HostResult<Option<Stack>> {
    db.query("SELECT COALESCE((SELECT name FROM nodes WHERE id = node), node), domain, deployment, route_id, readiness, node FROM metrics_stack")
        .select_one()
        .await
        .map_err(|_| storage_error())?
        .map(|row| {
            Ok(Stack {
                node: row.try_get(0).map_err(|_| storage_error())?,
                domain: row.try_get(1).map_err(|_| storage_error())?,
                deployment: row.try_get(2).map_err(|_| storage_error())?,
                route_id: row.try_get(3).map_err(|_| storage_error())?,
                readiness: match row
                    .try_get::<String>(4)
                    .map_err(|_| storage_error())?
                    .as_str()
                {
                    "replace_grafana" => Readiness::ReplaceGrafana,
                    "initializing" => Readiness::Initializing,
                    "ready" => Readiness::Ready,
                    _ => return Err(storage_error()),
                },
                node_id: row.try_get(5).map_err(|_| storage_error())?,
            })
        })
        .transpose()
}

pub(super) async fn place(db: &Connection, stack: &Stack) -> HostResult<()> {
    db.query("INSERT INTO metrics_stack (id, node, domain, deployment, readiness) VALUES (1, ?1, ?2, ?3, 'initializing')")
        .bind(&stack.node_id)
        .bind(&stack.domain)
        .bind(&stack.deployment)
        .statement()
        .await
        .map_err(|_| storage_error())?;
    Ok(())
}

pub(super) async fn record_route(db: &Connection, id: i64) -> HostResult<()> {
    db.query("UPDATE metrics_stack SET route_id = ?1 WHERE id = 1")
        .bind(id)
        .statement()
        .await
        .map_err(|_| storage_error())?;
    Ok(())
}

pub(super) async fn remove_stack(db: &Connection) -> HostResult<()> {
    db.query("DELETE FROM metrics_stack WHERE id = 1")
        .statement()
        .await
        .map_err(|_| storage_error())?;
    Ok(())
}

pub(super) async fn credentials(db: &Connection) -> HostResult<Option<Credentials>> {
    db.query("SELECT username, password FROM metrics_credentials WHERE id = 1")
        .select_one()
        .await
        .map_err(|_| storage_error())?
        .map(|row| {
            Ok(Credentials {
                username: secret(&row, 0)?,
                password: secret(&row, 1)?,
            })
        })
        .transpose()
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Readiness {
    ReplaceGrafana,
    Initializing,
    Ready,
}

pub(super) async fn set_readiness(db: &Connection, readiness: Readiness) -> HostResult<()> {
    db.query("UPDATE metrics_stack SET readiness = ?1 WHERE id = 1")
        .bind(match readiness {
            Readiness::ReplaceGrafana => "replace_grafana",
            Readiness::Initializing => "initializing",
            Readiness::Ready => "ready",
        })
        .statement()
        .await
        .map_err(|_| storage_error())?;
    Ok(())
}

pub(super) async fn pending_password(db: &Connection) -> HostResult<Option<Secret>> {
    db.query("SELECT password FROM metrics_pending_password WHERE id = 1")
        .select_one()
        .await
        .map_err(|_| storage_error())?
        .map(|row| secret(&row, 0))
        .transpose()
}

pub(super) async fn stage_password(db: &Connection) -> HostResult<Secret> {
    let password = Uuid::new_v4().simple().to_string();
    let encrypted = FillValue::<Encrypted<String>>::fill(password.clone())
        .await
        .map_err(|_| storage_error())?;
    db.query("INSERT INTO metrics_pending_password (id, password) VALUES (1, ?1)")
        .bind(encrypted)
        .statement()
        .await
        .map_err(|_| storage_error())?;
    Ok(Secret::new(password))
}

pub(super) async fn promote_password(db: &Connection, username: &Secret) -> HostResult<()> {
    let username = FillValue::<Encrypted<String>>::fill(username.expose().to_owned())
        .await
        .map_err(|_| storage_error())?;
    orbit_extension::transaction(|_| storage_error(), async {
        db.query(
            "INSERT INTO metrics_credentials (id, username, password)
                 SELECT id, ?1, password FROM metrics_pending_password WHERE id = 1
                 ON CONFLICT (id) DO UPDATE SET password = excluded.password",
        )
        .bind(username)
        .statement()
        .await
        .map_err(|_| storage_error())?;
        db.query("DELETE FROM metrics_pending_password WHERE id = 1")
            .statement()
            .await
            .map_err(|_| storage_error())?;
        Ok(())
    })
    .await
}

fn secret(row: &laravel::db::Row, index: usize) -> HostResult<Secret> {
    row.try_get::<Encrypted<String>>(index)
        .map(|value| Secret::new(value.into_inner()))
        .map_err(|_| storage_error())
}

fn storage_error() -> Refusal {
    Refusal::new(
        500,
        "metrics.storage_failed",
        "The Hub could not read or write Metrics state.",
    )
}
