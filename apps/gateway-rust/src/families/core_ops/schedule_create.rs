//! Public Schedule creation across Rust native cron, development containers,
//! Swamp workflows and retained Node-timer schedules.

use std::net::SocketAddr;

use laravel::{
    axum::{
        body::Bytes,
        extract::{ConnectInfo, OriginalUri},
        http::{HeaderMap, StatusCode},
        response::Response,
    },
    db::AnyTransaction,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use super::activity_target::Target as ActivityTarget;
use crate::{
    activity_http::{Answer, active_peer, error, gateway_db, request_id, respond},
    credential_admission::{self, Operation, Replay, Request},
    firewall::operation_data,
    firewall_notices::committed_operation,
    public_http::{self, CommandAudit, PublicInput, strict_body},
    schedule_admission::{
        self, container, container_operation,
        create_target::{self, Target},
        request::{Create, Target as RequestTarget},
    },
    swamp_schedule,
};

const KIND: &str = "schedule.create";
const COMMAND: &str = "schedule:create";

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CronCreateInput {
    pub(crate) target_id: i64,
    pub(crate) node_id: i64,
    pub(crate) name: String,
    pub(crate) calendar: String,
    pub(crate) command: String,
    pub(crate) timeout_seconds: i64,
    pub(crate) start: bool,
    pub(crate) placement_hash: String,
}

#[derive(laravel::db::FromRow)]
struct ExistingSchedule {
    id: String,
    host_node_id: i64,
    calendar: String,
    command: String,
    timeout_seconds: i64,
    desired_timer_state: String,
    status: String,
    trigger: String,
    runtime_owner: Option<String>,
    swamp_workflow_id: Option<String>,
}

pub(super) async fn public_create(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    OriginalUri(uri): OriginalUri,
    headers: HeaderMap,
    bytes: Bytes,
) -> Response {
    let request = request_id(&headers);
    let status = StatusCode::INTERNAL_SERVER_ERROR;
    let internal = || {
        error(
            status,
            "gateway.unhandled",
            "The gateway could not complete the request.",
            json!({}),
        )
    };
    let input = PublicInput::from_http(&headers, &uri, bytes);
    let activity_fields = activity_input(&input.bytes);
    let mut audit = match CommandAudit::start(COMMAND, &request, peer, &uri, &activity_fields).await
    {
        Ok(audit) => audit,
        Err(failure) => {
            public_http::report_failure(
                &request,
                COMMAND,
                status,
                Some("gateway.unhandled"),
                Some(&failure),
            );
            return respond(status, &request, internal().1);
        }
    };
    let subject = ActivityTarget::ScheduleCreate(&input.fields)
        .subject()
        .await;
    let (status, body, _) = match public_admit(peer, &headers, &input, &request).await {
        Ok(answer) => answer,
        Err(failure) => {
            public_http::report_failure(
                &request,
                COMMAND,
                status,
                Some("gateway.unhandled"),
                Some(&failure),
            );
            internal()
        }
    };
    if record_schedule(&mut audit, &input.fields).await.is_err() {
        tracing::error!("Schedule create Activity identity lookup failed");
    }
    if audit
        .finish_subject(subject, status.as_u16(), &body)
        .await
        .is_err()
    {
        tracing::error!("Schedule create Activity completion failed");
    }
    respond(status, &request, body)
}

/// Resolve after admission so a newly created Schedule and a replay name the same row.
async fn record_schedule(audit: &mut CommandAudit, fields: &Value) -> laravel::Result<()> {
    let (Some(kind), Some(target), Some(name)) = (
        fields["target_type"].as_str(),
        fields["target_id"].as_i64(),
        fields["name"].as_str(),
    ) else {
        return Ok(());
    };
    let stored = match kind {
        "instance" => "instance",
        "node" => r"App\Models\Node",
        _ => return Ok(()),
    };
    if let Some(id) = gateway_db()?
        .query("select id from schedules where target_type=? and target_id=? and name=? limit 1")
        .bind(stored)
        .bind(target)
        .bind(name)
        .scalar::<String>()
        .await?
    {
        audit.record_schedule(id, kind, target);
    }
    Ok(())
}

/// Match RecordCommandActivity::scheduleInput: never retain command or calendar.
fn activity_input(bytes: &[u8]) -> Value {
    let Ok(fields) = strict_body(
        bytes,
        &[
            "target_type",
            "target_id",
            "name",
            "calendar",
            "command",
            "timeout_seconds",
            "start",
        ],
        false,
    ) else {
        return json!([]);
    };
    let mut safe = Map::new();
    if let Some(target_type) = fields.get("target_type").and_then(Value::as_str)
        && matches!(target_type, "node" | "instance")
    {
        safe.insert("target_type".into(), json!(target_type));
    }
    if let Some(target_id) = fields.get("target_id").and_then(Value::as_i64)
        && target_id > 0
    {
        safe.insert("target_id".into(), json!(target_id));
    }
    if let Some(name) = fields.get("name").and_then(Value::as_str)
        && name.len() <= 63
        && name.split('-').all(|segment| {
            !segment.is_empty()
                && segment
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        })
    {
        safe.insert("name".into(), json!(name));
    }
    if let Some(timeout) = fields.get("timeout_seconds").and_then(Value::as_i64)
        && (1..=86_400).contains(&timeout)
    {
        safe.insert("timeout_seconds".into(), json!(timeout));
    }
    if let Some(start) = fields.get("start").and_then(Value::as_bool) {
        safe.insert("start".into(), json!(start));
    }
    if safe.is_empty() {
        json!([])
    } else {
        Value::Object(safe)
    }
}

async fn public_admit(
    peer: SocketAddr,
    headers: &HeaderMap,
    input: &PublicInput,
    request: &str,
) -> laravel::Result<Answer> {
    let caller = match active_peer(peer).await? {
        Ok(caller) => caller,
        Err(answer) => return Ok(answer),
    };
    if let Err(answer) = super::reject_multipart(headers) {
        return Ok(answer);
    }
    let create = schedule_admission::request::create(&input.bytes, &input.fields);
    // Laravel casts the payload target ID after it validates the raw body.
    // Authorize that ID before a keyed replay as well as a fresh admission.
    let target = create.as_ref().map(
        |create| json!({"target_type": input.fields["target_type"], "target_id": create.target_id}),
    );
    let mut tx = gateway_db()?.begin().await?;
    if let Err(answer) = schedule_admission::check(
        &mut tx,
        &caller,
        None,
        None,
        target.as_ref().unwrap_or(&input.fields),
    )
    .await?
    {
        return Ok(answer);
    }
    let identity = match public_http::operation_identity(headers, &input.bytes, &json!([])) {
        Ok(identity) => identity,
        Err(answer) => return Ok(answer),
    };
    if let Some(identity) = &identity
        && let Some(answer) =
            public_http::operation_replay_receipt(&mut tx, KIND, identity, request).await?
    {
        return Ok(answer);
    }
    tx.commit().await?;

    let create = match create {
        Ok(create) => create,
        Err(answer) => return Ok(answer),
    };
    let target = match create_target::fetch(&create, caller.id).await {
        Ok(target) => target,
        Err(answer) => return Ok(answer),
    };
    match target {
        Target::Cron {
            node_id,
            placement_hash,
        } => {
            let reply = credential_admission::send(&Request {
                request_id: request.to_owned(),
                caller: caller.id,
                replay: identity,
                operation: Operation::ScheduleCronCreate {
                    input: CronCreateInput {
                        target_id: create.target_id,
                        node_id,
                        name: create.name,
                        calendar: create.calendar,
                        command: create.command,
                        timeout_seconds: create.timeout_seconds,
                        start: create.start,
                        placement_hash,
                    },
                },
            })
            .await;
            Ok(reply.unwrap_or_else(unavailable_runtime))
        }
        Target::Container {
            node_id,
            instance_id,
            project,
            name,
            directory,
            environment,
            path,
            compiled_command,
            budget_seconds,
        } => {
            admit_container(
                &create,
                caller.id,
                identity.as_ref(),
                request,
                node_id,
                instance_id,
                &project,
                &name,
                &directory,
                &environment,
                &path,
                &compiled_command,
                budget_seconds,
            )
            .await
        }
        Target::Swamp {
            node_id,
            target_type,
            user,
            working_directory,
            shell,
            login_shell,
            container,
            production_control,
            ssh_execution,
        } => {
            admit_swamp(
                &create,
                caller.id,
                identity.as_ref(),
                request,
                node_id,
                &target_type,
                &user,
                &working_directory,
                &shell,
                login_shell,
                container,
                production_control,
                ssh_execution,
            )
            .await
        }
        Target::Node {
            node_id,
            target_type,
            existing_id,
            workflow,
            operation_input,
        } => {
            admit_retained_node(
                &create,
                identity.as_ref(),
                request,
                node_id,
                &target_type,
                &existing_id,
                &workflow,
                &operation_input,
            )
            .await
        }
    }
}

/// Runs inside the private key-holding engine worker via credential_admission.
pub(crate) async fn commit_cron(
    request: &str,
    caller: i64,
    replay: Option<Replay>,
    input: CronCreateInput,
) -> laravel::Result<Answer> {
    let db = gateway_db()?;
    let mut tx = db.begin().await?;
    // Match RustScheduleCron::writer() to serialize native cron writes.
    tx.query("update schedule_native_lease set epoch=0 where id=0")
        .statement()
        .await?;
    if let Some(replay) = &replay
        && let Some(answer) =
            public_http::operation_replay_receipt(&mut tx, KIND, replay, request).await?
    {
        tx.commit().await?;
        return Ok(answer);
    }

    let existing =
        find_existing(&mut tx, RequestTarget::Node, input.target_id, &input.name).await?;
    let command_sha256 = hex::encode(Sha256::digest(input.command.as_bytes()));
    let (id, created, desired) = if let Some(existing) = existing {
        if existing.runtime_owner.as_deref() != Some("rust_schedule_v1") {
            return Ok(unavailable_runtime());
        }
        #[derive(laravel::db::FromRow)]
        struct Def {
            placement_hash: String,
            command_sha256: String,
        }
        let Some(def) = tx
            .query("select placement_hash, command_sha256 from schedule_native_definitions where schedule_id=?")
            .bind(&existing.id)
            .select_one_as::<Def>()
            .await?
        else {
            return Ok(unavailable_runtime());
        };
        if def.placement_hash != input.placement_hash {
            return Ok(target_in_use());
        }
        if existing.calendar != input.calendar
            || def.command_sha256 != command_sha256
            || existing.timeout_seconds != input.timeout_seconds
        {
            return Ok(retry_conflict());
        }
        if existing.status != "active" || existing.host_node_id != input.node_id {
            return Ok(state_removing());
        }
        (existing.id, false, existing.desired_timer_state)
    } else {
        let id = Uuid::new_v4().to_string();
        let desired = if input.start { "enabled" } else { "disabled" }.to_owned();
        tx.query(
            "insert into schedules (id,target_type,target_id,host_node_id,name,calendar,command,
                timeout_seconds,trigger,desired_timer_state,status,runtime_owner,created_at,updated_at)
             values (?,?,?,?,?,?,'',?,'swamp',?,'active','rust_schedule_v1',datetime('now'),datetime('now'))",
        )
        .bind(&id)
        .bind(r"App\Models\Node")
        .bind(input.target_id)
        .bind(input.node_id)
        .bind(&input.name)
        .bind(&input.calendar)
        .bind(input.timeout_seconds)
        .bind(&desired)
        .statement()
        .await?;
        let mut rev_bytes = [0_u8; 16];
        let mut mat_bytes = [0_u8; 16];
        if getrandom::fill(&mut rev_bytes).is_err() || getrandom::fill(&mut mat_bytes).is_err() {
            return Ok(unavailable_runtime());
        }
        let revision = hex::encode(rev_bytes);
        let material_revision = hex::encode(mat_bytes);
        tx.query(
            "insert into schedule_native_definitions
                (schedule_id,revision,material_revision,command_sha256,placement_hash,trigger_epoch,last_fire_sequence)
             values (?,?,?,?,?,0,0)",
        )
        .bind(&id)
        .bind(&revision)
        .bind(&material_revision)
        .bind(&command_sha256)
        .bind(&input.placement_hash)
        .statement()
        .await?;
        let identity = schedule_admission::MaterialIdentity {
            uuid: id.clone(),
            node: input.node_id,
            owner: r"App\Models\Node".to_owned(),
            owner_id: input.target_id,
            revision: material_revision,
        };
        if schedule_admission::put_material(&mut tx, &identity, &input.command)
            .await
            .is_err()
        {
            return Ok(unavailable_runtime());
        }
        if desired == "enabled"
            && schedule_admission::trigger::arm(&mut tx, &id, &input.calendar)
                .await
                .is_err()
        {
            return Ok(unavailable_runtime());
        }
        (id, true, desired)
    };

    let armed = tx
        .query("select schedule_id from schedule_native_effective where schedule_id=?")
        .bind(&id)
        .scalar::<String>()
        .await?
        .is_some();
    if armed != (desired == "enabled") {
        return Ok(unavailable_runtime());
    }

    let op_input = json!({
        "id": id,
        "node_id": input.node_id,
        "caller_node_id": caller,
        "created": created,
        "calendar": input.calendar,
        "timeout_seconds": input.timeout_seconds,
        "desired": desired,
        "command_hash": command_sha256,
        "command": {"$secret": "schedule.command", "id": input.target_id},
    });
    let key = replay
        .as_ref()
        .map(|value| (value.key.as_str(), value.fingerprint.as_str()));
    let op = schedule_admission::native_record::stage(
        &mut tx,
        schedule_admission::native_record::Completed {
            kind: KIND,
            owner: "node_schedules",
            target: input.target_id,
            node: input.node_id,
            input: &op_input,
            request,
            key,
        },
    )
    .await?;
    if crate::broadcast_stage::enabled() {
        schedule_admission::broadcast::stage_record(&mut tx, &id, created).await?;
    }
    let data = operation_data(&mut tx, op, false).await?;
    tx.commit().await?;
    Ok((
        StatusCode::ACCEPTED,
        json!({"data": data, "meta": {"request_id": request}}),
        None,
    ))
}

