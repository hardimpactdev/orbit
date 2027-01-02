//! Operation identities and the resources claimed across families.
use crate::locks::{Key, ResourceKind};
use serde_json::Value;

pub const INSTANCE_CLONE: &str = "instance.clone";
pub const INSTANCE_ROLLBACK: &str = "instance.rollback";
/// `env:sync` of a production Instance.
pub const ENV_SYNC: &str = "env.sync";
pub const INSTANCE_SLEEP: &str = "instance.sleep";
pub const INSTANCE_WAKE: &str = "instance.wake";
pub const INSTANCE_TRANSFER: &str = "instance.transfer";
/// The Operation kind of `env:update` and `env:sync`.
pub const INSTANCE_ENVIRONMENT: &str = "instance.sync_environment";
pub const ROLE_RELOCATE: &str = "node.role_relocate";
/// The Operation kind.
pub const INSTANCE_SETUP: &str = "instance.setup";
/// `instance:exec`: holds its Instance while the command runs. Its input holds the command's digest, never its text.
pub const INSTANCE_EXEC: &str = orbit_proto::action::INSTANCE_EXEC;
pub const NODE_SERVICE_ATTACH: &str = "instance.node_service_attach";
pub const NODE_SERVICE_DETACH: &str = "instance.node_service_detach";
pub const HUB_RELEASE: &str = "hub.release";
/// The rollout of merged AI Router, provider CLI and model versions. It holds no node: each machine's change is an
/// Operation of its own in that node's queue.
pub const PROVIDER_ROLLOUT: &str = "provider.rollout";
/// The check for new models, provider CLIs and AI Router versions (`provider:check`). It holds no node and sends no order.
pub const PROVIDER_CHECK: &str = "provider.check";
/// The kinds a Project schedule with `target_kind` `operation` may start.
pub const SCHEDULABLE: [&str; 1] = [PROVIDER_CHECK];
/// Bounded opt-in GitHub Actions Organization Scale Set single-job proof (`ci:scaleset:proof`).
pub const CI_SCALESET_PROOF: &str = "ci.scaleset_proof";
/// Guarded cleanup-only reconciliation for a terminal failed, quarantined private Sabre pre-JIT
/// Scale Set proof (`ci:scaleset:proof:cleanup`).
pub const CI_SCALESET_PROOF_CLEANUP: &str = "ci.scaleset_proof_cleanup";

/// Bounded opt-in private native macOS Scale Set assignment on `nick` (`ci:scaleset:macos-native`).
pub const CI_SCALESET_MACOS_NATIVE: &str = "ci.scaleset_macos_native";
/// Hub-authorized macOS `.app` release signing on `mini`.
pub const MACOS_APP_SIGN: &str = orbit_proto::action::MACOS_APP_SIGN;
/// Hub-authorized macOS `.app` bundle delivery on managed macOS nodes.
pub const MACOS_APP_INSTALL: &str = orbit_proto::action::MACOS_APP_INSTALL;
/// Hub-authorized generic iOS device delivery (`prepare` / `deliver`) on a physical macOS delivery host.
pub const MACOS_IOS_DELIVERY: &str = orbit_proto::action::MACOS_IOS_DELIVERY;
/// `websocket:app:rotate`: holds the Instances it rolls the new credentials out to ([`websocket_rotate_keys`]).
pub const WEBSOCKET_APP_ROTATE: &str = "websocket.app_rotate";
/// The step a Mac template refresh records just before it sends its order.
pub const PROVIDER_TEMPLATE_DISPATCH: &str = "provider-template-dispatch";
/// The `node` an Operation over several nodes records; no node can have this name.
pub const CONVERGE_MANY: &str = "*";

/// Lock key held by a running Process Operation.
pub fn process_key(id: i64) -> crate::locks::Key {
    crate::locks::Key::new(crate::locks::ResourceKind::Process, id.to_string())
}

fn ids(input: &Value, field: &str) -> Vec<i64> {
    input[field]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_i64)
        .collect()
}

