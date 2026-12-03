<?php

declare(strict_types=1);

use App\Infrastructure\AgentView\StreamWebSocketClient;
use App\Infrastructure\AgentView\WebSocketEndpoint;
use GuzzleHttp\Client;
use Illuminate\Support\Str;
use Pusher\Pusher;

require getcwd().'/vendor/autoload.php';

function check(bool $ok, string $observation): void
{
    if (! $ok) {
        throw new RuntimeException($observation);
    }
}

function jsonFile(string $file): array
{
    return json_decode(file_get_contents($file), true, flags: JSON_THROW_ON_ERROR);
}

function query(PDO $db, string $sql, array $parameters = []): array
{
    $statement = $db->prepare($sql);
    $statement->execute($parameters);

    return $statement->fetchAll(PDO::FETCH_ASSOC);
}

function until(callable $read, string $condition, float $seconds = 12): mixed
{
    $deadline = hrtime(true) + $seconds * 1_000_000_000;
    do {
        if ($value = $read()) {
            return $value;
        }
        usleep(100_000);
    } while (hrtime(true) < $deadline);
    throw new RuntimeException($condition);
}

function api(Client $http, string $method, string $path, int $expect = 200, array $options = []): array
{
    $response = $http->request($method, "https://gateway.orbit/api/v1/$path", $options);
    check($response->getStatusCode() === $expect, "$method $path returned ".$response->getStatusCode());

    return [json_decode((string) $response->getBody(), true, flags: JSON_THROW_ON_ERROR), $response];
}

function frames(StreamWebSocketClient $ws): array
{
    $frames = $ws->receive(0.1);
    check($ws->isConnected(), 'Reverb closed the established socket');
    $decoded = [];
    foreach ($frames as $frame) {
        check($frame['event'] !== 'pusher:error', 'Reverb returned a Pusher error');
        if ($frame['event'] === 'pusher:ping') {
            $ws->send(['event' => 'pusher:pong', 'data' => (object) []]);
        }
        $frame['data'] = is_string($frame['data']) ? json_decode($frame['data'], true, flags: JSON_THROW_ON_ERROR) : $frame['data'];
        $decoded[] = $frame;
    }

    return $decoded;
}

function openSocket(string $key, string $ca): array
{
    $ws = new StreamWebSocketClient;
    $ws->connect(new WebSocketEndpoint('10.232.0.2', 443, 'reverb.orbit', "/app/$key?protocol=7&client=sync-proof&version=1", $ca), 5);
    $id = until(function () use ($ws) {
        foreach (frames($ws) as $frame) {
            if ($frame['event'] === 'pusher:connection_established') {
                return $frame['data']['socket_id'];
            }
        }

        return null;
    }, 'Reverb did not establish the Pusher socket');

    return [$ws, $id];
}

function subscribe(StreamWebSocketClient $ws, string $channel, ?string $auth = null): void
{
    $ws->send(['event' => 'pusher:subscribe', 'data' => ['channel' => $channel, ...($auth === null ? [] : ['auth' => $auth])]]);
    until(fn () => array_any(frames($ws), static fn (array $frame): bool => $frame['event'] === 'pusher_internal:subscription_succeeded'
        && ($frame['channel'] ?? null) === $channel), "Reverb subscription failed for $channel");
}

function fixtureEvent(Pusher $publisher, StreamWebSocketClient $ws, string $nonce): void
{
    try {
        $publisher->trigger('sync-proof', 'fixture.event', ['nonce' => $nonce]);
    } catch (Throwable) {
        throw new RuntimeException('Reverb refused the independently signed fixture event');
    }
    until(fn () => array_any(frames($ws), static fn (array $frame): bool => $frame['event'] === 'fixture.event' && $frame['data']['nonce'] === $nonce),
        'Established fixture socket did not receive its signed event');
}

