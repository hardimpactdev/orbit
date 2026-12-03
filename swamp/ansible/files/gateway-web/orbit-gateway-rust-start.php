<?php

declare(strict_types=1);

use App\Domain\Broadcasting\RealtimeConnection;
use App\Domain\Broadcasting\RealtimeConnectionData;
use App\Domain\GatewayReleases\GatewayReleaseLayout;
use App\Domain\Instances\InstanceContainer;
use App\Domain\Instances\NestedFleetIntent;
use App\Domain\Operations\NodeWorkAdmission;
use App\Domain\Operations\RustGatewayRouting;
use App\Domain\RoutedClients\RoutedAgentClients;
use App\Domain\Routes\ContributedPrivateHostnames;
use App\Infrastructure\Caddy\Build\CaddyContributions;
use App\Infrastructure\Engine\GatewayBus;
use App\Models\Instance;
use App\Models\InstanceRuntime;
use App\Models\Node;
use Illuminate\Contracts\Console\Kernel;

try {
    $command = $argv[1] ?? '';
    if (! in_array($command, ['serve', 'engine:worker', 'check-release', 'broadcast-config', 'caddy-contributions', 'dns-contributions', 'node-work-waits', 'instance-container-intent', 'task-turn-catalog'], true)) {
        throw new RuntimeException('Invalid Rust Gateway service command.');
    }

    require 'vendor/autoload.php';
    $app = require 'bootstrap/app.php';
    $app->make(Kernel::class)->bootstrap();

    if ($command === 'node-work-waits') {
        $nodes = json_decode($argv[2] ?? '', true, flags: JSON_THROW_ON_ERROR);
        if (count($argv) !== 3 || ! is_array($nodes) || ! array_is_list($nodes)
            || $nodes === [] || array_any($nodes, static fn (mixed $node): bool => ! is_int($node) || $node < 1)) {
            throw new RuntimeException('Admitted Node IDs are required.');
        }

        $waits = array_map(static fn (int $node): array => [
            'node_id' => $node,
            'holders' => NodeWorkAdmission::waitingHolders($node),
        ], $nodes);
        echo json_encode(['waits' => $waits], JSON_THROW_ON_ERROR);
        exit(0);
    }

    if ($command === 'caddy-contributions') {
        $id = filter_var($argv[2] ?? null, FILTER_VALIDATE_INT, ['options' => ['min_range' => 1]]);
        if (count($argv) !== 3 || $id === false) {
            throw new RuntimeException('An admitted Node ID is required.');
        }

        $sites = $app->make(CaddyContributions::class)->sites(Node::query()->findOrFail($id));
        echo json_encode(['node_id' => $id, 'sites' => $sites], JSON_THROW_ON_ERROR);
        exit(0);
    }

    if ($command === 'instance-container-intent') {
        $id = filter_var($argv[2] ?? null, FILTER_VALIDATE_INT, ['options' => ['min_range' => 1]]);
        if (count($argv) !== 3 || $id === false) {
            throw new RuntimeException('An admitted Instance ID is required.');
        }

        $instance = Instance::query()->with(['project', 'node', 'runtime'])->findOrFail($id);
        $runtime = $instance->runtime;
        if (! $runtime instanceof InstanceRuntime) {
            throw new RuntimeException('The Instance has no container runtime.');
        }
        $fleet = $app->make(NestedFleetIntent::class)->forClone($instance, $runtime);
        $container = $fleet === null ? null : $app->make(InstanceContainer::class)->intent($instance, $runtime);
        echo json_encode(['instance_id' => $id, 'fleet' => $fleet, 'container' => $container], JSON_THROW_ON_ERROR);
        exit(0);
    }

    if ($command === 'task-turn-catalog') {
        $id = filter_var($argv[2] ?? null, FILTER_VALIDATE_INT, ['options' => ['min_range' => 1]]);
        if (count($argv) !== 3 || $id === false) {
            throw new RuntimeException('An admitted Instance ID is required.');
        }

        $routedModels = $app->make(RoutedAgentClients::class)->offeredModels();
        $runtime = InstanceRuntime::query()->with('node')->where('instance_id', $id)->first();
        $copyCatalog = $runtime instanceof InstanceRuntime ? InstanceContainer::copyCatalog($runtime) : null;
        echo json_encode(['routed_models' => $routedModels, 'copy_catalog' => $copyCatalog], JSON_THROW_ON_ERROR);
        exit(0);
    }

    if ($command === 'dns-contributions') {
        $records = [];
        /** @var ContributedPrivateHostnames $source */
        foreach ($app->tagged(ContributedPrivateHostnames::class) as $source) {
            foreach ($source->hostnames() as $name => $address) {
                if ($address !== null) {
                    $records[] = ['name' => (string) $name, 'address' => $address];
                }
            }
        }
        echo json_encode($records, JSON_THROW_ON_ERROR);
        exit(0);
    }

    if ($command === 'broadcast-config') {
        try {
            $connections = $app->make(RealtimeConnection::class)->all();
            $reverbError = false;
        } catch (Throwable) {
            $connections = [];
            $reverbError = true;
        }
        $destinations = array_map(static fn (RealtimeConnectionData $connection): array => [
            'REVERB_APP_ID' => $connection->appId,
            'REVERB_APP_KEY' => $connection->key,
            'REVERB_APP_SECRET' => $connection->secret,
            'REVERB_SCHEME' => $connection->scheme,
            'REVERB_HOST' => $connection->host,
            'REVERB_PORT' => $connection->port,
            'ca' => $connection->caCertificatePath,
            'address' => $connection->resolveAddress,
        ], $connections);
        echo json_encode([
            'destinations' => $destinations,
            'reverb_error' => $reverbError,
            'nats_seed' => GatewayBus::enabled() ? GatewayBus::realtimeSeed() : null,
        ], JSON_THROW_ON_ERROR);
        exit(0);
    }

    if ($command === 'check-release' && RustGatewayRouting::enabledFamilies() === []) {
        echo "optional\n";
        exit(0);
    }

    $signingKey = config('orbit.executor.signing_key');
    if (! is_string($signingKey) || $signingKey === '') {
        fwrite(STDERR, "Gateway Rust needs ORBIT_EXECUTOR_SIGNING_KEY.\n");
        exit(1);
    }
    if (GatewayBus::seed() === '') {
        fwrite(STDERR, "Gateway Rust needs ORBIT_NATS_SEED.\n");
        exit(1);
    }
    if ($command === 'check-release') {
        echo "required\n";
        exit(0);
    }

    $address = GatewayBus::address();
    if ($address === null) {
        fwrite(STDERR, "Gateway Rust needs an active Gateway WireGuard address.\n");
        exit(1);
    }
    $runtime = getenv('RUNTIME_DIRECTORY');
    if ($runtime === false) {
        throw new RuntimeException('Gateway Rust runtime directory is missing.');
    }
    $peer = posix_getpwnam('orbit');
    if ($peer === false) {
        throw new RuntimeException('Gateway web worker account is missing.');
    }

    $seedFile = tempnam($runtime, 'nats-');
    if ($seedFile === false || file_put_contents($seedFile, GatewayBus::gatewaySeed(), LOCK_EX) === false
        || ! rename($seedFile, $runtime.'/nats.seed')) {
        throw new RuntimeException('Gateway bus credential could not be staged.');
    }

    $environment = getenv();
    // Public WebSocket admission receives ciphertext prepared by PHP and runs without the encryption keys.
    unset($environment['APP_KEY'], $environment['APP_PREVIOUS_KEYS'],
        $environment['ORBIT_RUST_BROADCAST_PROJECTOR'], $environment['ORBIT_RUST_BROADCAST_PHP'],
        $environment['ORBIT_SWAMP_RUN_TOKEN'], $environment['ORBIT_SWAMP_READ_TOKEN'],
        $environment['ORBIT_RUST_SWAMP_ENVIRONMENT'], $environment['ORBIT_RUST_CADDY_PROVIDER'],
        $environment['ORBIT_RUST_CADDY_PHP'], $environment['SWAMP_SERVER_TOKEN']);
    $environment = array_replace($environment, [
        'DB_DATABASE' => config()->string('database.connections.sqlite.database'),
        'ORBIT_ENGINE_KINDS' => implode(',', config()->array('orbit.engine.kinds')),
        'ORBIT_RUST_FAMILIES' => config()->string('orbit.rust_families'),
        'ORBIT_DEPENDENCY_DETECTION_SERVICES_NODE_ID' => (string) (config('dependency_detection.services_node_id') ?? ''),
        'ORBIT_RUST_METRICS_PACKAGE_VERSIONS' => json_encode(config('metrics.rust_package_versions'), JSON_THROW_ON_ERROR),
        'ORBIT_SWAMP_SSH_PUBLIC_KEY' => config()->string('swamp.ssh_public_key'),
        'ORBIT_RUST_ENGINE_SOCKET' => config()->string('orbit.rust_engine_socket'),
        'ORBIT_RUST_PHP_UID' => (string) $peer['uid'],
        'ORBIT_EXECUTOR_SIGNING_KEY' => $signingKey,
        'SPIKE_NATS_URL' => 'nats://'.$address.':'.GatewayBus::port(),
        'SPIKE_NATS_SEED_FILE' => $runtime.'/nats.seed',
        'SPIKE_NATIVE_DB' => $runtime.'/native.sqlite',
    ]);
    if (config()->boolean('orbit.rust_direct_broadcast')) {
        $environment['ORBIT_RUST_BROADCAST_PROJECTOR'] = __FILE__;
        $environment['ORBIT_RUST_BROADCAST_PHP'] = PHP_BINARY;
    }
    if ($command === 'serve') {
        unset($environment['SWAMP_SERVER_TOKEN_FILE']);
        $environment['ORBIT_RUST_LISTEN_SOCKET'] = config()->string('orbit.rust_socket');
    } else {
        $layout = $app->make(GatewayReleaseLayout::class);
        $environment['ORBIT_RUST_CADDY_PROVIDER'] = __FILE__;
        $environment['ORBIT_RUST_CADDY_PHP'] = PHP_BINARY;
        $environment['ORBIT_RUST_SWAMP_ENVIRONMENT'] = $layout->isPlainCheckout()
            ? $layout->applicationPath.'/.env'
            : $layout->environmentPath();
        $environment['ORBIT_SWAMP_ADDRESS'] = config()->string('swamp.address');
        $environment['ORBIT_SWAMP_CA_PATH'] = config()->string('swamp.ca_path');
        $environment['SWAMP_SERVE_URL'] ??= 'wss://'.config()->string('swamp.address');
        $environment['SWAMP_CA_CERT'] ??= config()->string('swamp.ca_path');
        $environment['SWAMP_SERVER_TOKEN_FILE'] ??= '/home/orbit/.config/swamp/serve-driver-token';
        $environment['ORBIT_ANALYTICS_PLAUSIBLE_VERSION'] = config()->string('orbit.analytics.plausible_version');
        $environment['ORBIT_RUST_RECEIPT_PLANS'] = implode(',', config()->array('orbit.rust_receipt_plans'));
        $environment['ORBIT_TASKS_PR_MODE'] = config()->string('orbit.tasks.pr_mode');
        $environment['ORBIT_TASKS_NODE_MAX'] = (string) config()->integer('orbit.tasks.node_tasks_max', 1);
        $environment['ORBIT_DEPENDENCY_MERGE_PROJECTS_JSON'] = json_encode(config('dependency_merge.projects', []), JSON_THROW_ON_ERROR);
        $environment['ORBIT_TASK_PR_REVIEWER'] = (string) (config('task_pull_requests.reviewer') ?? '');
        $environment['ORBIT_RUST_TASKS_PR_READY_REPOSITORIES'] = implode(',', config()->array('task_pull_requests.controlled_ready_repositories'));
        foreach (['implementer', 'reviewer'] as $role) {
            foreach (['provider', 'model', 'effort'] as $field) {
                $environment['ORBIT_TASKS_COPY_'.strtoupper($role).'_'.strtoupper($field)] = config()->string("orbit.tasks.copy_agents.{$role}.{$field}");
            }
        }
        $environment['APP_KEY'] = config()->string('app.key');
        $environment['APP_PREVIOUS_KEYS'] = implode(',', config()->array('app.previous_keys'));
    }

    pcntl_exec('/usr/local/libexec/orbit-gateway-rust', [$command], $environment);
    throw new RuntimeException('Gateway Rust binary could not be executed.');
} catch (Throwable) {
    // Bootstrap exceptions can include configuration or secret contents.
    fwrite(STDERR, "Gateway Rust service could not load its Gateway configuration or start.\n");
    exit(1);
}
