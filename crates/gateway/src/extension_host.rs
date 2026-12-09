//! Adapts the Gateway's typed services for extensions.

use std::{sync::Arc, time::Duration};

use futures::future::BoxFuture;
use laravel::{
    crypt::Encrypted,
    db::{Connection, Row},
};
use orbit_extension::{
    ConnEnvironmentAccess, DatabaseConnection, DatabaseCredential, DatabaseCredentialKind,
    DatabaseCredentialTarget, DockerProcess, GitHubContentsAccess, GitHubQueueAccess, GitHubRunner,
    Host, HostLock, HostResult, InstanceFacts, MetricsRead, NodeFacts, OperationFacts,
    OperationStatus, PrivateRouteTls, ProcessFacts, ProjectFacts, Refusal, RestrictedClone,
    RouteCreate, RouteFacts, Secret, StartProcess, WebMetrics, live::PendingEvent,
};
use orbit_proto::instance_check::{Check, Checked, Commit};
use uuid::Uuid;

use crate::{
    AppState, api,
    db::{self, databases, instances, processes, projects, routes},
    locks::{self, Key, ResourceKind},
    realtime,
};

pub(crate) struct GatewayHost {
    state: Arc<AppState>,
}

impl GatewayHost {
    pub(crate) fn new(state: Arc<AppState>) -> Self {
        Self { state }
    }
}

fn db_error(error: laravel::Error) -> Refusal {
    api::ApiError::from(error).into()
}

fn github_runner_error(error: crate::github::GitHubError) -> Refusal {
    use crate::github::GitHubError;
    match error {
        GitHubError::Invalid("runner repository visibility") => Refusal::conflict(
            "github.private_repository_required",
            "Use a private GitHub repository for a managed runner.",
        ),
        GitHubError::Missing | GitHubError::NotInstalled => Refusal::conflict(
            "github.runner_access_required",
            "Install the Gateway's GitHub App on the repository with Administration write access.",
        ),
        _ => Refusal::new(
            502,
            "github.unavailable",
            "GitHub runner administration is unavailable.",
        ),
    }
}

fn credential(row: &Row, kind: DatabaseCredentialKind) -> HostResult<Option<DatabaseCredential>> {
    let password: Encrypted<String> = row.try_get(7).map_err(db_error)?;
    let password = password.into_inner();
    if password.is_empty() {
        return Ok(None);
    }
    let port = u16::try_from(row.try_get::<i64>(4).map_err(db_error)?)
        .map_err(|_| Refusal::new(500, "internal", "The database server port is invalid."))?;
    Ok(Some(DatabaseCredential {
        connection_id: row.try_get(0).map_err(db_error)?,
        slug: row.try_get(1).map_err(db_error)?,
        kind,
        driver: row.try_get(2).map_err(db_error)?,
        host: row.try_get(3).map_err(db_error)?,
        port,
        database: row.try_get(5).map_err(db_error)?,
        username: row.try_get(6).map_err(db_error)?,
        password: Secret::new(password),
    }))
}

fn operation_facts(op: db::Operation) -> OperationFacts {
    OperationFacts {
        id: op.id,
        kind: op.kind,
        node: op.node,
        status: match op.status {
            db::Status::Queued | db::Status::Running => OperationStatus::Running,
            db::Status::Succeeded => OperationStatus::Succeeded,
            db::Status::Failed | db::Status::Cancelled => OperationStatus::Failed,
        },
        error: op.error,
    }
}

fn project_facts(project: projects::Project) -> ProjectFacts {
    let github_repository = crate::github::token::project_repository(&project)
        .map(|repository| format!("{}/{}", repository.owner, repository.name));
    ProjectFacts {
        github_repository,
        id: project.id,
        slug: project.slug,
        name: project.name,
        repository_url: project.repository_url,
        default_branch: project.default_branch,
    }
}

fn operation_refusal(error: orbit_proto::ActionError) -> Refusal {
    let code = match error.code() {
        orbit_proto::rpc::CANCELLED => orbit_proto::rpc::CANCELLED,
        "instance.check_candidate_unavailable" => "instance.check_candidate_unavailable",
        _ => "instance.check_failed",
    };
    Refusal::conflict(code, orbit_redact::redact_credentials(error.message()))
}

async fn extension_job(job: BoxFuture<'static, HostResult<()>>) -> crate::operations::JobResult {
    job.await
        .map(|()| serde_json::Value::Null)
        .map_err(|error| {
            crate::operations::JobError::from_parts(error.message, Some(error.code.into()), None)
        })
}

fn outside_transaction() -> HostResult<()> {
    if locks::in_transaction() {
        return Err(Refusal::new(
            500,
            "extension.transaction_open",
            "This Host call requires the SQLite transaction to finish first.",
        ));
    }
    Ok(())
}