function bus(Client $http): array
{
    $response = $http->get('http://10.232.0.1:18222/jsz?accounts=true&streams=true&consumers=true');
    check($response->getStatusCode() === 200, 'Fixture bus monitor unavailable');
    $counts = [];
    foreach (json_decode((string) $response->getBody(), true, flags: JSON_THROW_ON_ERROR)['account_details'] as $account) {
        foreach ($account['stream_detail'] ?? [] as $stream) {
            if (in_array($stream['name'], ['ORDERS', 'RECEIPTS', 'ENGINE'], true)) {
                $counts[$stream['name']] = [
                    'last_seq' => $stream['state']['last_seq'],
                    'delivered' => array_column($stream['consumer_detail'] ?? [], 'delivered', 'name'),
                ];
            }
        }
    }
    ksort($counts);
    check(array_keys($counts) === ['ENGINE', 'ORDERS', 'RECEIPTS'], 'Fixture bus streams missing');

    return $counts;
}

function pidStart(string $file): array
{
    $pid = (int) file_get_contents($file);
    $stat = file_get_contents("/proc/$pid/stat");
    check(is_string($stat), 'Reverb process absent');
    $fields = explode(' ', substr($stat, strrpos($stat, ')') + 2));
    check($fields[0] !== 'Z', 'Reverb process exited');

    return [$pid, $fields[19]];
}

[$script, $d, $owner] = $argv;
$fixture = jsonFile("$d/app.json");
$ca = "$d/ca/root.pem";
$http = new Client(['verify' => $ca, 'proxy' => '', 'connect_timeout' => 2, 'timeout' => 5, 'http_errors' => false]);
$publisher = new Pusher($fixture['key'], $fixture['secret'], $fixture['app_id'], ['host' => 'reverb.orbit'], $http);
$db = new PDO("sqlite:$d/gateway.sqlite", options: [PDO::ATTR_TIMEOUT => 2]);
$db->exec('pragma query_only=ON');
$registry = fn () => query($db, 'select epoch, revision from websocket_registry where id=1')[0];
$runtime = fn () => query($db, 'select id, boot_id, epoch, applied_revision, report_sequence, state from websocket_runtimes where id=?', [$fixture['runtime']])[0];
$app = fn () => query($db, 'select * from websocket_apps where name=?', [basename($d)])[0];
$state = $registry();
$metadata = $app();
$boot = $runtime()['boot_id'];
$pid = pidStart("$d/reverb.pid");

[$socket, $socketId] = openSocket($fixture['key'], $ca);
subscribe($socket, 'sync-proof');
[$discovery] = api($http, 'GET', 'realtime');
check(($discovery['data']['url'] ?? null) === 'wss://reverb.orbit', 'Gateway realtime endpoint differs');
[$notices, $noticeId] = openSocket($discovery['data']['key'], $ca);
[$auth] = api($http, 'POST', 'broadcasting/auth', 200, ['json' => ['channel_name' => 'private-orbit', 'socket_id' => $noticeId]]);
subscribe($notices, 'private-orbit', $auth['auth']);
$reverbOffset = filesize("$d/reverb-access.log");
fixtureEvent($publisher, $socket, 'before');

$prior = $runtime()['report_sequence'];
$before = until(function () use ($runtime, $boot, $state, $prior) {
    $report = $runtime();
    check($report['boot_id'] === $boot && $report['epoch'] === $state['epoch'], 'Reverb boot or epoch changed during precondition');

    return $report['report_sequence'] > $prior && $report['applied_revision'] === $state['revision'] && $report['state'] === 'serving' ? $report : null;
}, 'Expected a fresh pre-admission report');
usleep(250_000);
$before = $runtime();
check($before['report_sequence'] > $prior && $before['boot_id'] === $boot && $before['epoch'] === $state['epoch']
    && $before['applied_revision'] === $state['revision'] && $before['state'] === 'serving', 'Pre-admission report changed registry or boot');