#[allow(clippy::too_many_arguments)]
async fn admit_container(
    create: &Create,
    caller: i64,
    identity: Option<&Replay>,
    request: &str,
    node_id: i64,
    instance_id: i64,
    project: &str,
    name: &str,
    directory: &str,
    environment: &str,
    path: &str,
    compiled_command: &str,
    budget_seconds: i64,
) -> laravel::Result<Answer> {
    let db = gateway_db()?;
    let mut tx = db.begin().await?;
    tx.query("update schedules set id=id where 0")
        .statement()
        .await?;
    if let Some(identity) = identity
        && let Some(answer) =
            public_http::operation_replay_receipt(&mut tx, KIND, identity, request).await?
    {
        tx.commit().await?;
        return Ok(answer);
    }

    let existing = find_existing(&mut tx, create.target, create.target_id, &create.name).await?;
    let (schedule_uuid, created, desired) = if let Some(existing) = existing {
        if existing.trigger != "container" {
            return Ok(error(
                StatusCode::CONFLICT,
                "schedule.target_unsupported",
                "This Schedule does not have a development container placement.",
                json!({}),
            ));
        }
        if let Some(answer) = check_existing(&mut tx, &existing, create, node_id).await? {
            return Ok(answer);
        }
        tx.query(
            "update schedules set status='provisioning',failed_step=null,error_code=null,updated_at=datetime('now') where id=?",
        )
        .bind(&existing.id)
        .statement()
        .await?;
        let uuid = Uuid::parse_str(&existing.id).map_err(std::io::Error::other)?;
        (uuid, false, existing.desired_timer_state)
    } else {
        let uuid = Uuid::new_v4();
        let desired = if create.start { "enabled" } else { "disabled" }.to_owned();
        tx.query(
            "insert into schedules (id,target_type,target_id,host_node_id,name,calendar,command,
                timeout_seconds,trigger,desired_timer_state,status,created_at,updated_at)
             values (?,?,?,?,?,?,?,?, 'container',?,'provisioning',datetime('now'),datetime('now'))",
        )
        .bind(uuid.to_string())
        .bind("instance")
        .bind(create.target_id)
        .bind(node_id)
        .bind(&create.name)
        .bind(&create.calendar)
        .bind(&create.command)
        .bind(create.timeout_seconds)
        .bind(&desired)
        .statement()
        .await?;
        (uuid, true, desired)
    };

    let command_sha256 = hex::encode(Sha256::digest(create.command.as_bytes()));
    let key = identity.map(|value| (value.key.as_str(), value.fingerprint.as_str()));
    let op = match container_operation::stage(
        &mut tx,
        &container::Schedule {
            id: schedule_uuid,
            calendar: &create.calendar,
            timeout_seconds: create.timeout_seconds,
        },
        &container::Container {
            project,
            name,
            directory,
            environment,
            path,
        },
        container::Control::Create {
            command: compiled_command,
            enabled: desired == "enabled",
        },
        container_operation::Admission {
            instance: instance_id,
            node: node_id,
            caller,
            request,
            key,
            created,
            command_sha256: &command_sha256,
            budget_seconds,
        },
    )
    .await
    {
        Ok(op) => op,
        Err(_) => {
            return Ok(busy());
        }
    };
    let data = operation_data(&mut tx, op, false).await?;
    tx.commit().await?;
    crate::engine_worker::request_start(op).await;
    Ok((
        StatusCode::ACCEPTED,
        json!({"data": data, "meta": {"request_id": request}}),
        None,
    ))
}