/// What a `node.role_relocate` holds, from its input: the Instances (`instance_ids`) and Routes (`route_ids`) it moves or
/// rebinds, and the database servers (`server_ids`) a `database` relocation moves, also after a Hub restart.
pub fn relocate_keys(input: &Value) -> impl Iterator<Item = Key> {
    ids(input, "instance_ids")
        .into_iter()
        .map(instances::instance_key)
        .chain(ids(input, "route_ids").into_iter().map(routes::route_key))
        .chain(
            ids(input, "server_ids")
                .into_iter()
                .map(|id| Key::new(ResourceKind::DatabaseServer, id.to_string())),
        )
}

/// The Instances a `websocket.app_rotate` rolls new credentials out to, from its input's `instance_ids`: no deploy,
/// attachment change or other lifecycle change of one runs beside the rollout.
pub fn websocket_rotate_keys(input: &Value) -> impl Iterator<Item = Key> {
    ids(input, "instance_ids")
        .into_iter()
        .map(instances::instance_key)
}

/// What a `database_server.transfer` holds, from its input: the server (`server_id`) and every Instance attached to it
/// at admission (`instance_ids`), so no other change of the server, and no deploy, attachment change or other lifecycle
/// change of those Instances, runs while the server moves and their `.env` and access are rendered again.
pub fn server_transfer_keys(input: &Value) -> impl Iterator<Item = Key> {
    input["server_id"]
        .as_i64()
        .map(|id| Key::new(ResourceKind::DatabaseServer, id.to_string()))
        .into_iter()
        .chain(
            ids(input, "instance_ids")
                .into_iter()
                .map(instances::instance_key),
        )
}

/// Operation kinds.
pub mod databases {
    pub const SERVER_CREATE: &str = "database_server.create";
    pub const CREATE: &str = "database.create";
    pub const REGISTER: &str = "database.register";
    pub const DESTROY: &str = "database.destroy";
    pub const USER_CREATE: &str = "database_user.create";
    pub const SERVER_DESTROY: &str = "database_server.destroy";
    /// `database:server:restart`: a person restarts a server. Orbit starts none by itself.
    pub const SERVER_RESTART: &str = "database_server.restart";
    /// `database:server:transfer`: moves a server and its data volume to another database node. It holds the server
    /// and every Instance attached to it (its input's `server_id` and `instance_ids`) while it runs.
    pub const SERVER_TRANSFER: &str = "database_server.transfer";
    pub const WRITE: &str = "database.write";
    pub const IMPORT: &str = "database.import";
    pub const TEST_POOL_RELEASE: &str = "database.test_pool_release";
    pub const TEST_POOL_CLEANUP: &str = "database.test_pool_cleanup";

    /// Every kind that holds its server's `database_server:{id}` fence while it runs. A new
    /// Operation on the server is refused while one of these runs. A read is a call, not an
    /// Operation: it holds no server fence and never holds up a server Operation.
    pub const SERVER_FENCED: &[&str] = &[
        SERVER_CREATE,
        SERVER_DESTROY,
        SERVER_RESTART,
        SERVER_TRANSFER,
        CREATE,
        REGISTER,
        DESTROY,
        USER_CREATE,
        TEST_POOL_RELEASE,
        TEST_POOL_CLEANUP,
        WRITE,
        IMPORT,
    ];
}

pub mod routes {
    use super::{Key, ResourceKind, Value};

    pub fn route_key(id: i64) -> Key {
        Key::new(ResourceKind::Route, id.to_string())
    }

    /// The Route a running Operation of `kind` changes, which it holds: its input's `route_id`, for each Route kind.
    pub fn held_route(kind: &str, input: &Value) -> Option<Key> {
        HOLDING_KINDS
            .contains(&kind)
            .then(|| input["route_id"].as_i64())
            .flatten()
            .map(route_key)
    }