$busBefore = bus($http);
$queueCount = fn () => preg_match_all('/CloseWebSocketOperations[^\n]*DONE/', file_get_contents("$d/queue.log"));
$queueBefore = $queueCount();
$fpmOffset = filesize("$d/fpm-access.log");
$gatewayOffset = filesize("$d/gateway-access.log");
$requestId = (string) Str::uuid();
$operationKey = basename($d);
[$admission, $reply] = api($http, 'POST', 'websocket-sync', 202, ['body' => '{}', 'headers' => [
    'Accept' => 'application/json', 'Content-Type' => 'application/json', 'Idempotency-Key' => $operationKey, 'X-Orbit-Request-Id' => $requestId,
]]);
$acceptedAt = hrtime(true);
$record = $admission['data'];
$id = $record['id'];
$registryId = $record['input']['registry_operation_id'];
check(is_int($id) && Str::isUuid($registryId) && $admission['meta']['request_id'] === $requestId
    && $reply->getHeaderLine('X-Orbit-Request-Id') === $requestId && $record['kind'] === 'websocket.sync'
    && $record['status'] === 'queued' && $record['sequence'] === 1 && $record['target_type'] === 'websocket_sync'
    && $record['target_id'] === $state['revision'] && $record['input'] == [
        'registry_operation_id' => $registryId, 'epoch' => $state['epoch'], 'revision' => $state['revision'],
        'app' => [], 'caller_node_id' => $fixture['actor'],
    ], 'Public 202 did not describe the queued correlated Sync');
echo json_encode(['admission_id' => $id, 'registry_id' => $registryId, 'request_id' => $requestId, 'boot' => $boot], JSON_THROW_ON_ERROR)."\n";

$events = [];
$operationChannel = "private-operation.$id";
[$auth] = api($http, 'POST', 'broadcasting/auth', 200, ['json' => ['channel_name' => $operationChannel, 'socket_id' => $noticeId]]);
$notices->send(['event' => 'pusher:subscribe', 'data' => ['channel' => $operationChannel, 'auth' => $auth['auth']]]);
$subscribed = false;
$readNotices = function () use ($notices, $id, $operationChannel, &$events, &$subscribed): void {
    foreach (frames($notices) as $frame) {
        if ($frame['event'] === 'pusher_internal:subscription_succeeded' && $frame['channel'] === $operationChannel) {
            $subscribed = true;
        } elseif (str_starts_with($frame['event'], 'operation.') && ($frame['data']['id'] ?? null) === $id) {
            $events[] = $frame;
        }
    }
};
$next = $acceptedAt;
$deadline = $acceptedAt + 420_000_000_000;
$polls = 0;
do {
    while (hrtime(true) < $next) {
        $readNotices();
    }
    [$body] = api($http, 'GET', "operations/$id");
    ++$polls;
    $terminal = $body['data'];
    if (! in_array($terminal['status'], ['queued', 'running', 'waiting'], true)) {
        break;
    }
    $next += 1_000_000_000;
} while ($next < $deadline && hrtime(true) < $deadline);
$latency = round((hrtime(true) - $acceptedAt) / 1_000_000, 1);
check($terminal['status'] === 'succeeded' && $terminal['sequence'] === 2 && $terminal['result']['data']['backend'] === 'applied',
    'Numeric Operation did not settle to the stock outcome');
[$receipt] = api($http, 'GET', "websocket-operations/$registryId");
$coverage = $receipt['operation'];
check($coverage['state'] === 'applied' && $receipt['data'] === [] && $coverage['epoch'] === $state['epoch']
    && $coverage['revision'] === $state['revision'] && $coverage['missing_node_ids'] === []
    && count($coverage['processes']) === 1 && $coverage['processes'][0]['boot_id'] === $boot, 'Registry receipt coverage differs');
fixtureEvent($publisher, $socket, 'after');
until(function () use ($readNotices, &$events, &$subscribed) {
    $readNotices();

    return $subscribed && count($events) >= 3;
}, 'Creation and terminal notices did not reach the Reverb subscriber');
$created = ['id' => $id, 'kind' => 'websocket.sync', 'target_type' => 'websocket_sync', 'target_id' => $state['revision'],
    'status' => 'queued', 'sequence' => 1, 'current_step' => null];