#[allow(clippy::too_many_arguments)]
async fn admit_swamp(
    create: &Create,
    caller: i64,
    identity: Option<&Replay>,
    request: &str,
    node_id: i64,
    target_type: &str,
    user: &str,
    working_directory: &str,
    shell: &str,
    login_shell: bool,
    container: Option<Value>,
    production_control: Option<Value>,
    ssh_execution: Value,
) -> laravel::Result<Answer> {
    let db = gateway_db()?;
    let mut tx = db.begin().await?;
    tx.query("update schedules set id=id where 0")
        .statement()
        .await?;
    if let Some(identity) = identity
        && let Some(answer) =
            public_http::operation_replay_receipt(&mut tx, KIND, identity, request).await?
    {
        tx.commit().await?;
        return Ok(answer);
    }

    let existing = find_existing(&mut tx, create.target, create.target_id, &create.name).await?;
    let (uuid, created) = if let Some(existing) = existing {
        (
            Uuid::parse_str(&existing.id).map_err(std::io::Error::other)?,
            false,
        )
    } else {
        let uuid = Uuid::new_v4();
        let desired = if create.start { "enabled" } else { "disabled" }.to_owned();
        tx.query(
            "insert into schedules (id,target_type,target_id,host_node_id,name,calendar,command,
                timeout_seconds,trigger,desired_timer_state,status,created_at,updated_at)
             values (?,?,?,?,?,?,?,?, 'swamp',?,'provisioning',datetime('now'),datetime('now'))",
        )
        .bind(uuid.to_string())
        .bind(target_type)
        .bind(create.target_id)
        .bind(node_id)
        .bind(&create.name)
        .bind(&create.calendar)
        .bind(&create.command)
        .bind(create.timeout_seconds)
        .bind(&desired)
        .statement()
        .await?;
        (uuid, true)
    };
    tx.commit().await?;

    let _guard = match schedule_admission::change_lock::acquire(uuid).await {
        Ok(guard) => guard,
        Err(_) => return Ok(busy()),
    };

    let mut tx = db.begin().await?;
    tx.query("update schedules set id=id where 0")
        .statement()
        .await?;
    if let Some(identity) = identity
        && let Some(answer) =
            public_http::operation_replay_receipt(&mut tx, KIND, identity, request).await?
    {
        return Ok(answer);
    }
    let id_str = uuid.to_string();
    let Some(current) = find_existing(&mut tx, create.target, create.target_id, &create.name)
        .await?
        .filter(|schedule| schedule.id == id_str)
    else {
        return Ok(error(
            StatusCode::NOT_FOUND,
            "http.404",
            "Resource not found.",
            json!({}),
        ));
    };
    if current.trigger != "swamp" || current.runtime_owner.is_some() {
        return Ok(unavailable_runtime());
    }
    if let Some(answer) = check_existing(&mut tx, &current, create, node_id).await? {
        return Ok(answer);
    }
    let existing_workflow = current
        .swamp_workflow_id
        .as_deref()
        .map(Uuid::parse_str)
        .transpose()
        .map_err(std::io::Error::other)?;
    let desired = current.desired_timer_state;
    tx.query("update schedules set status='provisioning',failed_step=null,error_code=null,updated_at=datetime('now') where id=?")
        .bind(&id_str).statement().await?;
    tx.commit().await?;

    let owner = if target_type == r"App\Models\Node" {
        "node_schedules"
    } else {
        "instance_schedules"
    };
    let command_hash = hex::encode(Sha256::digest(create.command.as_bytes()));
    let content = build_workflow_content(
        &id_str,
        &create.name,
        owner,
        create.target_id,
        node_id,
        &command_hash,
        create.timeout_seconds,
        user,
        working_directory,
        shell,
        login_shell,
        container,
        production_control,
        ssh_execution,
    );
    let control = swamp_schedule::Control::Publish {
        schedule: uuid,
        workflow: existing_workflow,
        content,
        command: create.command.clone(),
        calendar: (desired == "enabled").then(|| create.calendar.clone()),
    };
    if let Err(answer) = swamp_schedule::publish(&control).await {
        let error_code = answer.2.unwrap_or("swamp.schedule_publish_unavailable");
        let mut tx = db.begin().await?;
        tx.query(
                "update schedules set status='failed',failed_step='publish',error_code=?,updated_at=datetime('now') where id=?",
            )
            .bind(error_code)
            .bind(&id_str)
            .statement()
            .await?;
        tx.commit().await?;
        return Ok(answer);
    }

    let mut tx = db.begin().await?;
    tx.query("update schedules set id=id where 0")
        .statement()
        .await?;
    if let Some(identity) = identity
        && let Some(answer) =
            public_http::operation_replay_receipt(&mut tx, KIND, identity, request).await?
    {
        tx.commit().await?;
        return Ok(answer);
    }
    let op_input = json!({
        "id": id_str,
        "node_id": node_id,
        "caller_node_id": caller,
        "created": created,
        "calendar": create.calendar,
        "timeout_seconds": create.timeout_seconds,
        "desired": desired,
        "command_hash": command_hash,
        "command": {"$secret": "schedule.command", "id": create.target_id},
    });
    let key = identity.map(|value| (value.key.as_str(), value.fingerprint.as_str()));
    let op = schedule_admission::native_record::stage(
        &mut tx,
        schedule_admission::native_record::Completed {
            kind: KIND,
            owner,
            target: create.target_id,
            node: node_id,
            input: &op_input,
            request,
            key,
        },
    )
    .await?;
    tx.query(
        "update schedules set status='active',failed_step=null,error_code=null,updated_at=datetime('now') where id=?",
    )
    .bind(&id_str)
    .statement()
    .await?;
    if crate::broadcast_stage::enabled() {
        schedule_admission::broadcast::stage_record(&mut tx, &id_str, created).await?;
    }
    let data = operation_data(&mut tx, op, false).await?;
    tx.commit().await?;
    Ok((
        StatusCode::ACCEPTED,
        json!({"data": data, "meta": {"request_id": request}}),
        None,
    ))
}

