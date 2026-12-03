<?php

declare(strict_types=1);

use App\Models\WebSocketApp;
use App\Models\Activity;
use GuzzleHttp\Client;
use Illuminate\Contracts\Console\Kernel;
use Pusher\Pusher;

require 'vendor/autoload.php';
spl_autoload_register(static function (string $class): void {
    $prefix = 'Ratchet\\RFC6455\\';
    if (str_starts_with($class, $prefix)) {
        require __DIR__.'/reverb/vendor/ratchet/rfc6455/src/'.str_replace('\\', '/', substr($class, strlen($prefix))).'.php';
    }
});
require __DIR__.'/TargetSocket.php';
$app = require 'bootstrap/app.php';
$app->make(Kernel::class)->bootstrap();

function check(bool $condition, string $message): void
{
    if (! $condition) {
        throw new RuntimeException($message);
    }
}

function signedEvent(Client $client, #[SensitiveParameter] WebSocketApp $app, string $nonce): int
{
    $path = '/apps/'.$app->app_id.'/events';
    $body = json_encode(['name' => 'fixture.event', 'channels' => ['proof'],
        'data' => json_encode(['nonce' => $nonce], JSON_THROW_ON_ERROR)], JSON_THROW_ON_ERROR);
    $query = Pusher::build_auth_query_params($app->key, $app->secret, 'POST', $path, ['body_md5' => md5($body)]);

    try {
        return $client->post('https://reverb.orbit'.$path, ['query' => $query, 'body' => $body,
            'headers' => ['Content-Type' => 'application/json']])->getStatusCode();
    } catch (Throwable) {
        throw new RuntimeException('Signed fixture request could not reach Reverb.');
    }
}

function waitFor(TargetSocket $socket, Closure $ready, string $message): void
{
    $deadline = hrtime(true) + 8_000_000_000;
    do {
        $socket->pump();
        if ($ready()) {
            return;
        }
    } while (hrtime(true) < $deadline);
    throw new RuntimeException($message);
}

function subscribe(string $key, string $ca): TargetSocket
{
    $socket = new TargetSocket($key, $ca);
    check($socket->upgradeStatus === 101, 'Reverb refused the fixture socket upgrade.');
    waitFor($socket, static fn () => $socket->socketId !== null, 'Reverb did not establish the fixture socket.');
    $socket->send(['event' => 'pusher:subscribe', 'data' => ['channel' => 'proof']]);
    waitFor($socket, static fn () => in_array('pusher_internal:subscription_succeeded', $socket->events, true),
        'Reverb did not establish the fixture subscription.');

    return $socket;
}

function received(TargetSocket $socket, string $nonce): void
{
    waitFor($socket, static fn () => in_array('fixture.event/'.$nonce, $socket->events, true),
        'Reverb did not deliver the signed fixture event.');
}

function terminalOperation(Client $client, int $id): array
{
    $deadline = hrtime(true) + 35_000_000_000;
    do {
        $show = $client->get('operations/'.$id);
        $terminal = json_decode((string) $show->getBody(), true)['data'] ?? [];
        if (! in_array($terminal['status'] ?? null, ['queued', 'running'], true)) {
            return $terminal;
        }
        usleep(200_000);
    } while (hrtime(true) < $deadline);

    return $terminal;
}

function switchBack(Client $client, string $dir): void
{
    $config = "$dir/cache/config.php";
    $values = require $config;
    $values['orbit']['rust_families'] = '';
    $new = tempnam(dirname($config), 'stock-');
    check(is_string($new), 'Could not stage the fixture configuration.');
    check(file_put_contents($new, '<?php return '.var_export($values, true).';') !== false
        && rename($new, $config), 'Could not switch the fixture back to PHP.');
    $pid = (int) file_get_contents("$dir/fpm.pid");
    check($pid > 1 && posix_kill($pid, SIGUSR2), 'Could not reload the fixture Gateway.');
    $deadline = hrtime(true) + 8_000_000_000;
    do {
        try {
            if ($client->get('/up')->getStatusCode() === 200) {
                return;
            }
        } catch (Throwable) {
            // FPM may still be closing its old socket.
        }
        usleep(200_000);
    } while (hrtime(true) < $deadline);
    throw new RuntimeException('The fixture Gateway did not return after switching back.');
}

function recordFrames(string $capture, string $command, int $operation): array
{
    $deadline = hrtime(true) + 10_000_000_000;
    do {
        $activities = [];
        $operations = [];
        if (is_file($capture)) {
            foreach (file($capture, FILE_IGNORE_NEW_LINES | FILE_SKIP_EMPTY_LINES) ?: [] as $line) {
                $frame = json_decode($line, true);
                $row = json_decode($frame['data'] ?? '{}', true);
                if (($frame['channel'] ?? null) !== 'private-orbit') {
                    continue;
                }
                if (str_starts_with($frame['event'], 'activity.') && ($row['data']['command'] ?? null) === $command) {
                    $activities[$row['id']][] = $row;
                }
                if (str_starts_with($frame['event'], 'operation.') && ($row['id'] ?? null) === $operation) {
                    $operations[] = $row;
                }
            }
        }
        if (count($activities) === 3 && count(array_filter($activities, static fn (array $events): bool => count($events) >= 2)) === 3
            && ($operations[array_key_last($operations)]['data']['status'] ?? null) === 'succeeded') {
            break;
        }
        usleep(100_000);
    } while (hrtime(true) < $deadline);

    check(count($activities) === 3, 'Expected Reverb Activity frames for each HTTP and MCP request.');
    check(count(array_filter($operations, static fn (array $event): bool => $event['type'] === 'operation.created')) === 1,
        'Expected one Reverb Operation creation after admission and replay.');
    check(($operations[array_key_last($operations)]['data']['status'] ?? null) === 'succeeded',
        'Reverb did not publish the terminal Operation.');

    $activityFrames = [];
    foreach (array_values($activities) as $index => $events) {
        check(array_column($events, 'type') === ['activity.created', 'activity.updated'],
            'Expected one Reverb Activity create and update per request.');
        foreach ($events as $row) {
            $row['at'] = '<timestamp>';
            $row['id'] = $row['data']['id'] = $index + 1;
            $row['data']['request_id'] = '<request>';
            $row['data']['occurred_at'] = '<timestamp>';
            if ($row['data']['duration_ms'] !== null) {
                $row['data']['duration_ms'] = 1;
            }
            $activityFrames[] = $row;
        }
    }
    foreach ($operations as &$row) {
        $row['at'] = '<timestamp>';
        $row['id'] = $row['data']['id'] = 1;
    }
    unset($row);

    return ['activity' => $activityFrames, 'operation' => $operations];
}

[$script, $dir, $backend, $operation] = $argv;
$client = new Client(['base_uri' => 'https://gateway.orbit/api/v1/', 'verify' => "$dir/ca/root.pem",
    'proxy' => '', 'http_errors' => false, 'timeout' => 5, 'headers' => ['Accept' => 'application/json']]);
$name = basename($dir);
$before = WebSocketApp::query()->where('name', $name)->firstOrFail();
$attached = [];
$unchanged = [];
if ($operation === 'app_rotate') {
    $node = App\Models\Node::query()->where('wireguard_ip', '10.232.0.2')->sole();
    $node->roles()->create(['role' => 'app-dev', 'status' => 'active']);
    $project = App\Models\Project::query()->create([
        'name' => 'Rotation proof', 'slug' => 'rotation-proof', 'type' => 'generic',
        'repository_url' => 'https://example.invalid/rotation-proof.git', 'default_branch' => 'main',
    ]);
    foreach (['rotation-first', 'rotation-second'] as $label) {
        $instance = App\Models\Instance::query()->create([
            'node_id' => $node->id, 'project_id' => $project->id, 'name' => $label,
            'checkout_path' => '/srv/'.$label, 'status' => 'active', 'provisioning_step' => 'active',
            'source_is_laravel' => false, 'branch' => 'main', 'starting_commit' => str_repeat('a', 40),
        ]);
        $before->targets()->create(['instance_id' => $instance->id]);
        $attached[] = $instance->id;
        foreach (app(App\Domain\WebSocket\WebSocketAppEnvProjection::class)->project($before) as $key => $value) {
            $row = App\Models\InstanceEnvironmentValue::query()->create([
                'instance_id' => $instance->id, 'env_key' => $key, 'env_value' => $value,
            ]);
            if ($key !== 'REVERB_APP_SECRET') {
                $unchanged[$row->id] = $row->getRawOriginal('env_value');
            }
        }
    }
}
$runtime = Illuminate\Support\Facades\DB::table('websocket_runtimes');
$boot = $runtime->value('boot_id');
$revision = (int) $runtime->value('applied_revision');
$ca = "$dir/ca/root.pem";
$original = subscribe($before->key, $ca);
$socketId = $original->socketId;
check(signedEvent($client, $before, 'before') === 200, 'Seeded credential was refused before admission.');
received($original, 'before');
[$method, $path, $options] = match ($operation) {
    'sync' => ['POST', 'websocket-sync', ['json' => (object) []]],
    'app_create' => ['POST', 'websocket-apps', ['json' => ['name' => 'added-'.$name]]],
    'app_destroy' => ['DELETE', 'websocket-apps/'.$name, []],
    'app_rotate' => ['POST', 'websocket-apps/'.$name.'/rotate', ['json' => (object) []]],
};
$options['headers'] = ['Idempotency-Key' => $name];
$command = 'websocket:'.str_replace('_', ':', $operation);
$beforeActivity = Activity::query()->where('command', $command)->count();
$response = $client->request($method, $path, $options);
$data = json_decode((string) $response->getBody(), true);
check($response->getStatusCode() === 202, 'Admission HTTP '.$response->getStatusCode().' '.($data['error']['code'] ?? ''));
$id = $data['data']['id'] ?? null;
$kind = 'websocket.'.$operation;
check(is_int($id) && $data['data']['kind'] === $kind && $data['data']['status'] === 'queued', 'Unexpected admission.');
if ($backend === 'rust') {
    $expected = json_encode([$method, '/api/v1/'.$path, '10.232.0.2', 202], JSON_UNESCAPED_SLASHES);
    check(str_contains(file_get_contents("$dir/rust.log"), 'family-ingress '.$expected), 'Rust did not admit the ordinary PHP request.');
}
$replay = $client->request($method, $path, $options);
check($replay->getStatusCode() === 202 && (json_decode((string) $replay->getBody(), true)['data']['id'] ?? null) === $id,
    'Replay did not return the same Operation.');
$arguments = ['Idempotency-Key' => $name] + match ($operation) {
    'app_create' => ['name' => 'added-'.$name],
    'app_destroy', 'app_rotate' => ['websocket_app' => $name],
    default => [],
};
$mcp = $client->post('/mcp', ['json' => [
    'jsonrpc' => '2.0',
    'id' => 1,
    'method' => 'tools/call',
    'params' => ['name' => 'websocket-'.str_replace('_', '-', $operation), 'arguments' => $arguments],
]]);
$mcpResult = json_decode((string) $mcp->getBody(), true)['result'] ?? [];
$mcpPayload = json_decode($mcpResult['content'][0]['text'] ?? '{}', true);
check($mcp->getStatusCode() === 200 && ! ($mcpResult['isError'] ?? false)
    && ($mcpPayload['operation']['id'] ?? null) === $id, 'MCP replay did not return the same Operation.');
check(Activity::query()->where('command', $command)->count() === $beforeActivity + 3,
    'Expected one command Activity per HTTP and MCP request.');
$terminal = terminalOperation($client, $id);
check(($terminal['status'] ?? null) === 'succeeded' && $terminal['result']['data']['backend'] === 'applied',
    'Reverb did not confirm the admitted revision.');
check($runtime->value('boot_id') === $boot && (int) $runtime->value('applied_revision') === $revision + (int) ($operation !== 'sync'),
    'Reverb restarted or applied an unexpected revision.');
$oldStatus = signedEvent($client, $before, 'old');
$closeCode = match ($operation) {
    'app_destroy' => 4001,
    'app_rotate' => 4201,
    default => null,
};
if ($closeCode === null) {
    received($original, 'old');
    check($original->socketId === $socketId && $original->closeCode === null, 'Existing subscription was interrupted.');
} else {
    waitFor($original, static fn () => $original->closeCode !== null, 'Reverb did not close the old app socket.');
    check($original->closeCode === $closeCode, 'Reverb closed the app socket with the wrong code.');
}
$original->close();
$newStatus = null;
if (in_array($operation, ['app_create', 'app_rotate'], true)) {
    $after = WebSocketApp::query()->where('name', $operation === 'app_create' ? 'added-'.$name : $name)->firstOrFail();
    $replacement = subscribe($after->key, $ca);
    $newStatus = signedEvent($client, $after, 'replacement');
    check($newStatus === 200, 'New credential was refused.');
    received($replacement, 'replacement');
    $replacement->close();
    if ($operation === 'app_rotate') {
        check($after->app_id === $before->app_id && $after->key === $before->key
            && $after->credential_generation === $before->credential_generation + 1, 'Rotation changed the app identity or generation incorrectly.');
    }
}
check(match ($operation) {
    'app_destroy' => $oldStatus >= 400 && $oldStatus < 500 && ! WebSocketApp::query()->whereKey($before->id)->exists(),
    'app_rotate' => $oldStatus === 401,
    default => $oldStatus === 200,
}, 'Previously accepted credential has unexpected behavior.');
$records = recordFrames("$dir/capture/frames.jsonl", $command, $id);
$switchback = false;
if ($operation === 'app_rotate') {
    $receipt = App\Models\WebSocketRegistryOperation::query()->where('idempotency_key', $name)->sole();
    check(($receipt->result['instance_rollout']['instance_ids'] ?? null) === $attached, 'Rotation omitted attached Instances.');
    $rows = App\Models\InstanceEnvironmentValue::query()->whereIn('instance_id', $attached);
    $last = (clone $rows)->where('instance_id', $attached[1])->where('env_key', 'REVERB_APP_SECRET')->sole();
    $db = Illuminate\Support\Facades\DB::table('instance_environment_values');
    $lastCiphertext = $last->getRawOriginal('env_value');
    $first = (clone $rows)->where('instance_id', $attached[0])->where('env_key', 'REVERB_APP_SECRET')->sole();
    $db->where('id', $last->id)->update(['env_value' => 'invalid-fixture-ciphertext']);
    $failed = $client->post($path, ['headers' => ['Idempotency-Key' => $name.'.rollback']]);
    check($failed->getStatusCode() >= 400 && WebSocketApp::query()->findOrFail($before->id)->credential_generation === $before->credential_generation + 1
        && $first->fresh()->getRawOriginal('env_value') === $first->getRawOriginal('env_value')
        && ! App\Models\WebSocketRegistryOperation::query()->where('idempotency_key', $name.'.rollback')->exists(),
        'Failed environment merge did not roll back the rotation.');
    Illuminate\Support\Facades\DB::table('instance_environment_values')->where('id', $last->id)->update(['env_value' => $lastCiphertext]);
    switchBack($client, $dir);
    $show = $client->get('websocket-apps/'.$name);
    check($show->getStatusCode() === 200, 'PHP could not read the app after switchback.');
    $fresh = WebSocketApp::query()->findOrFail($before->id);
    foreach ($rows->get() as $row) {
        if ($row->env_key === 'REVERB_APP_SECRET') {
            check(hash_equals($fresh->secret, $row->env_value), 'PHP could not read the rotated Instance credential.');
        } else {
            check($unchanged[$row->id] === $row->getRawOriginal('env_value'), 'An unchanged environment value was resealed.');
        }
    }
    check(signedEvent($client, $fresh, 'after-rollback') === 200, 'Reverb refused the committed credential after rollback and switchback.');
    $switchback = true;
}
if ($operation === 'app_create') {
    switchBack($client, $dir);
    $trace = "$dir/rust.log";
    $rustAdmissions = is_file($trace) ? substr_count(file_get_contents($trace), 'family-ingress ') : 0;
    $response = $client->post('websocket-sync', ['headers' => ['Idempotency-Key' => $name.'.stock-sync']]);
    $freshSync = json_decode((string) $response->getBody(), true)['data']['id'] ?? null;
    check($response->getStatusCode() === 202 && is_int($freshSync), 'PHP did not admit sync after switchback.');
    check(! is_file($trace) || substr_count(file_get_contents($trace), 'family-ingress ') === $rustAdmissions,
        'The fresh sync reached Rust after switchback.');
    check((terminalOperation($client, $freshSync)['status'] ?? null) === 'succeeded',
        'The switchback sync did not settle.');

    $issued = WebSocketApp::query()->where('name', 'added-'.$name)->firstOrFail();
    $response = $client->post('websocket-apps/'.$issued->name.'/rotate', ['headers' => ['Idempotency-Key' => $name.'.stock-rotate']]);
    $rotation = json_decode((string) $response->getBody(), true)['data']['id'] ?? null;
    check($response->getStatusCode() === 202 && is_int($rotation)
        && (terminalOperation($client, $rotation)['status'] ?? null) === 'succeeded', 'PHP rotation did not settle after switchback.');
    $updated = $issued->fresh();
    check($updated instanceof WebSocketApp && $updated->key === $issued->key
        && $updated->credential_generation === $issued->credential_generation + 1,
        'The credential identity or generation changed unexpectedly after switchback.');
    check(signedEvent($client, $issued, 'stale-after-switchback') === 401, 'Reverb accepted the superseded credential.');
    $socket = subscribe($updated->key, $ca);
    check(signedEvent($client, $updated, 'rotated-after-switchback') === 200, 'Reverb refused the credential after switchback.');
    received($socket, 'rotated-after-switchback');
    $socket->close();
    $switchback = true;
}
echo json_encode(['kind' => $kind, 'http' => 202, 'replay' => true, 'mcp_replay' => true, 'terminal' => $terminal['status'],
    'backend' => $terminal['result']['data']['backend'], 'same_runtime' => true,
    'socket_close' => $closeCode, 'signed_events_delivered' => true, 'revision_delta' => (int) ($operation !== 'sync'), 'old_event_status' => $oldStatus, 'new_event_status' => $newStatus,
    'records' => $records, 'switchback' => $switchback], JSON_THROW_ON_ERROR)."\n";
