<?php

declare(strict_types=1);

use App\Domain\Broadcasting\RealtimeConnection;
use App\Domain\Broadcasting\RealtimeConnectionData;
use App\Domain\Clusters\RustClusterRouterCapture;
use App\Domain\Executor\ExecutorProofOperation;
use App\Domain\Fleet\RustFleetCapture;
use App\Domain\GatewayReleases\GatewayReleaseException;
use App\Domain\GatewayReleases\GatewayReleaseLayout;
use App\Domain\Nodes\RustNodeRoleCapture;
use App\Domain\Operations\NodeWorkAdmission;
use App\Domain\Operations\OperationStatus;
use App\Domain\Operations\RustGatewayRouting;
use App\Domain\Tools\RustToolCapture;
use App\Infrastructure\Caddy\Build\CaddyContributions;
use App\Infrastructure\Engine\GatewayBus;
use App\Infrastructure\Engine\RustFirewallNotices;
use App\Infrastructure\Gateway\GatewayHorizon;
use App\Infrastructure\Gateway\GatewayQueueRedis;
use App\Infrastructure\GatewayReleases\RustReleaseFacts;
use App\Infrastructure\GitHub\GitHubActionsUnavailable;
use App\Jobs\Fleet\AdmitFleetRollout;
use App\Models\Node;
use App\Models\Operation;
use App\Support\ValidatedData;
use Illuminate\Contracts\Console\Kernel;