#[allow(clippy::too_many_arguments)]
async fn admit_retained_node(
    create: &Create,
    identity: Option<&Replay>,
    request: &str,
    node_id: i64,
    target_type: &str,
    existing_id: &str,
    workflow: &str,
    operation_input: &Value,
) -> laravel::Result<Answer> {
    let db = gateway_db()?;
    let mut tx = db.begin().await?;
    tx.query("update schedules set id=id where 0")
        .statement()
        .await?;
    if let Some(identity) = identity
        && let Some(answer) =
            public_http::operation_replay_receipt(&mut tx, KIND, identity, request).await?
    {
        tx.commit().await?;
        return Ok(answer);
    }
    let Some(existing) =
        find_existing(&mut tx, create.target, create.target_id, &create.name).await?
    else {
        return Ok(unavailable_runtime());
    };
    if existing.id != existing_id || existing.trigger != "node" {
        return Ok(unavailable_runtime());
    }
    if let Some(answer) = check_existing(&mut tx, &existing, create, node_id).await? {
        return Ok(answer);
    }
    let owner = if target_type == r"App\Models\Node" {
        "node_schedules"
    } else {
        "instance_schedules"
    };
    let key = identity.map(|value| (value.key.as_str(), value.fingerprint.as_str()));
    let op = tx
        .query(
            "insert into operations (operation_version,kind,target_type,target_id,node_id,
                input,state,child_versions,status,sequence,attempts,triggered_by,request_id,
                idempotency_key,idempotency_fingerprint,created_at,updated_at)
             values (1,?,?,?,?,?,'[]','[]','queued',1,0,'operator',?,?,?,datetime('now'),datetime('now')) returning id",
        )
        .bind(KIND)
        .bind(owner)
        .bind(create.target_id)
        .bind(node_id)
        .bind(operation_input.to_string())
        .bind(request)
        .bind(key.map(|(k, _)| k))
        .bind(key.map(|(_, f)| f))
        .insert_returning_id()
        .await?
        .ok_or_else(|| laravel::abort_with(500, "schedule.operation_missing"))?;
    committed_operation(&mut tx, op, true, true).await?;
    let state = json!({"swamp_start": {"key": format!("operation:{op}"), "workflow": workflow}});
    public_http::stage_native_start(&mut tx, op, &state).await?;
    tx.query(
        "update schedules set status='provisioning',failed_step=null,error_code=null,updated_at=datetime('now') where id=?",
    )
    .bind(existing_id)
    .statement()
    .await?;
    let data = operation_data(&mut tx, op, false).await?;
    tx.commit().await?;
    Ok((
        StatusCode::ACCEPTED,
        json!({"data": data, "meta": {"request_id": request}}),
        None,
    ))
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn build_workflow_content(
    schedule_id: &str,
    schedule_name: &str,
    owner: &str,
    target_id: i64,
    node_id: i64,
    command_hash: &str,
    timeout_seconds: i64,
    user: &str,
    working_directory: &str,
    shell: &str,
    login_shell: bool,
    container: Option<Value>,
    production_control: Option<Value>,
    ssh_execution: Value,
) -> Map<String, Value> {
    let mut intent = Map::new();
    intent.insert(
        "schedule".into(),
        json!({
            "id": schedule_id,
            "command_hash": command_hash,
            "user": user,
            "working_directory": working_directory,
            "shell": shell,
            "login_shell": login_shell,
            "timeout_seconds": timeout_seconds,
        }),
    );
    intent.insert("ssh_execution".into(), ssh_execution);
    if let Some(production_control) = production_control {
        intent.insert("production_control".into(), production_control);
    } else if let Some(container) = container {
        intent.insert("container".into(), container);
    }
    let mut content = Map::new();
    content.insert(
        "description".into(),
        json!(format!(
            "Orbit Schedule {schedule_name}; fires run task-command-run with this fixed intent."
        )),
    );
    content.insert(
        "tags".into(),
        json!({
            "orbit_schedule_id": schedule_id,
            "orbit_node_id": node_id.to_string(),
            "orbit_target_type": owner,
            "orbit_target_id": target_id.to_string(),
        }),
    );
    content.insert("vaults".into(), json!(["orbit-control-inputs"]));
    content.insert("autoContinue".into(), json!(false));
    content.insert("queueTimeout".into(), json!(300));
    content.insert(
        "jobs".into(),
        json!([{
            "name": "fire",
            "labels": {"role": "swamp"},
            "steps": [{
                "name": "Run the Schedule",
                "labels": {"role": "swamp"},
                "task": {
                    "type": "workflow",
                    "workflowIdOrName": "task-command-run",
                    "inputs": {
                        "node_id": node_id,
                        "kind": "schedule.run",
                        "fire_run_id": "${{ run.id }}",
                        "intent": Value::Object(intent),
                        "execution_secrets": {
                            "command": {
                                "vault": "orbit-control-inputs",
                                "key": format!("schedule-command-{schedule_id}"),
                            }
                        }
                    }
                }
            }]
        }]),
    );
    content
}