impl Host for GatewayHost {
    fn database(&self) -> HostResult<Connection> {
        laravel::db::default_connection().map_err(db_error)
    }

    fn github_queue_access(&self, project: i64) -> BoxFuture<'_, HostResult<GitHubQueueAccess>> {
        Box::pin(async move {
            outside_transaction()?;
            let repository = projects::get_project_by_id(project)
                .await
                .map_err(db_error)?
                .as_ref()
                .and_then(crate::github::token::project_repository)
                .ok_or_else(|| {
                    Refusal::conflict(
                        "source.github_app_required",
                        "The Project has no GitHub App repository.",
                    )
                })?;
            let api = self.state.github_api.as_ref();
            let (token, app_slug) = crate::github::token::merge_queue_token(api, &repository)
                .await
                .map_err(|error| {
                    Refusal::new(
                        502,
                        "github.unavailable",
                        format!("Could not get merge-queue access: {error}."),
                    )
                })?;
            Ok(GitHubQueueAccess {
                api: api.to_owned(),
                repository: token.repository,
                app_slug,
                token: Secret::new(token.token),
            })
        })
    }

    fn github_contents_access(
        &self,
        project: i64,
    ) -> BoxFuture<'_, HostResult<GitHubContentsAccess>> {
        Box::pin(async move {
            use crate::github::{Access, token};
            outside_transaction()?;
            let repository = projects::get_project_by_id(project)
                .await
                .map_err(db_error)?
                .as_ref()
                .and_then(token::project_repository)
                .ok_or_else(|| {
                    Refusal::conflict(
                        "source.github_app_required",
                        "The Project has no GitHub App repository.",
                    )
                })?;
            let api = self.state.github_api.as_ref();
            let token = token::cached_repository_token(api, &repository, Access::Contents)
                .await
                .map_err(|error| {
                    Refusal::new(
                        502,
                        "github.unavailable",
                        format!("Could not get repository read access: {error}."),
                    )
                })?;
            Ok(GitHubContentsAccess {
                api: api.to_owned(),
                repository: token.repository,
                token: Secret::new(token.token),
            })
        })
    }

    fn nats(&self) -> HostResult<async_nats::Client> {
        outside_transaction()?;
        Ok(self.state.nats.clone())
    }

    fn github_runner_registration<'a>(
        &'a self,
        repository: &'a str,
    ) -> BoxFuture<'a, HostResult<Secret>> {
        Box::pin(async move {
            outside_transaction()?;
            let repository =
                crate::github::Repository::parse(repository).map_err(github_runner_error)?;
            crate::github::runners::registration(&self.state.github_api, &repository)
                .await
                .map_err(github_runner_error)
        })
    }

    fn github_runner<'a>(
        &'a self,
        repository: &'a str,
        name: &'a str,
    ) -> BoxFuture<'a, HostResult<Option<GitHubRunner>>> {
        Box::pin(async move {
            outside_transaction()?;
            let repository =
                crate::github::Repository::parse(repository).map_err(github_runner_error)?;
            crate::github::runners::find(&self.state.github_api, &repository, name)
                .await
                .map_err(github_runner_error)
        })
    }

    fn github_runner_remove<'a>(
        &'a self,
        repository: &'a str,
        id: i64,
    ) -> BoxFuture<'a, HostResult<()>> {
        Box::pin(async move {
            outside_transaction()?;
            let repository =
                crate::github::Repository::parse(repository).map_err(github_runner_error)?;
            crate::github::runners::remove(&self.state.github_api, &repository, id)
                .await
                .map_err(github_runner_error)
        })
    }

    fn node_http_address(&self) -> Option<std::net::SocketAddr> {
        self.state.node_http_address
    }

    fn wireguard_caller(
        &self,
        address: std::net::IpAddr,
    ) -> BoxFuture<'_, HostResult<Option<orbit_extension::Caller>>> {
        Box::pin(async move {
            Ok(crate::access::wireguard_caller(address)
                .await
                .map_err(db_error)?
                .as_ref()
                .map(orbit_extension::Caller::from))
        })
    }

    fn gateway_access<'a>(
        &'a self,
        caller: &'a orbit_extension::Caller,
    ) -> BoxFuture<'a, HostResult<bool>> {
        Box::pin(async move {
            match caller.node() {
                Some(node) => crate::access::has_gateway_authority(&self.state, node)
                    .await
                    .map_err(db_error),
                None => Ok(false),
            }
        })
    }

    fn private_route_tls<'a>(
        &'a self,
        node: &'a str,
    ) -> BoxFuture<'a, HostResult<PrivateRouteTls>> {
        Box::pin(async move {
            let unavailable = || {
                Refusal::conflict(
                    "route.private_tls_unavailable",
                    "The private Route has no trusted HTTPS listener.",
                )
            };
            let cluster = db::clusters::for_member(node).await.map_err(db_error)?;
            let target = cluster
                .as_ref()
                .and_then(db::clusters::Cluster::active_router)
                .unwrap_or(node);
            let target = db::get_node(target)
                .await
                .map_err(db_error)?
                .ok_or_else(unavailable)?;
            let address = target
                .wireguard_ip
                .as_deref()
                .and_then(|ip| crate::access::WireGuardNetwork::configured().address(ip))
                .ok_or_else(unavailable)?;
            let destination = (address, target.settings.caddy_https_port.unwrap_or(443)).into();
            let source = self.state.node_http_address.ok_or_else(unavailable)?.ip();
            #[cfg(test)]
            let (destination, source) = self
                .state
                .test_private_route_destination
                .get()
                .map_or((destination, source), |address| (*address, address.ip()));
            let certificate = db::pki::root_certificate()
                .await
                .map_err(db_error)?
                .ok_or_else(unavailable)?;
            Ok(PrivateRouteTls {
                destination,
                source,
                certificate,
            })
        })
    }

    fn refresh_routes<'a>(&'a self, node: &'a str) -> BoxFuture<'a, HostResult<()>> {
        Box::pin(async move {
            outside_transaction()?;
            api::routes::converge(&self.state, node, &[], None)
                .await
                .map(|_| ())
                .map_err(|_| {
                    Refusal::conflict(
                        "route.converge_failed",
                        "The node could not refresh its Routes.",
                    )
                })
        })
    }

    fn subject_prefix(&self) -> &str {
        &self.state.subject_prefix
    }

    fn name_prefix(&self) -> &str {
        &self.state.name_prefix
    }

    fn domain_suffix(&self) -> &str {
        &self.state.domain_suffix
    }

    fn node<'a>(&'a self, name: &'a str) -> BoxFuture<'a, HostResult<Option<NodeFacts>>> {
        Box::pin(async move {
            Ok(db::get_node(name)
                .await
                .map_err(db_error)?
                .map(|node| NodeFacts {
                    online: self.state.presence.is_online(&node.name),
                    private_address: api::private_address(&node).ok(),
                    wireguard_peer: node.wireguard_ip.is_some(),
                    wireguard_address: node.wireguard_ip.as_deref().and_then(|ip| ip.parse().ok()),
                    serves_routes: api::routes::serves_routes(&node),
                    name: node.name,
                    platform: node.platform,
                    roles: node
                        .roles
                        .into_iter()
                        .filter(|r| r.status == "active")
                        .map(|r| r.role)
                        .collect(),
                }))
        })
    }

    fn conn_environment_access<'a>(
        &'a self,
        environment: &'a str,
        consumer: Option<&'a str>,
    ) -> BoxFuture<'a, HostResult<ConnEnvironmentAccess>> {
        Box::pin(async move {
            let Some(environment) = db::conn::by_environment(environment)
                .await
                .map_err(db_error)?
            else {
                return Ok(ConnEnvironmentAccess::Missing);
            };
            if let Some(consumer) = consumer
                && !crate::access::allows(consumer, &environment.node)
                    .await
                    .map_err(db_error)?
            {
                return Ok(ConnEnvironmentAccess::Denied);
            }
            Ok(ConnEnvironmentAccess::Allowed)
        })
    }

    fn database_connection<'a>(
        &'a self,
        slug: &'a str,
    ) -> BoxFuture<'a, HostResult<Option<DatabaseConnection>>> {
        Box::pin(async move {
            let Some(database) = databases::get_database(slug).await.map_err(db_error)? else {
                return Ok(None);
            };
            let server = databases::get_server_by_id(database.server_id)
                .await
                .map_err(db_error)?
                .ok_or_else(|| {
                    Refusal::new(
                        500,
                        "internal",
                        "The database connection's server is missing.",
                    )
                })?;
            let port = u16::try_from(server.port).map_err(|_| {
                Refusal::new(500, "internal", "The database server port is invalid.")
            })?;
            Ok(Some(DatabaseConnection {
                slug: database.slug,
                driver: database.driver,
                status: database.status,
                database: database.database,
                node: server.node,
                host: server.address,
                port,
                username: database.username,
                password: Secret::new(database.password.into_inner()),
            }))
        })
    }

    fn project<'a>(&'a self, slug: &'a str) -> BoxFuture<'a, HostResult<Option<ProjectFacts>>> {
        Box::pin(async move {
            Ok(projects::get_project(slug)
                .await
                .map_err(db_error)?
                .map(project_facts))
        })
    }

    fn project_by_id(&self, id: i64) -> BoxFuture<'_, HostResult<Option<ProjectFacts>>> {
        Box::pin(async move {
            Ok(projects::get_project_by_id(id)
                .await
                .map_err(db_error)?
                .map(project_facts))
        })
    }

    fn database_credentials(&self) -> BoxFuture<'_, HostResult<Vec<DatabaseCredential>>> {
        Box::pin(async {
            let rows = db::sql(
                "WITH sql_connections AS (
                    SELECT c.id, c.slug, c.driver, s.address, s.port, c.database, c.username, c.password
                    FROM database_connections c JOIN database_servers s ON s.id = c.server_id
                    WHERE c.status = 'active' AND c.driver IN ('pgsql', 'mysql')
                      AND s.address <> '' AND c.database <> ''
                )
                SELECT id, slug, driver, address, port, database, username, password, 0
                FROM sql_connections WHERE username <> ''
                UNION ALL
                SELECT c.id, c.slug, c.driver, c.address, c.port, c.database, u.username, u.password, 1
                FROM sql_connections c JOIN database_users u ON u.connection_id = c.id
                WHERE u.username <> '' AND u.username <> c.username
                ORDER BY 1, 9, 7",
            )
            .map_err(db_error)?
            .select()
            .await
            .map_err(db_error)?;
            let mut credentials = Vec::with_capacity(rows.len());
            for row in rows {
                let kind = if row.try_get::<bool>(8).map_err(db_error)? {
                    DatabaseCredentialKind::User
                } else {
                    DatabaseCredentialKind::Owner
                };
                credentials.extend(credential(&row, kind)?);
            }
            Ok(credentials)
        })
    }

    fn database_credential<'a>(
        &'a self,
        target: &'a DatabaseCredentialTarget,
    ) -> BoxFuture<'a, HostResult<Option<DatabaseCredential>>> {
        Box::pin(async move {
            // A connection being removed still owns its credentials until deletion commits.
            let (query, kind) = match target {
                DatabaseCredentialTarget::Owner { connection_id } => (
                    db::sql(
                        "SELECT c.id, c.slug, c.driver, s.address, s.port, c.database, c.username, c.password
                         FROM database_connections c JOIN database_servers s ON s.id = c.server_id
                         WHERE c.id = ?1 AND c.status IN ('active', 'removing') AND c.driver IN ('pgsql', 'mysql')
                           AND s.address <> '' AND c.database <> '' AND c.username <> ''",
                    )
                    .map_err(db_error)?
                    .bind(*connection_id),
                    DatabaseCredentialKind::Owner,
                ),
                DatabaseCredentialTarget::User { connection_id, username } => (
                    db::sql(
                        "SELECT c.id, c.slug, c.driver, s.address, s.port, c.database, u.username, u.password
                         FROM database_users u JOIN database_connections c ON c.id = u.connection_id
                         JOIN database_servers s ON s.id = c.server_id
                         WHERE u.connection_id = ?1 AND u.username = ?2 AND c.driver IN ('pgsql', 'mysql')
                           AND s.address <> '' AND c.database <> '' AND u.username <> '' AND u.username <> c.username",
                    )
                    .map_err(db_error)?
                    .bind(*connection_id)
                    .bind(username),
                    DatabaseCredentialKind::User,
                ),
                _ => return Ok(None),
            };
            let row = query.select_one().await.map_err(db_error)?;
            match row {
                Some(row) => credential(&row, kind),
                None => Ok(None),
            }
        })
    }

    fn instance(&self, id: i64) -> BoxFuture<'_, HostResult<Option<InstanceFacts>>> {
        Box::pin(async move {
            let restricted = instances::restricted_guest(id).await.map_err(db_error)?;
            Ok(instances::get(id).await.map_err(db_error)?.map(|i| {
                let production = i.is_production();
                InstanceFacts {
                    id: i.id,
                    project_id: i.project_id,
                    node: i.node,
                    name: i.name,
                    branch: i.branch,
                    domain: i.domain,
                    production,
                    restricted,
                    status: i.status,
                    power: i.power,
                }
            }))
        })
    }

    fn instance_dependencies<'a>(
        &'a self,
        instance: &'a InstanceFacts,
    ) -> BoxFuture<'a, HostResult<orbit_proto::dependencies::Inventory>> {
        Box::pin(async move {
            outside_transaction()?;
            let request = orbit_proto::rpc::DependencyScan {
                instance_id: u64::try_from(instance.id)
                    .map_err(|_| Refusal::new(500, "internal", "Invalid Instance ID."))?,
                production: instance.production,
            };
            crate::operations::call(&self.state, &instance.node, &request)
                .await
                .map_err(|error| {
                    let (kind, detail) = error.split_once(": ").unwrap_or(("", ""));
                    let (status, code) = match kind {
                        "dependencies.lockfile_invalid" => (422, "dependencies.lockfile_invalid"),
                        "dependencies.inventory_too_large" => {
                            (422, "dependencies.inventory_too_large")
                        }
                        "instance.workspace_unavailable" => (409, "instance.workspace_unavailable"),
                        "dependencies.lockfile_unreadable" => {
                            (502, "dependencies.lockfile_unreadable")
                        }
                        _ => {
                            return Refusal::new(
                                502,
                                "dependencies.agent_unavailable",
                                "The owning node could not scan the Instance workspace.",
                            );
                        }
                    };
                    Refusal::new(status, code, detail.to_owned())
                })
        })
    }

    fn task_turn(
        &self,
        call: orbit_proto::rpc::TaskTurn,
    ) -> BoxFuture<'_, HostResult<orbit_extension::AcceptedTaskTurn>> {
        Box::pin(async move {
            outside_transaction()?;
            crate::conn_relay::turn(&self.state, &call).await
        })
    }

    fn instance_check(
        &self,
        id: i64,
        candidate_commit: Commit,
        command: Option<String>,
        merge_round: Option<orbit_proto::instance_check::MergeRound>,
    ) -> BoxFuture<'_, HostResult<Checked>> {
        Box::pin(async move {
            outside_transaction()?;
            let unavailable = || {
                Refusal::conflict(
                    "instance.check_unavailable",
                    "The check needs an active restricted Instance.",
                )
            };
            let (instance, project) = crate::operations::instances::load(id)
                .await
                .map_err(|_| unavailable())?;
            if instance.is_production()
                || instance.status != instances::status::ACTIVE
                || instance.power != instances::power::AWAKE
                || !instances::restricted_guest(id).await.map_err(db_error)?
            {
                return Err(unavailable());
            }
            crate::operations::require_online(&self.state, &instance.node)
                .await
                .map_err(operation_refusal)?;
            let check = Check {
                instance_id: u64::try_from(id).map_err(|_| unavailable())?,
                candidate_commit,
                application: crate::operations::instances::application(&instance, &project),
                command,
                merge_round,
            };
            let output = crate::operations::send_action(
                &self.state,
                &instance.node,
                orbit_proto::action::INSTANCE_CHECK,
                serde_json::json!(check),
            )
            .await
            .map_err(operation_refusal)?;
            serde_json::from_value(output).map_err(|_| {
                Refusal::new(
                    502,
                    "instance.check_reply_invalid",
                    "The node returned an invalid check result.",
                )
            })
        })
    }

    fn prepare_task_merge(
        &self,
        id: i64,
        round: orbit_proto::instance_check::MergeRound,
    ) -> BoxFuture<'_, HostResult<()>> {
        Box::pin(async move {
            outside_transaction()?;
            crate::task_publish::prepare_merge(&self.state, id, round).await
        })
    }

    fn task_metrics<'a>(
        &'a self,
        environment_id: &'a str,
        call: orbit_proto::rpc::TaskMetrics,
    ) -> BoxFuture<'a, HostResult<orbit_proto::rpc::TaskMetricsReply>> {
        Box::pin(async move {
            outside_transaction()?;
            crate::conn_relay::metrics(&self.state, environment_id, &call).await
        })
    }

    fn export_task_branch(&self, id: i64, commit: Commit) -> BoxFuture<'_, HostResult<Vec<u8>>> {
        Box::pin(async move {
            outside_transaction()?;
            crate::task_publish::export(&self.state, id, commit).await
        })
    }

    fn push_task_branch(
        &self,
        id: i64,
        commit: Commit,
        bundle: Vec<u8>,
    ) -> BoxFuture<'_, HostResult<()>> {
        Box::pin(async move {
            outside_transaction()?;
            crate::task_publish::push(&self.state, id, commit, bundle).await
        })
    }

    fn ready_task_pull_request(
        &self,
        id: i64,
        review: orbit_extension::ReviewedPullRequest,
    ) -> BoxFuture<'_, HostResult<orbit_extension::TaskPullRequest>> {
        Box::pin(async move {
            outside_transaction()?;
            crate::task_publish::ready(&self.state, id, review).await
        })
    }

    fn restricted_instance<'a>(
        &'a self,
        project: i64,
        name: &'a str,
    ) -> BoxFuture<'a, HostResult<Option<i64>>> {
        Box::pin(async move {
            let Some(instance) = instances::by_name(project, name).await.map_err(db_error)? else {
                return Ok(None);
            };
            let restricted = instances::restricted_guest(instance.id)
                .await
                .map_err(db_error)?;
            Ok(restricted.then_some(instance.id))
        })
    }

    fn instance_clone(
        &self,
        clone: RestrictedClone,
    ) -> BoxFuture<'_, HostResult<(i64, OperationFacts)>> {
        Box::pin(async move {
            outside_transaction()?;
            let (id, operation) = api::instances::clone_restricted(&self.state, clone).await?;
            Ok((id, operation_facts(operation)))
        })
    }

    fn instance_destroy(&self, id: i64) -> BoxFuture<'_, HostResult<Option<OperationFacts>>> {
        Box::pin(async move {
            outside_transaction()?;
            Ok(api::instances::destroy_instance(&self.state, id)
                .await?
                .map(operation_facts))
        })
    }

    fn process<'a>(
        &'a self,
        node: &'a str,
        name: &'a str,
    ) -> BoxFuture<'a, HostResult<Option<ProcessFacts>>> {
        Box::pin(async move {
            let owner = processes::Owner::Node(node.to_owned());
            Ok(processes::find_by_name(&owner, name)
                .await
                .map_err(db_error)?
                .map(|p| ProcessFacts {
                    id: p.id,
                    node: p.node,
                    name: p.name,
                    status: p.status,
                    runtime_status: p.runtime_status,
                }))
        })
    }

    fn process_create(&self, process: DockerProcess) -> BoxFuture<'_, HostResult<OperationFacts>> {
        Box::pin(async move {
            outside_transaction()?;
            Ok(operation_facts(
                api::processes::create_docker(&self.state, process).await?,
            ))
        })
    }

    fn docker_process_control(
        &self,
        id: i64,
        target: StartProcess,
    ) -> BoxFuture<'_, HostResult<OperationFacts>> {
        Box::pin(async move {
            outside_transaction()?;
            Ok(operation_facts(
                api::processes::control_docker(&self.state, id, target).await?,
            ))
        })
    }

    fn process_update_image(
        &self,
        id: i64,
        image: String,
    ) -> BoxFuture<'_, HostResult<OperationFacts>> {
        Box::pin(async move {
            outside_transaction()?;
            Ok(operation_facts(
                api::processes::update_docker_image(&self.state, id, image).await?,
            ))
        })
    }

    fn process_destroy(&self, id: i64) -> BoxFuture<'_, HostResult<OperationFacts>> {
        Box::pin(async move {
            outside_transaction()?;
            Ok(operation_facts(
                api::processes::destroy_operation(&self.state, &id.to_string(), None).await?,
            ))
        })
    }

    fn docker_process_state<'a>(
        &'a self,
        process: &'a ProcessFacts,
    ) -> BoxFuture<'a, HostResult<Option<String>>> {
        Box::pin(async move {
            outside_transaction()?;
            let call = orbit_proto::rpc::DockerProcessState {
                id: process.id.unsigned_abs(),
                name: process.name.clone(),
            };
            crate::operations::call(&self.state, &process.node, &call)
                .await
                .map_err(|_| {
                    Refusal::new(
                        503,
                        "process.runtime_unavailable",
                        "Docker state is unavailable.",
                    )
                })
        })
    }

    fn web_instances<'a>(&'a self, node: &'a str) -> BoxFuture<'a, HostResult<Vec<i64>>> {
        Box::pin(async move {
            let rows = db::sql("SELECT id FROM instances WHERE node = ?1 AND status = 'active'
                AND power = 'awake' AND (address IS NOT NULL OR release_live IS NOT NULL) ORDER BY id")
                .map_err(db_error)?.bind(node).select().await.map_err(db_error)?;
            rows.iter()
                .map(|row| row.try_get(0).map_err(db_error))
                .collect()
        })
    }

    fn node_metrics<'a>(
        &'a self,
        node: &'a str,
        read: MetricsRead,
    ) -> BoxFuture<'a, HostResult<orbit_extension::NodeMetrics>> {
        Box::pin(async move {
            outside_transaction()?;
            crate::node_metrics::read(&self.state, node, read).await
        })
    }

    fn web_metrics<'a>(
        &'a self,
        node: &'a str,
        source: WebMetrics,
    ) -> BoxFuture<'a, HostResult<String>> {
        Box::pin(async move {
            outside_transaction()?;
            crate::operations::call(&self.state, node, &source)
                .await
                .map_err(|_| {
                    Refusal::new(
                        503,
                        "metrics.scrape_unavailable",
                        "The web server metrics are unavailable.",
                    )
                })
        })
    }

    fn route<'a>(&'a self, domain: &'a str) -> BoxFuture<'a, HostResult<Option<RouteFacts>>> {
        Box::pin(async move {
            Ok(routes::by_domain(domain)
                .await
                .map_err(db_error)?
                .map(|r| RouteFacts {
                    id: r.id,
                    domain: r.domain,
                    node: r.node,
                    upstream: r.upstream,
                    publication: r.publication,
                    instance_id: r.instance_id,
                    restricted_proxy: r.restricted_proxy,
                    status: r.status,
                }))
        })
    }

    fn route_create(&self, route: RouteCreate) -> BoxFuture<'_, HostResult<(i64, OperationFacts)>> {
        Box::pin(async move {
            outside_transaction()?;
            let (id, operation) = api::routes::create_for_extension(&self.state, route).await?;
            Ok((id, operation_facts(operation)))
        })
    }

    fn route_destroy(&self, id: i64) -> BoxFuture<'_, HostResult<OperationFacts>> {
        Box::pin(async move {
            outside_transaction()?;
            Ok(operation_facts(
                api::routes::destroy_for_extension(&self.state, id).await?,
            ))
        })
    }

    fn operation(&self, id: Uuid) -> BoxFuture<'_, HostResult<Option<OperationFacts>>> {
        Box::pin(async move {
            Ok(db::get_operation(id)
                .await
                .map_err(db_error)?
                .map(operation_facts))
        })
    }

    fn start_operation(
        &self,
        kind: &'static str,
        lock: HostLock,
        job: BoxFuture<'static, HostResult<()>>,
    ) -> BoxFuture<'_, HostResult<axum::response::Response>> {
        Box::pin(async move {
            outside_transaction()?;
            let node = crate::access::gateway_node(&self.state)
                .await
                .map_err(db_error)?
                .ok_or_else(|| {
                    Refusal::conflict("gateway.not_adopted", "The Gateway has no serving node.")
                })?;
            let op = crate::operations::record(&node, kind, serde_json::json!({}))
                .await
                .map_err(db_error)?;
            crate::operations::run_local(op.clone(), extension_job(job), lock);
            Ok(api::accepted(op))
        })
    }

    fn start_internal_operation(
        &self,
        kind: &'static str,
        lock: HostLock,
        job: BoxFuture<'static, HostResult<()>>,
    ) -> BoxFuture<'_, HostResult<OperationFacts>> {
        Box::pin(async move {
            outside_transaction()?;
            let node = crate::access::gateway_node(&self.state)
                .await
                .map_err(db_error)?
                .ok_or_else(|| {
                    Refusal::conflict("gateway.not_adopted", "The Gateway has no serving node.")
                })?;
            let op = crate::operations::record(&node, kind, serde_json::json!({}))
                .await
                .map_err(db_error)?;
            crate::operations::run_internal(&self.state, op.clone(), extension_job(job), lock);
            Ok(operation_facts(op))
        })
    }

    fn cancel_operation(&self, id: Uuid) {
        self.state.operation_runs.request(id);
    }

    fn commit_project_operation<'a>(
        &'a self,
        kind: &'static str,
        project: i64,
        commit: BoxFuture<'a, HostResult<bool>>,
    ) -> BoxFuture<'a, HostResult<()>> {
        Box::pin(async move {
            outside_transaction()?;
            let started = chrono::Utc::now();
            api::transaction(async || {
                if commit.await? {
                    let node =
                        crate::access::gateway_node(&self.state)
                            .await?
                            .ok_or_else(|| {
                                Refusal::conflict(
                                    "gateway.not_adopted",
                                    "The Gateway has no serving node.",
                                )
                            })?;
                    db::insert_operation(&db::Operation {
                        id: Uuid::new_v4(),
                        node,
                        kind: kind.into(),
                        input: serde_json::json!({"project_id": project}),
                        status: db::Status::Succeeded,
                        result: None,
                        error: None,
                        error_code: None,
                        created_at: started,
                        finished_at: Some(chrono::Utc::now()),
                    })
                    .await?;
                }
                Ok(())
            })
            .await
            .map_err(Into::into)
        })
    }

    fn wait_operation(
        &self,
        id: Uuid,
        timeout: Duration,
    ) -> BoxFuture<'_, HostResult<OperationFacts>> {
        Box::pin(async move {
            outside_transaction()?;
            let mut releases = self.state.locks.releases(Some(timeout));
            loop {
                let operation = self.operation(id).await?.ok_or_else(|| {
                    Refusal::new(404, "not_found", format!("Operation {id} not found."))
                })?;
                if operation.status != OperationStatus::Running {
                    return Ok(operation);
                }
                if !releases.next().await {
                    return Err(Refusal::conflict(
                        "operation.running",
                        "The Operation is still running.",
                    ));
                }
            }
        })
    }

    fn try_lock(&self, extension: &'static str, key: &str) -> HostResult<HostLock> {
        let key = Key::new(ResourceKind::Extension(extension), key);
        self.state
            .locks
            .try_claim([key])
            .map(HostLock::new)
            .map_err(|_| {
                Refusal::conflict(
                    "extension.busy",
                    "Another request holds this extension resource.",
                )
            })
    }

    fn lock<'a>(
        &'a self,
        extension: &'static str,
        key: &str,
    ) -> BoxFuture<'a, HostResult<HostLock>> {
        let key = Key::new(ResourceKind::Extension(extension), key);
        Box::pin(async move {
            outside_transaction()?;
            let claim = crate::operations::cancel::wait(async {
                Ok(self
                    .state
                    .locks
                    .claim([key], None)
                    .await
                    .expect("an untimed extension claim waits until free"))
            })
            .await
            .map_err(operation_refusal)?;
            Ok(HostLock::new(claim))
        })
    }

    fn extension_enabled<'a>(&'a self, slug: &'a str) -> BoxFuture<'a, HostResult<bool>> {
        Box::pin(async move { db::extensions::is_enabled(slug).await.map_err(db_error) })
    }

    fn enabled_dependents<'a>(&'a self, slug: &'a str) -> BoxFuture<'a, HostResult<Vec<String>>> {
        Box::pin(async move {
            let enabled = db::extensions::enabled().await.map_err(db_error)?;
            Ok(crate::extensions::registry()
                .iter()
                .filter(|extension| {
                    extension.dependencies().contains(&slug)
                        && enabled.iter().any(|e| e == extension.slug())
                })
                .map(|extension| extension.slug().to_owned())
                .collect())
        })
    }

    fn publish_live(&self, event: PendingEvent) -> BoxFuture<'_, HostResult<()>> {
        Box::pin(realtime::publish_extension(event))
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use axum::http::{Method, StatusCode};
    use chrono::Utc;
    use laravel::Application;
    use orbit_extension::{RoutePublication, RouteTarget, StartProcess};
    use serde_json::json;

    use super::*;
    use crate::api::tests::{call, state};

    #[laravel::test(app = crate::app::testing)]
    async fn typed_mutations_share_http_admission_and_refusal_details(app: Application) {
        let s = state(&app).await;
        let host = app.resolve::<dyn Host>().await;
        let docker = host
            .process_create(DockerProcess {
                node: "edge".into(),
                name: "workload".into(),
                image: "redis:latest".into(),
                environment: BTreeMap::new(),
                ports: Vec::new(),
                volumes: Vec::new(),
                restart_policy: None,
                health_check: None,
                startup: None,
                start: StartProcess::Running,
            })
            .await
            .unwrap_err();
        let http = call(
            &s,
            Method::POST,
            "/api/v1/processes",
            Some(json!({
                "target_type": "node", "target_id": "edge", "name": "workload",
                "runtime": "docker", "image": "redis:latest"
            })),
        )
        .await;
        assert_eq!(http, (StatusCode::UNPROCESSABLE_ENTITY, docker.body()));

        let route = host
            .route_create(RouteCreate {
                domain: "workload.orbit".into(),
                publication: RoutePublication::Private,
                target: RouteTarget::Proxy {
                    node: "edge".into(),
                    upstream: "file:///tmp".into(),
                },
            })
            .await
            .unwrap_err();
        let http = call(
            &s,
            Method::POST,
            "/api/v1/routes",
            Some(json!({
                "domain": "workload.orbit", "publication": "private",
                "node": "edge", "upstream": "file:///tmp"
            })),
        )
        .await;
        assert_eq!(http, (StatusCode::UNPROCESSABLE_ENTITY, route.body()));
        assert_eq!(crate::api::tests::operation_count().await, 0);
    }

    #[laravel::test(app = crate::app::testing)]
    async fn extension_claims_share_the_gateway_lock_map_and_settled_operations_wake_waiters(
        app: Application,
    ) {
        let host = app.resolve::<dyn Host>().await;
        let claim = host.try_lock("probe", "resource").unwrap();
        assert_eq!(
            host.try_lock("probe", "resource").unwrap_err().code,
            "extension.busy"
        );
        assert!(host.try_lock("another", "resource").is_ok());
        drop(claim);
        assert!(host.try_lock("probe", "resource").is_ok());

        db::insert_node("edge", "10.1.2.3", &[], Utc::now())
            .await
            .unwrap();
        let mut op = crate::operations::record("edge", "probe.test", json!({}))
            .await
            .unwrap();
        let timeout = host
            .wait_operation(op.id, Duration::ZERO)
            .await
            .unwrap_err();
        assert_eq!(timeout.code, "operation.running");

        let wait = host.wait_operation(op.id, Duration::from_secs(2));
        let finish = async {
            op.status = db::Status::Succeeded;
            op.finished_at = Some(Utc::now());
            db::finish_operation(&op).await.unwrap();
        };
        let (settled, ()) = tokio::join!(wait, finish);
        assert_eq!(settled.unwrap().status, OperationStatus::Succeeded);
    }
}
