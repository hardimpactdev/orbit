<?php

declare(strict_types=1);

use App\Infrastructure\AgentView\StreamWebSocketClient;
use App\Infrastructure\AgentView\WebSocketEndpoint;
use App\Models\WebSocketApp;
use Illuminate\Contracts\Console\Kernel;
use GuzzleHttp\Client;
use Illuminate\Support\Str;
use Pusher\Pusher;

require getcwd().'/vendor/autoload.php';
require __DIR__.'/TargetSocket.php';
$gateway = require getcwd().'/bootstrap/app.php';
$gateway->make(Kernel::class)->bootstrap();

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
    $ws->connect(new WebSocketEndpoint('10.232.0.2', 443, 'reverb.orbit', "/app/$key?protocol=7&client=rotate-proof&version=1", $ca), 5);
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
        $publisher->trigger('rotate-proof', 'fixture.event', ['nonce' => $nonce]);
    } catch (Throwable) {
        throw new RuntimeException('Reverb refused the independently signed fixture event');
    }
    until(fn () => array_any(frames($ws), static fn (array $frame): bool => $frame['event'] === 'fixture.event' && $frame['data']['nonce'] === $nonce),
        'Established fixture socket did not receive its signed event');
}

function pairedEvents(
    Client $http,
    StreamWebSocketClient $socket,
    array $target,
    #[SensitiveParameter] string $oldSecret,
    #[SensitiveParameter] string $newSecret,
    string $accessLog,
): array {
    $method = 'POST';
    $path = '/apps/'.$target['app_id'].'/events';
    $nonce = (string) Str::uuid();
    $body = json_encode(['name' => 'fixture.event', 'channels' => ['rotate-proof'],
        'data' => json_encode(['nonce' => $nonce], JSON_THROW_ON_ERROR)], JSON_THROW_ON_ERROR);
    $timestamp = (string) time();
    $bodyHash = ['body_md5' => md5($body)];
    $old = Pusher::build_auth_query_params($target['key'], $oldSecret, $method, $path, $bodyHash, '1.0', $timestamp);
    $new = Pusher::build_auth_query_params($target['key'], $newSecret, $method, $path, $bodyHash, '1.0', $timestamp);
    $withoutSignature = ['auth_signature' => true];
    check(array_diff_key($old, $withoutSignature) === array_diff_key($new, $withoutSignature)
        && $old['auth_signature'] !== $new['auth_signature'], 'Paired signing changed more than the authenticator');

    $send = static function (#[SensitiveParameter] array $query) use ($http, $method, $path, $body): int {
        try {
            return $http->request($method, 'https://reverb.orbit'.$path, [
                'query' => $query, 'body' => $body, 'headers' => ['Content-Type' => 'application/json'],
            ])->getStatusCode();
        } catch (Throwable) {
            throw new RuntimeException('Signed fixture request could not reach Reverb');
        }
    };
    $matches = static fn (array $frame): bool => $frame['event'] === 'fixture.event' && $frame['data']['nonce'] === $nonce;
    $oldStatus = $send($old);
    check($oldStatus === 401, 'Previously accepted secret did not return HTTP 401 after rotation');
    $deadline = hrtime(true) + 1_000_000_000;
    do {
        check(! array_any(frames($socket), $matches), 'Old signature delivered its event');
    } while (hrtime(true) < $deadline);

    $newStatus = $send($new);
    check($newStatus === 200, 'Replacement signature did not return HTTP 200');
    until(fn () => array_any(frames($socket), $matches), 'Replacement signature did not deliver on the reconnected target');
    $access = file_get_contents($accessLog);
    check(! str_contains($access, $old['auth_signature']) && ! str_contains($access, $new['auth_signature']),
        'Fixture access log retained a request signature');

    return ['matched_request_shape' => true, 'old_http' => $oldStatus, 'old_delivered' => false,
        'absence_window_ms' => 1000, 'new_http' => $newStatus, 'new_delivered' => true];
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

[$script, $d, $owner, $reverb] = $argv;
spl_autoload_register(static function (string $class) use ($reverb): void {
    $prefix = 'Ratchet\\RFC6455\\';
    if (str_starts_with($class, $prefix)) {
        require $reverb.'/vendor/ratchet/rfc6455/src/'.str_replace('\\', '/', substr($class, strlen($prefix))).'.php';
    }
});
$fixture = jsonFile("$d/app.json");
$target = $fixture['target'];
$control = $fixture['control'];
$targetName = $target['name'];
$targetPath = 'websocket-apps/'.$targetName;
$rotatePath = $targetPath.'/rotate';
$targetReceipt = $target + ['instance_ids' => [], 'instance_rollout' => [
    'state' => 'configuration_stored', 'instance_ids' => [], 'requires_env_sync' => true, 'requires_reload' => true,
]];
$ca = "$d/ca/root.pem";
$http = new Client(['verify' => $ca, 'proxy' => '', 'connect_timeout' => 2, 'timeout' => 5, 'http_errors' => false]);
$controlModel = WebSocketApp::query()->where('name', $control['name'])->firstOrFail();
$originalApp = WebSocketApp::query()->where('name', $targetName)->firstOrFail();
$oldSecret = $originalApp->secret;
$oldCiphertext = $originalApp->getAttributes()['secret'];
$publisher = new Pusher($control['key'], $controlModel->secret, $control['app_id'], ['host' => 'reverb.orbit'], $http);
$db = new PDO("sqlite:$d/gateway.sqlite", options: [PDO::ATTR_TIMEOUT => 2]);
$db->exec('pragma query_only=ON');
$registry = fn () => query($db, 'select epoch, revision from websocket_registry where id=1')[0];
$runtime = fn () => query($db, 'select id, boot_id, epoch, applied_revision, report_sequence, state from websocket_runtimes where id=?', [$fixture['runtime']])[0];
$app = fn (string $name) => query($db, 'select id,name,app_id,key,credential_generation from websocket_apps where name=?', [$name])[0] ?? null;
$state = $registry();
$metadata = $app($control['name']);
$boot = $runtime()['boot_id'];
$pid = pidStart("$d/reverb.pid");

$originalGeneration = $app($targetName)['credential_generation'];
$targetSocket = new TargetSocket($target['key'], $ca);
check($targetSocket->upgradeStatus === 101, 'Original target did not complete its upgrade');
$targetSocketId = until(function () use ($targetSocket) {
    $targetSocket->pump();
    return $targetSocket->socketId;
}, 'Original target did not establish its Pusher socket');
$targetSocket->send(['event' => 'pusher:subscribe', 'data' => ['channel' => 'rotate-proof']]);
until(function () use ($targetSocket) {
    $targetSocket->pump();
    return in_array('pusher_internal:subscription_succeeded', $targetSocket->events, true);
}, 'Original target did not subscribe');

[$socket, $socketId] = openSocket($control['key'], $ca);
subscribe($socket, 'rotate-proof');
[$discovery] = api($http, 'GET', 'realtime');
check(($discovery['data']['url'] ?? null) === 'wss://reverb.orbit', 'Gateway realtime endpoint differs');
[$notices, $noticeId] = openSocket($discovery['data']['key'], $ca);
[$auth] = api($http, 'POST', 'broadcasting/auth', 200, ['json' => ['channel_name' => 'private-orbit', 'socket_id' => $noticeId]]);
subscribe($notices, 'private-orbit', $auth['auth']);
$reverbOffset = filesize("$d/reverb-access.log");
fixtureEvent($publisher, $socket, 'before');
try {
    (new Pusher($target['key'], $oldSecret, $target['app_id'], ['host' => 'reverb.orbit'], $http))
        ->trigger('rotate-proof', 'fixture.event', ['nonce' => 'before']);
} catch (Throwable) {
    throw new RuntimeException('Original target fixture event was refused');
}
until(function () use ($targetSocket) {
    $targetSocket->pump();
    return in_array('fixture.event/before', $targetSocket->events, true);
}, 'The old secret did not deliver before the rotation');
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
$post = fn (string $key, string $rid, int $expect) => api($http, 'POST', $rotatePath, $expect, [
    'body' => '{}', 'headers' => [
        'Accept' => 'application/json', 'Content-Type' => 'application/json', 'Idempotency-Key' => $key, 'X-Orbit-Request-Id' => $rid,
    ],
]);
[$admission, $reply] = $post($operationKey, $requestId, 202);
$admittedRevision = $state['revision'] + 1;
$acceptedAt = hrtime(true);
$record = $admission['data'];
$id = $record['id'];
$registryId = $record['input']['registry_operation_id'];
check(is_int($id) && Str::isUuid($registryId) && $admission['meta']['request_id'] === $requestId
    && $reply->getHeaderLine('X-Orbit-Request-Id') === $requestId && $record['kind'] === 'websocket.app_rotate'
    && $record['status'] === 'queued' && $record['sequence'] === 1 && $record['target_type'] === 'websocket_revision'
    && $record['target_id'] === $admittedRevision && $record['input'] == [
        'registry_operation_id' => $registryId, 'epoch' => $state['epoch'], 'revision' => $admittedRevision,
        'app' => $targetReceipt, 'caller_node_id' => $fixture['actor'],
    ], 'Public 202 did not describe the queued correlated Rotate');
echo json_encode(['admission_id' => $id, 'registry_id' => $registryId, 'request_id' => $requestId, 'boot' => $boot], JSON_THROW_ON_ERROR)."\n";

$events = [];
$operationChannel = "private-operation.$id";
[$auth] = api($http, 'POST', 'broadcasting/auth', 200, ['json' => ['channel_name' => $operationChannel, 'socket_id' => $noticeId]]);
$notices->send(['event' => 'pusher:subscribe', 'data' => ['channel' => $operationChannel, 'auth' => $auth['auth']]]);
$subscribed = false;
$readNotices = function () use ($notices, $id, $operationChannel, $targetSocket, &$events, &$subscribed): void {
    if ($targetSocket->closeCode === null) {
        $targetSocket->pump();
    }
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
check($coverage['state'] === 'applied' && $receipt['data'] == $targetReceipt && count($receipt['data']) === 6 && $coverage['epoch'] === $state['epoch']
    && $coverage['revision'] === $admittedRevision && $coverage['missing_node_ids'] === []
    && count($coverage['processes']) === 1 && $coverage['processes'][0]['boot_id'] === $boot, 'Registry receipt coverage differs');
until(function () use ($targetSocket) {
    $targetSocket->pump();
    return $targetSocket->closeCode;
}, 'Original target did not receive a close frame');
check($targetSocket->closeCode === 4201, 'Target close did not carry 4201');
[$newSocket, $newSocketId] = openSocket($target['key'], $ca);
check($newSocketId !== $targetSocketId, 'Target reconnect did not establish a new socket');
subscribe($newSocket, 'rotate-proof');
$storedApp = WebSocketApp::query()->where('name', $targetName)->firstOrFail();
$secret = $storedApp->secret;
$ciphertext = $storedApp->getAttributes()['secret'];
check(is_string($secret) && strlen($secret) === 40 && $secret !== $oldSecret
    && is_string($ciphertext) && $ciphertext !== $oldCiphertext && $ciphertext !== $secret,
    'The stock model could not read a distinct encrypted replacement');
$pair = pairedEvents($http, $newSocket, $target, $oldSecret, $secret, "$d/reverb-access.log");
fixtureEvent($publisher, $socket, 'after');
echo json_encode(['target_close' => $targetSocket->closeCode, 'original_target_socket' => $targetSocketId,
    'new_target_socket' => $newSocketId, 'original_control_socket' => $socketId, 'paired_requests' => $pair], JSON_THROW_ON_ERROR)."\n";
until(function () use ($readNotices, &$events, &$subscribed) {
    $readNotices();

    return $subscribed && count($events) >= 3;
}, 'Creation and terminal notices did not reach the Reverb subscriber');
$created = ['id' => $id, 'kind' => 'websocket.app_rotate', 'target_type' => 'websocket_revision', 'target_id' => $admittedRevision,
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
$admittedState = ['epoch' => $state['epoch'], 'revision' => $admittedRevision];
check($registry() === $admittedState && $app($targetName) === $target + ['credential_generation' => $originalGeneration + 1] && $app($control['name']) === $metadata
    && pidStart("$d/reverb.pid") === $pid && $runtime()['boot_id'] === $boot
    && $runtime()['applied_revision'] === $admittedRevision, 'Registry, control app or runtime identity differs');
[$shown] = api($http, 'GET', $targetPath);
check($shown['data'] == $target + ['instance_ids' => []], 'The public app view differs from the admission receipt');

$trace = query($db, 'select * from rotate_proof_trace where receipt=? order by id', [$id]);
check(array_column(array_filter($trace, fn (array $row) => in_array($row['event'], ['admit', 'settle'], true)), 'detail') === ['queued', 'succeeded'],
    'Expected one queued admission and one terminal transition');
$claims = array_values(array_filter($trace, fn (array $row) => $row['event'] === 'claim'));
$snapshots = array_values(array_filter($trace, fn (array $row) => $row['event'] === 'notice'));
$rustLog = fn () => is_file("$d/rust.log") ? file_get_contents("$d/rust.log") : '';
$privateCount = fn (int $status) => substr_count($rustLog(), 'family-ingress '.json_encode([
    'POST', '/api/v1/'.$rotatePath, '10.232.0.2', $status,
], JSON_UNESCAPED_SLASHES | JSON_THROW_ON_ERROR));
$private = $privateCount(202);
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
$reports = query($db, "select detail from rotate_proof_trace where event='report' and id > ? and id < ? order by id", [$admit, $settle]);
$confirmation = array_values(array_filter(array_map(
    static fn (array $row): array => json_decode($row['detail'], true, flags: JSON_THROW_ON_ERROR),
    $reports,
), static fn (array $report): bool => $report['revision'] === $admittedRevision));
check(count($confirmation) === 1, 'Expected one accepted report at the new revision before settlement');
$confirmed = $confirmation[0];
check($confirmed['runtime'] === $fixture['runtime'] && $confirmed['boot'] === $boot && $confirmed['epoch'] === $state['epoch']
    && $confirmed['revision'] === $admittedRevision && $confirmed['seq'] > $before['report_sequence'] && $confirmed['state'] === 'serving',
    'Terminal transition lacks a fresh matching Reverb report');
$activity = query($db, 'select command, caller_node_id, status, properties from activity_log where request_id=?', [$requestId]);
check(count($activity) === 1 && $activity[0]['command'] === 'websocket:app:rotate' && $activity[0]['caller_node_id'] === $fixture['actor']
    && $activity[0]['status'] === 'succeeded', 'Public Activity did not correlate');
$stored = query($db, 'select node_id,idempotency_key,idempotency_fingerprint,request_id,lock_key,worker,executor_result,state,child_versions,operation_version
    from operations where id=?', [$id])[0];
check($stored['node_id'] === $fixture['gateway'] && $stored['idempotency_key'] === $operationKey && strlen($stored['idempotency_fingerprint']) === 64
    && $stored['operation_version'] === 1 && $stored['request_id'] === null && $stored['lock_key'] === null && $stored['worker'] === null && $stored['executor_result'] === null
    && ! str_contains($stored['state'] ?? '', 'swamp') && $stored['child_versions'] === '[]'
    && query($db, 'select count(*) as n from operation_engine_steps where operation_id=?', [$id])[0]['n'] === 0
    && bus($http) === $busBefore, 'Unexpected native binding, Swamp state or machine-bus delivery');
$registryRows = query($db, 'select id, kind, app_name, credential_generation, result from websocket_registry_operations where actor_node_id=? and idempotency_key=?',
    [$fixture['actor'], $operationKey]);
check(count($registryRows) === 1 && $registryRows[0]['id'] === $registryId && $registryRows[0]['kind'] === 'rotate'
    && $registryRows[0]['app_name'] === $targetName && $registryRows[0]['credential_generation'] === $originalGeneration + 1
    && json_decode($registryRows[0]['result'], true, flags: JSON_THROW_ON_ERROR) == $targetReceipt,
    'Expected one redacted name-bound UUID registry row');
$phpQueryLog = is_file("$d/php-rotate-sql") ? file("$d/php-rotate-sql", FILE_IGNORE_NEW_LINES) : [];
$phpQueries = [];
foreach ($phpQueryLog as $line) {
    if (str_starts_with($line, $requestId.' ')) {
        $phpQueries[] = substr($line, strlen($requestId) + 1);
    }
}
preg_match_all('/^websocket-rotate-sql ([a-z-]+)$/m', $rustLog(), $rustQueryMatches);
$rustQueries = $rustQueryMatches[1];
$appQueries = static fn (array $queries): array => array_values(array_intersect($queries, ['app', 'target', 'app+target']));
check($appQueries($phpQueries) === ($owner === 'rust' ? ['app+target'] : ['app', 'target', 'app', 'target', 'app', 'target'])
    && $appQueries($rustQueries) === ($owner === 'rust' ? ['app', 'target'] : []),
    'Fresh app and attachment SELECT sequence differs '.json_encode(['php' => $phpQueries, 'rust' => $rustQueries], JSON_THROW_ON_ERROR));
$phaseCounts = static function (array $queries): array {
    $queries = array_count_values($queries);
    return ['app_observations' => ($queries['app'] ?? 0) + ($queries['app+target'] ?? 0),
        'attachment_observations' => ($queries['target'] ?? 0) + ($queries['app+target'] ?? 0),
        'statements' => array_sum($queries)];
};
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
    $route = preg_replace('#/websocket-apps/[^/]+#', '/websocket-apps/{name}', $route);
    $route = preg_replace('#/(operations|websocket-operations)/[^/]+#', '/$1/{id}', $route);
    $key = "{$request['method']} $route {$entry['status']}";
    $calls[$key] = ($calls[$key] ?? 0) + 1;
}
check(($calls['POST /api/v1/websocket-apps/{name}/rotate 202'] ?? 0) === 1 && ($calls['GET /api/v1/operations/{id} 200'] ?? 0) === $polls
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
    $app = match ($match[1]) { $target['app_id'] => 'target', $control['app_id'] => 'control', default => 'gateway' };
    $key = "$app HTTP ".$entry['status'];
    $reverbCalls[$key] = ($reverbCalls[$key] ?? 0) + 1;
}
check(($reverbCalls['target HTTP 200'] ?? 0) === 2 && ($reverbCalls['target HTTP 401'] ?? 0) === 1
    && ($reverbCalls['control HTTP 200'] ?? 0) === 2,
    'Independent signed fixture-event request counts differ');

$retryId = (string) Str::uuid();
[$replayed, $retryResponse] = $post($operationKey, $retryId, 202);
check($replayed['data']['id'] === $id && $replayed['data']['input'] == $record['input']
    && $replayed['data']['status'] === 'succeeded' && $replayed['meta']['request_id'] === $retryId
    && $retryResponse->getHeaderLine('X-Orbit-Request-Id') === $retryId && $privateCount(202) === $private,
    'Original key did not replay the same receipt at public ingress');
$readNotices();
check(count($events) === 3 && $registry() === $admittedState
    && query($db, "select count(*) as n from operations where kind='websocket.app_rotate'")[0]['n'] === 1
    && query($db, "select count(*) as n from websocket_registry_operations where kind='rotate'")[0]['n'] === 1
    && query($db, 'select * from rotate_proof_trace where receipt=? order by id', [$id]) === $trace
    && bus($http) === $busBefore, 'Replay produced a second mutation or delivery');
$observable = json_encode([$admission, $terminal, $receipt, $shown, $replayed, $activity, $events, $trace], JSON_THROW_ON_ERROR);
foreach (['fpm-error', 'fpm', 'consumer', 'gateway-access', 'reverb-access', 'rust'] as $name) {
    if (is_file("$d/$name.log")) {
        $observable .= file_get_contents("$d/$name.log");
    }
}
check(! str_contains($observable, $secret) && ! str_contains($observable, $oldSecret)
    && ! str_contains($observable, $ciphertext) && ! str_contains($observable, $oldCiphertext)
    && ! str_contains($observable, 'secret_ciphertext'), 'Sensitive Rotate material reached an observation surface');
$targetSocket->close();
$newSocket->close();
$socket->close();
$notices->close();
echo json_encode([
    'owner' => $owner, 'operation' => $id, 'registry_id' => $registryId, 'request_id' => $requestId,
    'boot' => $boot, 'pid' => $pid[0], 'new_target_socket' => $newSocketId, 'control_socket' => $socketId,
    'original_target_socket' => $targetSocketId, 'target_close' => $targetSocket->closeCode, 'paired_requests' => $pair,
    'original_generation' => $originalGeneration, 'stored_generation' => $registryRows[0]['credential_generation'],
    'rotated_app' => $targetReceipt, 'fresh_app_attachment_reads' => [
        'php' => $phaseCounts($appQueries($phpQueries)), 'rust' => $phaseCounts($appQueries($rustQueries)),
    ],
    'php_sql_categories' => array_count_values($phpQueries), 'rust_sql_categories' => array_count_values($rustQueries),
    'credential_cast_and_redaction_verified' => true,
    'replay' => ['http' => 202, 'id' => $id, 'registry_id' => $registryId, 'request_id' => $retryId, 'private_exchanges' => 0], 'before' => $before, 'confirming_report' => $confirmed,
    'milliseconds_202_to_terminal_read' => $latency, 'http_calls' => $calls, 'private_admissions' => $private,
    'queue_jobs_in_window' => $queueCount() - $queueBefore, 'reverb_signed_requests' => $reverbCalls,
    'creation_notices' => 1, 'terminal_fleet_notices' => 1, 'terminal_operation_notices' => 1, 'relay_claims' => count($claims),
    'engine_deliveries' => 0, 'orders' => 0, 'receipts' => 0, 'result' => $terminal['result'],
], JSON_THROW_ON_ERROR)."\n";
echo "public=202 terminal=succeeded backend=applied target_close=4201 old_signature=401_no_event new_signature=200_delivered control_same_socket=true audit=matched\n";