$ended = array_replace($created, ['status' => 'succeeded', 'sequence' => 2]);
$seen = [];
foreach ($events as $event) {
    $seen[$event['channel']][$event['event']][] = $event['data']['data'];
}
check($seen == [
    'private-orbit' => ['operation.created' => [$created], 'operation.updated' => [$ended]],
    $operationChannel => ['operation.updated' => [$ended]],
], 'Operation notice shape or multiplicity differs');
check($registry() === $state && $app() === $metadata && pidStart("$d/reverb.pid") === $pid
    && $runtime()['boot_id'] === $boot && $runtime()['applied_revision'] === $state['revision'], 'Registry or Reverb PID changed');

$trace = query($db, 'select * from sync_proof_trace where receipt=? order by id', [$id]);
check(array_column(array_filter($trace, fn (array $row) => in_array($row['event'], ['admit', 'settle'], true)), 'detail') === ['queued', 'succeeded'],
    'Expected one queued admission and one terminal transition');
$claims = array_values(array_filter($trace, fn (array $row) => $row['event'] === 'claim'));
$snapshots = array_values(array_filter($trace, fn (array $row) => $row['event'] === 'notice'));
$private = is_file("$d/rust.log") ? preg_match_all('/family-ingress \["POST","\/api\/v1\/websocket-sync","10\.232\.0\.2",202\]/', file_get_contents("$d/rust.log")) : 0;
if ($owner === 'rust') {
    check($private === 1 && count($claims) === 1 && count($snapshots) === 1 && $claims[0]['id'] > $snapshots[0]['id']
        && json_decode($claims[0]['detail'], true, flags: JSON_THROW_ON_ERROR) == $created
        && json_decode($snapshots[0]['detail'], true, flags: JSON_THROW_ON_ERROR) == ['type' => 'operation.created', 'fleet' => 1, 'notice' => $created],
        'Rust private admission, snapshot and PHP relay claim did not correlate');
} else {
    check($private === 0 && $claims === [] && $snapshots === [], 'Stock admission unexpectedly reached Rust');
}
$admit = array_values(array_filter($trace, fn (array $row) => $row['event'] === 'admit'))[0]['id'];
$settle = array_values(array_filter($trace, fn (array $row) => $row['event'] === 'settle'))[0]['id'];
$reports = query($db, "select detail from sync_proof_trace where event='report' and id > ? and id < ? order by id", [$admit, $settle]);
check(count($reports) === 1, 'Expected one accepted report between admission and settlement');
$confirmed = json_decode($reports[0]['detail'], true, flags: JSON_THROW_ON_ERROR);
check($confirmed['runtime'] === $fixture['runtime'] && $confirmed['boot'] === $boot && $confirmed['epoch'] === $state['epoch']
    && $confirmed['revision'] === $state['revision'] && $confirmed['seq'] > $before['report_sequence'] && $confirmed['state'] === 'serving',
    'Terminal transition lacks a fresh matching Reverb report');
$activity = query($db, 'select command, caller_node_id, status from activity_log where request_id=?', [$requestId]);
check(count($activity) === 1 && $activity[0]['command'] === 'websocket:sync' && $activity[0]['caller_node_id'] === $fixture['actor']
    && $activity[0]['status'] === 'succeeded', 'Public Activity did not correlate');