async fn find_existing(
    tx: &mut AnyTransaction<'_>,
    target: RequestTarget,
    target_id: i64,
    name: &str,
) -> laravel::Result<Option<ExistingSchedule>> {
    match target {
        RequestTarget::Node => {
            tx.query(
                "select id,host_node_id,calendar,command,timeout_seconds,desired_timer_state,
                    status,trigger,runtime_owner,swamp_workflow_id
                 from schedules where target_type=? and target_id=? and name=?",
            )
            .bind(r"App\Models\Node")
            .bind(target_id)
            .bind(name)
            .select_one_as::<ExistingSchedule>()
            .await
        }
        RequestTarget::Instance => {
            tx.query(
                "select id,host_node_id,calendar,command,timeout_seconds,desired_timer_state,
                    status,trigger,runtime_owner,swamp_workflow_id
                 from schedules where target_type in ('instance',?) and target_id=? and name=?",
            )
            .bind(r"App\Models\Instance")
            .bind(target_id)
            .bind(name)
            .select_one_as::<ExistingSchedule>()
            .await
        }
    }
}

async fn check_existing(
    tx: &mut AnyTransaction<'_>,
    existing: &ExistingSchedule,
    create: &Create,
    node_id: i64,
) -> laravel::Result<Option<Answer>> {
    let fenced = tx
        .query(
            "select id from operations where status in ('queued','running','waiting')
             and (lock_key=? or (kind='schedule.install_instance_definitions'
               and json_extract(state,'$.engine.owner')='rust'
               and exists (select 1 from json_each(operations.input,'$.members')
                  where json_extract(value,'$.id')=?))) limit 1",
        )
        .bind(format!("schedule:{}", existing.id))
        .bind(&existing.id)
        .scalar::<i64>()
        .await?;
    if fenced.is_some() {
        return Ok(Some(busy()));
    }
    if existing.calendar != create.calendar
        || existing.command != create.command
        || existing.timeout_seconds != create.timeout_seconds
    {
        return Ok(Some(retry_conflict()));
    }
    if existing.host_node_id != node_id {
        return Ok(Some(target_in_use()));
    }
    if existing.status == "removing" {
        return Ok(Some(state_removing()));
    }
    Ok(None)
}