    /// The Route kinds that hold the Instances named by their input's `instance_id` and `previous_instance_id` while they
    /// run: a deploy, rollback or another Instance change waits for them or is refused, as each Route change rewrites the
    /// Instance's domain, `APP_URL`, `.env` and dev-server units, and converges its node's Caddy.
    pub const HOLDING_KINDS: [&str; 7] = [
        CREATE,
        UPDATE,
        TARGET_SET,
        DESTROY,
        CACHE_TOKEN_ROTATE,
        CERTIFICATE_SET,
        CERTIFICATE_RENEW,
    ];

    pub const CREATE: &str = "route.create";
    pub const DESTROY: &str = "route.destroy";
    pub const TARGET_SET: &str = "route.target_set";
    pub const CADDY_CONVERGE: &str = "route.caddy_converge";
    pub const UPDATE: &str = "route.update";
    pub const CACHE_PURGE: &str = "route.cache_purge";
    pub const CACHE_TOKEN_ROTATE: &str = "route.cache_token_rotate";
    pub const CERTIFICATE_SET: &str = "route.certificate_set";
    /// The Hub starts it on its own: a certificate is due, or another node answers for its Route.
    pub const CERTIFICATE_RENEW: &str = "route.certificate_renew";
}
pub mod schedules {
    use orbit_proto::action;

    pub const CREATE: &str = "schedule.create";

    pub const ENABLE: &str = "schedule.enable";

    pub const DISABLE: &str = "schedule.disable";

    pub const RUN: &str = "schedule.run";

    pub const DESTROY: &str = "schedule.destroy";

    pub const INSTALL: &str = action::SCHEDULE_INSTALL_INSTANCE_DEFINITIONS;

    /// Every kind that changes or runs a Schedule. Each records `instance_id` in its Operation input.
    pub const ALL: [&str; 6] = [CREATE, ENABLE, DISABLE, RUN, DESTROY, INSTALL];

