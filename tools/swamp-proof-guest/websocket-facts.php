<?php

declare(strict_types=1);

// Test support only. Runs inside the nested Gateway, never installed in a release (swamp/proof/runner/steps.py `websocket_facts`).
//
// Reads what the WebSocket registry really holds and whether the nested fleet's Reverb serves an app. One JSON document on stdin:
//
//   {"registry": true}                       the registry revision, the app names and the count of websocket.app_create Operations
//   {"app": "<name>"}                        one app as the Gateway stores it: whether it is recorded, its app ID, key and secret
//                                            shapes (lengths, never values) and whether its secret is sealed with APP_KEY
//   {"operation": <id>}                      who ran one Operation: its kind, status, error code and engine owner, read from the
//                                            Gateway's own record (the API reply has no state)
//   {"serving": <bool>, "seconds": <n>}      waits up to n seconds until the Gateway's no-runtime rule answers <bool>: the
//                                            websocket role exists and a required runtime reported in the last 15 seconds
//   {"reverb": "<name>", "gateway": "<url>", "peer": "<address>", "reverb_address": "<address>", "ca": "<file>"}
//                                            joins the nested Reverb with the app's key and subscribes to a private channel
//                                            signed with the app's stored secret: Reverb serves the app with the credentials
//                                            the Gateway stored only when the subscription holds
//
// One JSON line on stdout. No secret leaves this program: it prints facts only.
use App\Infrastructure\AgentView\StreamWebSocketClient;
use App\Infrastructure\AgentView\WebSocketEndpoint;
use Illuminate\Contracts\Console\Kernel;
use Illuminate\Support\Facades\Crypt;
use Illuminate\Support\Facades\DB;

require __DIR__.'/../../apps/gateway/vendor/autoload.php';
$app = require __DIR__.'/../../apps/gateway/bootstrap/app.php';
$app->make(Kernel::class)->bootstrap();
$input = json_decode(stream_get_contents(STDIN), true, flags: JSON_THROW_ON_ERROR);

$result = match (true) {
    isset($input['registry']) => factsRegistry(),
    isset($input['app']) => factsApp((string) $input['app']),
    isset($input['operation']) => factsOperation((int) $input['operation']),
    array_key_exists('serving', $input) => factsServing((bool) $input['serving'], (int) ($input['seconds'] ?? 30)),
    isset($input['reverb']) => factsReverb($input),
    default => throw new InvalidArgumentException('name registry, app, operation, serving or reverb'),
};
echo json_encode($result, JSON_THROW_ON_ERROR | JSON_UNESCAPED_SLASHES), "\n";

function factsRegistry(): array
{
    return [
        'revision' => (int) DB::table('websocket_registry')->where('id', 1)->value('revision'),
        'apps' => DB::table('websocket_apps')->orderBy('name')->pluck('name')->all(),
        'create_operations' => DB::table('operations')->where('kind', 'websocket.app_create')->count(),
        'registry_receipts' => DB::table('websocket_registry_operations')->count(),
    ];
}

function factsApp(string $name): array
{
    $row = DB::table('websocket_apps')->where('name', $name)->first();
    if ($row === null) {
        return ['recorded' => false];
    }
    try {
        $secret = Crypt::decryptString((string) $row->secret);
        $sealed = true;
    } catch (Throwable) {
        $secret = '';
        $sealed = false;
    }

    return ['recorded' => true, 'app_id_length' => strlen((string) $row->app_id), 'key_length' => strlen((string) $row->key),
        'secret_sealed' => $sealed, 'secret_length' => strlen($secret),
        'instance_ids' => DB::table('websocket_app_targets')->where('websocket_app_id', $row->id)->orderBy('instance_id')->pluck('instance_id')->all()];
}

function factsOperation(int $id): array
{
    $row = DB::table('operations')->where('id', $id)->first(['kind', 'status', 'state', 'error_code']);
    if ($row === null) {
        return ['recorded' => false];
    }
    $state = json_decode((string) $row->state, true) ?: [];

    return ['recorded' => true, 'kind' => $row->kind, 'status' => $row->status, 'error_code' => $row->error_code,
        'engine_owner' => $state['engine']['owner'] ?? null, 'swamp_run' => isset($state['swamp_run_id'])];
}

function factsServingNow(): bool
{
    return DB::table('node_roles')->where('role', 'websocket')->exists()
        && DB::table('websocket_runtimes')->where('required', true)
            ->where('reported_at', '>=', DB::raw("datetime('now', '-15 seconds')"))->exists();
}

function factsServing(bool $wanted, int $seconds): array
{
    $deadline = microtime(true) + $seconds;
    do {
        $now = factsServingNow();
        if ($now === $wanted) {
            break;
        }
        usleep(500_000);
    } while (microtime(true) < $deadline);

    return ['serving' => $now];
}

function factsRealtimeHost(string $gateway, string $peer, string $ca): string
{
    $curl = curl_init($gateway.'/api/v1/realtime');
    curl_setopt_array($curl, [CURLOPT_RETURNTRANSFER => true, CURLOPT_CAINFO => $ca, CURLOPT_PROXY => '', CURLOPT_INTERFACE => $peer,
        CURLOPT_HTTPHEADER => ['Accept: application/json'], CURLOPT_TIMEOUT => 10]);
    $reply = curl_exec($curl);
    if (curl_getinfo($curl, CURLINFO_RESPONSE_CODE) !== 200 || ! is_string($reply)) {
        throw new RuntimeException('the Gateway did not answer realtime');
    }

    return (string) parse_url(json_decode($reply, true, flags: JSON_THROW_ON_ERROR)['data']['url'], PHP_URL_HOST);
}

function factsReverb(array $input): array
{
    $row = DB::table('websocket_apps')->where('name', (string) $input['reverb'])->first();
    if ($row === null) {
        return ['recorded' => false, 'connected' => false, 'subscribed' => false];
    }
    $secret = Crypt::decryptString((string) $row->secret);
    $host = factsRealtimeHost((string) $input['gateway'], (string) $input['peer'], (string) $input['ca']);
    $channel = 'private-orbit-proof';
    $ws = new StreamWebSocketClient;
    $ws->connect(new WebSocketEndpoint((string) $input['reverb_address'], 443, $host,
        '/app/'.rawurlencode((string) $row->key).'?protocol=7&client=orbit-proof&version=1', (string) $input['ca']), 10);
    $facts = ['recorded' => true, 'connected' => false, 'subscribed' => false, 'error_code' => null];
    $deadline = microtime(true) + 10;
    while ($ws->isConnected() && microtime(true) < $deadline && ! $facts['subscribed']) {
        foreach ($ws->receive(0.2) as $frame) {
            $event = $frame['event'] ?? null;
            $data = is_string($frame['data'] ?? null) ? json_decode($frame['data'], true) : ($frame['data'] ?? null);
            if ($event === 'pusher:connection_established') {
                $facts['connected'] = true;
                $signature = hash_hmac('sha256', $data['socket_id'].':'.$channel, $secret);
                $ws->send(['event' => 'pusher:subscribe', 'data' => ['channel' => $channel, 'auth' => $row->key.':'.$signature]]);
            } elseif ($event === 'pusher_internal:subscription_succeeded') {
                $facts['subscribed'] = true;
            } elseif ($event === 'pusher:error') {
                $facts['error_code'] = is_array($data) ? ($data['code'] ?? null) : null;
                break 2;
            }
        }
    }
    $ws->close();

    return $facts;
}