fn busy() -> Answer {
    error(
        StatusCode::CONFLICT,
        "operation.target_busy",
        "Another Operation owns this target.",
        json!({}),
    )
}

fn retry_conflict() -> Answer {
    error(
        StatusCode::CONFLICT,
        "schedule.retry_conflict",
        "A Schedule with this target and name has a different specification.",
        json!({}),
    )
}

fn target_in_use() -> Answer {
    error(
        StatusCode::CONFLICT,
        "schedule.target_in_use",
        "The Schedule target placement changed while the Schedule exists.",
        json!({}),
    )
}

fn state_removing() -> Answer {
    error(
        StatusCode::CONFLICT,
        "schedule.state_invalid",
        "The Schedule is being removed.",
        json!({}),
    )
}

fn unavailable_runtime() -> Answer {
    error(
        StatusCode::SERVICE_UNAVAILABLE,
        "swamp.schedule_publish_unavailable",
        "The Schedule runtime is unavailable.",
        json!({}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn activity_input_redacts_command_and_calendar_like_php() {
        let input = br#"{"target_type":"node","target_id":2,"name":"nightly-job","calendar":"0 0 * * *","command":"secret-token","timeout_seconds":60,"start":false}"#;
        let recorded = activity_input(input);
        assert_eq!(
            recorded,
            json!({
                "target_type": "node",
                "target_id": 2,
                "name": "nightly-job",
                "timeout_seconds": 60,
                "start": false,
            })
        );
        assert!(recorded.get("command").is_none());
        assert!(recorded.get("calendar").is_none());
        assert_eq!(activity_input(b"not json"), json!([]));
        assert_eq!(
            activity_input(br#"{"target_type":"node","extra":true}"#),
            json!([])
        );
    }
}