try {
    $command = $argv[1] ?? '';
    if (! in_array($command, ['serve', 'engine:worker', 'check-release', 'broadcast-config', 'caddy-contributions', 'executor-proof-observe', 'release-facts', 'node-work-waits', 'node-role-capture', 'cluster-router-capture', 'fleet-capture', 'fleet-continue-release', 'tool-capture'], true)) {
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

    if ($command === 'node-role-capture') {
        $request = ValidatedData::object(json_decode(stream_get_contents(STDIN, 65536), true, flags: JSON_THROW_ON_ERROR));
        echo json_encode($app->make(RustNodeRoleCapture::class)->capture($request), JSON_THROW_ON_ERROR);
        exit(0);
    }

    if ($command === 'cluster-router-capture') {
        $request = ValidatedData::object(json_decode(stream_get_contents(STDIN, 65536), true, flags: JSON_THROW_ON_ERROR));
        echo json_encode($app->make(RustClusterRouterCapture::class)->capture($request), JSON_THROW_ON_ERROR);
        exit(0);
    }

    if ($command === 'fleet-capture') {
        $request = ValidatedData::object(json_decode(stream_get_contents(STDIN, 65536), true, flags: JSON_THROW_ON_ERROR));
        echo json_encode($app->make(RustFleetCapture::class)->capture($request), JSON_THROW_ON_ERROR);
        exit(0);
    }

    if ($command === 'tool-capture') {
        $request = ValidatedData::object(json_decode(stream_get_contents(STDIN, 65536), true, flags: JSON_THROW_ON_ERROR));
        echo json_encode($app->make(RustToolCapture::class)->capture($request), JSON_THROW_ON_ERROR);
        exit(0);
    }

    if ($command === 'fleet-continue-release') {
        $id = filter_var($argv[2] ?? null, FILTER_VALIDATE_INT, ['options' => ['min_range' => 1]]);
        if (count($argv) !== 3 || $id === false) {
            throw new RuntimeException('A release ID is required.');
        }
        AdmitFleetRollout::dispatch($id);
        echo '{"dispatched":true}';
        exit(0);
    }

    if ($command === 'release-facts') {
        $request = ValidatedData::object(json_decode(stream_get_contents(STDIN, 2048), true, flags: JSON_THROW_ON_ERROR));
        $facts = $app->make(RustReleaseFacts::class);
        try {
            $data = match ($request['kind'] ?? '') {
                'listing' => $facts->listing(ValidatedData::string($request['commit'])),
                'run' => $facts->run(ValidatedData::integer($request['id'])),
                'delivery' => $facts->delivery(ValidatedData::string($request['commit']), ValidatedData::integer($request['gateway'])),
                default => throw new RuntimeException('Invalid release fact kind.'),
            };
            echo json_encode(['data' => $data], JSON_THROW_ON_ERROR);
        } catch (GitHubActionsUnavailable) {
            echo '{"unavailable":true}';
        } catch (GatewayReleaseException $error) {
            echo json_encode(['status' => $error->status, 'code' => $error->errorCode, 'message' => $error->getMessage()], JSON_THROW_ON_ERROR);
        }
        exit(0);
    }

    if ($command === 'executor-proof-observe') {
        $binding = ValidatedData::object(json_decode(stream_get_contents(STDIN, 2048), true, flags: JSON_THROW_ON_ERROR));
        $operation = Operation::query()
            ->whereKey(ValidatedData::integer($binding['operation']))
            ->where('kind', 'executor.proof')
            ->where('status', OperationStatus::Running)
            ->where('request_id', ValidatedData::string($binding['request_id']))
            ->where('triggered_by', ExecutorProofOperation::TriggeredBy)
            ->where('target_type', 'node')
            ->whereColumn('target_id', 'node_id')
            ->where('input->action', ExecutorProofOperation::Action)
            ->where('state->executor_proof_owner', 'rust')
            ->where('state->executor_proof_public', true)
            ->firstOrFail();
        $result = $app->make(ExecutorProofOperation::class)->observe($operation);
        echo json_encode([
            'status' => $result->status->value,
            'accepted_ms' => $result->acceptedMs,
            'line_json' => $result->line === null ? null : json_encode($result->line, JSON_THROW_ON_ERROR),
        ], JSON_THROW_ON_ERROR);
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
        $inputs = stream_get_contents(STDIN, 262144);
        $records = [];
        foreach (json_decode($inputs === '' ? '[]' : $inputs, true, flags: JSON_THROW_ON_ERROR) as $entry) {
            try {
                $snapshot = ValidatedData::object($entry['snapshot']);
                $id = ValidatedData::integer($snapshot['id']);
                $record = RustFirewallNotices::nodeSnapshot($id, $snapshot);
                if ($record !== null) {
                    $records[$entry['row']] = json_encode([
                        'type' => 'node.updated', 'id' => $id, 'at' => $entry['at'], 'data' => $record,
                    ], JSON_THROW_ON_ERROR);
                }
            } catch (Throwable) {
                // Leave this record absent so the worker can report it and deliver the rest of the batch.
            }
        }
        echo json_encode([
            'records' => (object) $records,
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

    if ($command !== 'serve') {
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
    }
    $runtime = getenv('RUNTIME_DIRECTORY');
    if ($runtime === false) {
        throw new RuntimeException('Gateway Rust runtime directory is missing.');
    }
    $peer = posix_getpwnam('orbit');
    if ($peer === false) {
        throw new RuntimeException('Gateway web worker account is missing.');
    }

    $environment = $command === 'serve'
        ? array_intersect_key(getenv(), array_flip([
            'PATH', 'HOME', 'ORBIT_HOME', 'NOTIFY_SOCKET', 'RUST_LOG',
            'ORBIT_RUST_CONN_OPERATIONS_SOCKET', 'ORBIT_RUST_RECEIPT_PLANS',
            'ORBIT_CONN_LAUNCH_RECIPIENTS', 'ORBIT_DATABASE_RECIPIENTS',
            'ORBIT_RUST_NODE_SSH_CONTROL_NODE', 'ORBIT_RUST_NODE_SSH_ACCESS_NODE',
        ]))
        : getenv();
    // Public WebSocket admission receives ciphertext prepared by PHP and runs without the encryption keys.
    unset($environment['APP_KEY'], $environment['APP_PREVIOUS_KEYS'],
        $environment['ORBIT_RUST_EXECUTOR_PROOF_PROVIDER'], $environment['ORBIT_RUST_EXECUTOR_PROOF_PHP'],
        $environment['ORBIT_RUST_BROADCAST_PROJECTOR'], $environment['ORBIT_RUST_BROADCAST_PHP'],
        $environment['ORBIT_SWAMP_RUN_TOKEN'], $environment['ORBIT_SWAMP_READ_TOKEN'],
        $environment['ORBIT_RUST_SWAMP_ENVIRONMENT'], $environment['ORBIT_RUST_CADDY_PROVIDER'],
        $environment['ORBIT_RUST_CADDY_PHP'],
        $environment['ORBIT_RUST_RELEASE_FACTS_SCRIPT'], $environment['ORBIT_RUST_RELEASE_FACTS_PHP']);
    $environment = array_replace($environment, [
        'DB_DATABASE' => config()->string('database.connections.sqlite.database'),
        'ORBIT_RUST_BUS_ENABLED' => GatewayBus::enabled() ? '1' : '0',
        'ORBIT_ENGINE_KINDS' => implode(',', config()->array('orbit.engine.kinds')),
        'ORBIT_RUST_FAMILIES' => config()->string('orbit.rust_families'),
        'ORBIT_RUST_METRICS_PACKAGE_VERSIONS' => json_encode(config('metrics.rust_package_versions'), JSON_THROW_ON_ERROR),
        'ORBIT_SWAMP_SSH_PUBLIC_KEY' => config()->string('swamp.ssh_public_key'),
        'ORBIT_RUST_ENGINE_SOCKET' => config()->string('orbit.rust_engine_socket'),
        'ORBIT_RUST_PHP_UID' => (string) $peer['uid'],
        'SPIKE_NATIVE_DB' => $runtime.'/native.sqlite',
    ]);
    if (config()->boolean('orbit.rust_direct_broadcast')) {
        $environment['ORBIT_RUST_DIRECT_BROADCAST'] = '1';
    }
    if ($command === 'serve') {
        $environment['ORBIT_GATEWAY_RELEASE_CHECKOUT'] = config()->string('orbit.gateway_checkout');
        $environment['ORBIT_GATEWAY_RELEASE_KEEP'] = (string) config()->integer('orbit.gateway_releases.keep');
        $environment['ORBIT_GATEWAY_HORIZON_DRAIN'] = (string) GatewayHorizon::drainSeconds();
        $environment['ORBIT_GATEWAY_HORIZON_CONFIGURED'] = GatewayQueueRedis::configured() ? '1' : '0';
        $environment['ORBIT_RUST_LISTEN_SOCKET'] = config()->string('orbit.rust_socket');
    } else {
        if (in_array('executor', RustGatewayRouting::enabledFamilies(), true)) {
            $environment['ORBIT_RUST_EXECUTOR_PROOF_PROVIDER'] = __FILE__;
            $environment['ORBIT_RUST_EXECUTOR_PROOF_PHP'] = PHP_BINARY;
        }
        $environment['ORBIT_RUST_RELEASE_FACTS_SCRIPT'] = __FILE__;
        $environment['ORBIT_RUST_RELEASE_FACTS_PHP'] = PHP_BINARY;
        $seedFile = tempnam($runtime, 'nats-');
        if ($seedFile === false || file_put_contents($seedFile, GatewayBus::gatewaySeed(), LOCK_EX) === false
            || ! rename($seedFile, $runtime.'/nats.seed')) {
            throw new RuntimeException('Gateway bus credential could not be staged.');
        }

        $environment = array_replace($environment, [
            'ORBIT_EXECUTOR_SIGNING_KEY' => $signingKey,
            'SPIKE_NATS_URL' => 'nats://'.$address.':'.GatewayBus::port(),
            'SPIKE_NATS_SEED_FILE' => $runtime.'/nats.seed',
        ]);
        if (config()->boolean('orbit.rust_direct_broadcast')) {
            $environment['ORBIT_RUST_BROADCAST_PROJECTOR'] = __FILE__;
            $environment['ORBIT_RUST_BROADCAST_PHP'] = PHP_BINARY;
        }
        $layout = $app->make(GatewayReleaseLayout::class);
        $environment['ORBIT_RUST_CADDY_PROVIDER'] = __FILE__;
        $environment['ORBIT_RUST_CADDY_PHP'] = PHP_BINARY;
        $environment['ORBIT_RUST_SWAMP_ENVIRONMENT'] = $layout->isPlainCheckout()
            ? $layout->applicationPath.'/.env'
            : $layout->environmentPath();
        $environment['ORBIT_SWAMP_ADDRESS'] = config()->string('swamp.address');
        $environment['ORBIT_SWAMP_CA_PATH'] = config()->string('swamp.ca_path');
        $environment['ORBIT_ANALYTICS_PLAUSIBLE_VERSION'] = config()->string('orbit.analytics.plausible_version');
        $environment['ORBIT_RUST_RECEIPT_PLANS'] = implode(',', config()->array('orbit.rust_receipt_plans'));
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