$stored = query($db, 'select node_id,idempotency_key,idempotency_fingerprint,request_id,lock_key,worker,executor_result,state,child_versions
    from operations where id=?', [$id])[0];
check($stored['node_id'] === $fixture['gateway'] && $stored['idempotency_key'] === $operationKey && strlen($stored['idempotency_fingerprint']) === 64
    && $stored['request_id'] === null && $stored['lock_key'] === null && $stored['worker'] === null && $stored['executor_result'] === null
    && ! str_contains($stored['state'] ?? '', 'swamp') && $stored['child_versions'] === '[]'
    && query($db, 'select count(*) as n from operation_engine_steps where operation_id=?', [$id])[0]['n'] === 0
    && bus($http) === $busBefore, 'Unexpected native binding, Swamp state or machine-bus delivery');
$registryRows = query($db, 'select id, kind, app_name, result from websocket_registry_operations where actor_node_id=? and idempotency_key=?',
    [$fixture['actor'], $operationKey]);
check($registryRows === [['id' => $registryId, 'kind' => 'sync', 'app_name' => null, 'result' => '[]']], 'Expected one redacted UUID registry row');
foreach (explode("\n", trim(file_get_contents("$d/fpm-access.log", offset: $fpmOffset))) as $line) {
    [$entry] = explode(' ', $line);
    check($entry === getcwd().'/public/index.php', 'Different PHP public ingress');
}
$calls = [];
foreach (explode("\n", trim(file_get_contents("$d/gateway-access.log", offset: $gatewayOffset))) as $line) {
    $entry = json_decode($line, true, flags: JSON_THROW_ON_ERROR);
    $request = $entry['request'];
    check($request['remote_ip'] === '10.232.0.2', 'Gateway request did not use the authenticated WireGuard peer');
    $path = parse_url($request['uri'], PHP_URL_PATH);
    $route = preg_replace('#/processes/[^/]+#', '/processes/{runtime}', $path);
    $route = preg_replace('#/(operations|websocket-operations)/[^/]+#', '/$1/{id}', $route);
    $key = "{$request['method']} $route {$entry['status']}";
    $calls[$key] = ($calls[$key] ?? 0) + 1;
}
check(($calls['POST /api/v1/websocket-sync 202'] ?? 0) === 1 && ($calls['GET /api/v1/operations/{id} 200'] ?? 0) === $polls
    && ($calls['GET /api/v1/websocket-operations/{id} 200'] ?? 0) === 1, 'Public request count differs');
$reverbCalls = [];
foreach (explode("\n", trim(file_get_contents("$d/reverb-access.log", offset: $reverbOffset))) as $line) {
    if ($line === '') {
        continue;
    }
    $entry = json_decode($line, true, flags: JSON_THROW_ON_ERROR);
    $request = $entry['request'];
    if ($request['method'] !== 'POST' || ! preg_match('#^/apps/([^/]+)/events$#', parse_url($request['uri'], PHP_URL_PATH), $match)) {
        continue;
    }
    $app = $match[1] === $fixture['app_id'] ? 'fixture' : 'gateway';
    $key = "$app HTTP ".$entry['status'];
    $reverbCalls[$key] = ($reverbCalls[$key] ?? 0) + 1;
}
check(($reverbCalls['fixture HTTP 200'] ?? 0) === 2, 'Expected exactly two independently signed fixture events');
$socket->close();
$notices->close();
echo json_encode([
    'owner' => $owner, 'operation' => $id, 'registry_id' => $registryId, 'request_id' => $requestId,
    'boot' => $boot, 'pid' => $pid[0], 'socket' => $socketId, 'before' => $before, 'confirming_report' => $confirmed,
    'milliseconds_202_to_terminal_read' => $latency, 'http_calls' => $calls, 'private_admissions' => $private,
    'queue_jobs_in_window' => $queueCount() - $queueBefore, 'reverb_signed_requests' => $reverbCalls,
    'creation_notices' => 1, 'terminal_fleet_notices' => 1, 'terminal_operation_notices' => 1, 'relay_claims' => count($claims),
    'engine_deliveries' => 0, 'orders' => 0, 'receipts' => 0, 'result' => $terminal['result'],
], JSON_THROW_ON_ERROR)."\n";
echo "public=202 terminal=succeeded backend=applied same_connection=true audit=matched\n";