    pub fn key(id: &str) -> crate::locks::Key {
        crate::locks::Key::new(crate::locks::ResourceKind::Schedule, id)
    }
}
pub mod instances {
    use super::{Key, ResourceKind, Value};
    use crate::AppState;
    use orbit_proto::action;
    pub const CREATE: &str = "instance.create";
    pub const DEPLOY: &str = "instance.deploy";
    pub const DESTROY: &str = "instance.destroy";
    /// Every Operation kind that holds an Instance while it runs: a deploy, rollback or another lifecycle change waits.
    /// A Route change holds the Instance it serves.
    pub fn holding_kinds() -> Vec<&'static str> {
        let mut kinds = vec![
            CREATE,
            DEPLOY,
            DESTROY,
            super::INSTANCE_CLONE,
            super::INSTANCE_ROLLBACK,
            super::ENV_SYNC,
            super::INSTANCE_SLEEP,
            super::INSTANCE_WAKE,
            super::INSTANCE_TRANSFER,
            super::INSTANCE_ENVIRONMENT,
            super::ROLE_RELOCATE,
            super::INSTANCE_SETUP,
            super::INSTANCE_EXEC,
            action::INSTANCE_MAILPIT_SETUP,
            super::NODE_SERVICE_ATTACH,
            super::NODE_SERVICE_DETACH,
            super::WEBSOCKET_APP_ROTATE,
            super::databases::SERVER_TRANSFER,
        ];
        kinds.extend(crate::operations::attach::kind::ALL);
        kinds.extend(super::schedules::ALL);
        kinds.extend(super::routes::HOLDING_KINDS);
        kinds
    }

    /// Every Operation kind that holds an Instance at admission: its lifecycle changes and Schedule
    /// Operations ([`holding_kinds`]) and the changes of its Processes. A change of an Instance's
    /// Process or Schedule waits for the same kinds (Orbit's Process admission lock is one per Instance).
    pub fn busy_kinds() -> Vec<&'static str> {
        let mut kinds = holding_kinds();
        kinds.extend(crate::operations::kind::PROCESS);
        kinds
    }

    /// The lock key of Instance `id`, which running Operations of [`busy_kinds`] hold.
    pub fn instance_key(id: i64) -> Key {
        Key::new(ResourceKind::Instance, id.to_string())
    }

    /// The key of default `id`'s seed, which a running `instance.create` of a copy holds.
    pub fn seed_key(id: i64) -> Key {
        Key::new(ResourceKind::Seed, id.to_string())
    }

    /// The default whose seed a running Operation of `kind` clones: a copy's `instance.create` records it as
    /// `seed_instance_id`.
    pub fn seed_instance(kind: &str, input: &Value) -> Option<i64> {
        (kind == CREATE)
            .then(|| input["seed_instance_id"].as_i64())
            .flatten()
    }

    /// The input field of a default's manual deploy that waits, `queued`, until no copy holds the seed.
    pub const WAITS_FOR_SEED: &str = "waits_for_seed";

    /// Whether `op` is a default's deploy still queued behind copies of its seed.
    pub fn waits_for_seed(op: &crate::db::Operation) -> bool {
        op.kind == DEPLOY
            && op.status == crate::db::Status::Queued
            && op.input[WAITS_FOR_SEED] == Value::Bool(true)
    }

    /// Whether a running copy create holds default `id`'s seed, so a deploy of the default must wait.
    pub fn seed_held(state: &AppState, id: i64) -> bool {
        state.locks.held_by(&seed_key(id), &[CREATE])
    }

    /// The Instances an Operation of `kind` holds while it runs, from its input: the Instance it works on, a production
    /// Instance's candidate (an `instance.clone` holds it until it ends), and the Instance a Route moves away from
    /// (`route.target_set` rewrites its domain, `APP_URL` and units). None for a kind that holds no Instance.
    pub fn held_instances(kind: &str, input: &Value) -> Vec<Key> {
        if !busy_kinds().contains(&kind) {
            return Vec::new();
        }
        [
            "instance_id",
            "candidate_instance_id",
            "previous_instance_id",
        ]
        .iter()
        .filter_map(|field| input[*field].as_i64())
        .map(instance_key)
        .collect()
    }

    /// Whether a running Operation of `kinds` holds Instance `id`, for code that has no [`AppState`] at hand. Inside an
    /// admission transaction it answers with the holds of every Operation recorded before.
    pub async fn busy(id: i64, kinds: &[&str]) -> bool {
        laravel::container::resolve::<AppState>()
            .await
            .is_ok_and(|state| state.locks.held_by(&instance_key(id), kinds))
    }

    /// Orbit's Process admission lock: waits while a running Operation of `kinds` holds Instance `id`, up to `wait`, on the
    /// lock map itself. Answers whether the Instance came free. The caller checks again inside the transaction that
    /// records its Operation.
    pub async fn wait_until_free(
        state: &AppState,
        id: i64,
        kinds: &[&str],
        wait: std::time::Duration,
    ) -> bool {
        state.locks.wait_free(&instance_key(id), kinds, wait).await
    }
}
pub const PROCESS_RUNNING: &str = "running";

pub mod tools {
    pub const APT_REPOSITORY_REMOVE: &str = "tool.apt_repository_remove";

    pub const APT_REPOSITORY_ADD: &str = "tool.apt_repository_add";

    pub const CONVERGE: &str = "tool.converge";

    /// Operation kinds.
    pub const INSTALL: &str = "tool.install";
    pub const UPDATE: &str = "tool.update";
    pub const REMOVE: &str = "tool.remove";
}

pub mod firewall {
    pub const ALLOW: &str = "firewall.allow";
    pub const DENY: &str = "firewall.deny";
    pub const REMOVE: &str = "firewall.remove";
    /// A switch of the node's access. Its input names the `access` asked for.
    pub const ACCESS: &str = "firewall.access";
    /// Orbit's own table decides on a shared host in place of `ufw`. Its input has the digest of the rules that are accepted to
    /// stop applying.
    pub const UFW_RETIRE: &str = "firewall.ufw_retire";
}
