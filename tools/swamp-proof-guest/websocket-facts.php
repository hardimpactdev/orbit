<?php

declare(strict_types=1);

// Test support only. Runs inside the nested Gateway, never installed in a release (swamp/proof/runner/steps.py `websocket_facts`).
//
// Reads what the WebSocket registry really holds and whether the nested fleet's Reverb serves an app. One JSON document on stdin:
//
//   {"registry": true}                       the registry revision, the app names and the count of websocket.app_create Operations
//   {"app": "<name>", "since": <generation>?} one app as the Gateway stores it (with since, also generation_delta): whether it is recorded, its app ID, key and secret
//                                            shapes (lengths, never values) and whether its secret is sealed with APP_KEY
//   {"operation": <id>}                      who ran one Operation: its kind, status, error code and engine owner, read from the
//                                            Gateway's own record (the API reply has no state)
//   {"serving": <bool>, "seconds": <n>}      waits up to n seconds until the Gateway's no-runtime rule answers <bool>: the
//                                            websocket role exists and a required runtime reported in the last 15 seconds
//                                            ("within": <m> narrows that to a report in the last m seconds)
//   {"reverb": "<name>", "gateway": "<url>", "peer": "<address>", "reverb_address": "<address>", "ca": "<file>"}
//                                            joins the nested Reverb with the app's key and subscribes to a private channel
//                                            signed with the app's stored secret: Reverb serves the app with the credentials
//                                            the Gateway stored only when the subscription holds
//   {"reverb_key": "<key>", "gateway", "peer", "reverb_address", "ca"}
//                                            joins the nested Reverb with that app key only: whether Reverb accepts it, or the
//                                            pusher:error code it answers (4001 for an app it does not serve)
//   {"hold": "<name>", "file": "<path>", "gateway", "peer", "reverb_address", "ca"}
//                                            holds a socket subscribed as above until it ends, appending JSON lines to <path>:
//                                            {"event":"subscribed"} once the subscription holds (and <path>.ready), then
//                                            {"event":"closed","code":<WebSocket close code>} or {"event":"ended"}. It runs until
//                                            Reverb closes it or it is killed (swamp/proof/runner/steps.py `websocket_hold`).
//                                            It reads the app's secret once, at the start, and keeps it in memory only. On a
//                                            4201 close (credentials rotated) it joins again with the same key and subscribes
//                                            with a signature of that old secret, and appends {"event":"old_secret","refused":
//                                            <bool>} before the closed line.
//   {"env": {"instance": <id>, "app": "<name>"}}
//                                            whether the Instance's stored REVERB_* values match the app as the Gateway stores
//                                            it now: booleans only, no value leaves this program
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
    isset($input['app']) => factsApp((string) $input['app'], isset($input['since']) ? (int) $input['since'] : null),
    isset($input['operation']) => factsOperation((int) $input['operation']),
    array_key_exists('serving', $input) => factsServing((bool) $input['serving'], (int) ($input['seconds'] ?? 30), (int) ($input['within'] ?? 15)),
    isset($input['reverb']) => factsReverb($input),
    isset($input['reverb_key']) => factsReverbKey($input),
    isset($input['hold']) => factsHold($input),
    isset($input['env']) => factsEnv((int) $input['env']['instance'], (string) $input['env']['app']),
    default => throw new InvalidArgumentException('name registry, app, operation, serving, reverb, reverb_key, hold or env'),
};
echo json_encode($result, JSON_THROW_ON_ERROR | JSON_UNESCAPED_SLASHES), "\n";

function factsRegistry(): array
{
    return [
        'revision' => (int) DB::table('websocket_registry')->where('id', 1)->value('revision'),
        'apps' => DB::table('websocket_apps')->orderBy('name')->pluck('name')->all(),
        'create_operations' => DB::table('operations')->where('kind', 'websocket.app_create')->count(),
        'destroy_operations' => DB::table('operations')->where('kind', 'websocket.app_destroy')->count(),
        'rotate_operations' => DB::table('operations')->where('kind', 'websocket.app_rotate')->count(),
        'sync_operations' => DB::table('operations')->where('kind', 'websocket.sync')->count(),
        'registry_receipts' => DB::table('websocket_registry_operations')->count(),
    ];
}

function factsApp(string $name, ?int $since = null): array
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

    // The app ID and key are public (every create and destroy reply holds them); the secret never leaves this program.
    return ['recorded' => true, 'app_id' => (string) $row->app_id, 'key' => (string) $row->key,
        'credential_generation' => (int) $row->credential_generation,
        'generation_delta' => $since === null ? null : (int) $row->credential_generation - $since,
        'app_id_length' => strlen((string) $row->app_id), 'key_length' => strlen((string) $row->key),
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

function factsServingNow(int $within = 15): bool
{
    return DB::table('node_roles')->where('role', 'websocket')->exists()
        && DB::table('websocket_runtimes')->where('required', true)
            ->where('reported_at', '>=', DB::raw("datetime('now', '-".max(1, $within)." seconds')"))->exists();
}

/** Waits until the no-runtime rule answers $wanted; with $within below 15 a serving answer needs a report that recent. */
function factsServing(bool $wanted, int $seconds, int $within = 15): array
{
    $deadline = microtime(true) + $seconds;
    do {
        $now = factsServingNow($within);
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

function factsEndpoint(array $input, string $key): WebSocketEndpoint
{
    $host = factsRealtimeHost((string) $input['gateway'], (string) $input['peer'], (string) $input['ca']);

    return new WebSocketEndpoint((string) $input['reverb_address'], 443, $host,
        '/app/'.rawurlencode($key).'?protocol=7&client=orbit-proof&version=1', (string) $input['ca']);
}

function factsReverbKey(array $input): array
{
    $ws = new StreamWebSocketClient;
    $ws->connect(factsEndpoint($input, (string) $input['reverb_key']), 10);
    $facts = ['connected' => false, 'error_code' => null];
    $deadline = microtime(true) + 10;
    while ($ws->isConnected() && microtime(true) < $deadline) {
        foreach ($ws->receive(0.2) as $frame) {
            $event = $frame['event'] ?? null;
            $data = is_string($frame['data'] ?? null) ? json_decode($frame['data'], true) : ($frame['data'] ?? null);
            if ($event === 'pusher:connection_established') {
                $facts['connected'] = true;
                break 2;
            }
            if ($event === 'pusher:error') {
                $facts['error_code'] = is_array($data) ? ($data['code'] ?? null) : null;
                break 2;
            }
        }
    }
    $ws->close();

    return $facts;
}

/** Appends one JSON line to the hold file. */
function factsHoldLine(string $file, array $line): void
{
    file_put_contents($file, json_encode($line, JSON_THROW_ON_ERROR)."\n", FILE_APPEND | LOCK_EX);
}

function factsHold(array $input): array
{
    $file = (string) $input['file'];
    $row = DB::table('websocket_apps')->where('name', (string) $input['hold'])->first();
    if ($row === null) {
        throw new RuntimeException('no app '.$input['hold']);
    }
    $secret = Crypt::decryptString((string) $row->secret);
    $channel = 'private-orbit-proof-hold';
    $ws = new StreamWebSocketClient;
    $ws->connect(factsEndpoint($input, (string) $row->key), 10);
    $deadline = microtime(true) + 15;
    $subscribed = false;
    while (! $subscribed && $ws->isConnected() && microtime(true) < $deadline) {
        foreach ($ws->receive(0.2) as $frame) {
            $event = $frame['event'] ?? null;
            if ($event === 'pusher:connection_established') {
                $socket = json_decode($frame['data'], true, flags: JSON_THROW_ON_ERROR)['socket_id'];
                $ws->send(['event' => 'pusher:subscribe', 'data' => ['channel' => $channel,
                    'auth' => $row->key.':'.hash_hmac('sha256', $socket.':'.$channel, $secret)]]);
            } elseif ($event === 'pusher_internal:subscription_succeeded') {
                $subscribed = true;
            }
        }
    }
    if (! $subscribed) {
        throw new RuntimeException('the hold did not subscribe');
    }
    factsHoldLine($file, ['event' => 'subscribed']);
    touch($file.'.ready');
    // The client keeps a close frame's code to itself, so read the raw frames from here on. Server frames are unmasked.
    $stream = (fn () => $this->stream)->call($ws);
    $buffer = (string) (fn () => $this->buffer)->call($ws);
    $pong = fn (string $payload) => $this->writeFrame(0xA, $payload);
    while (is_resource($stream)) {
        $read = [$stream];
        $write = $except = null;
        if (@stream_select($read, $write, $except, 1) > 0) {
            $chunk = @fread($stream, 65_536);
            if ($chunk === false || ($chunk === '' && feof($stream))) {
                break;
            }
            $buffer .= $chunk;
        }
        while (strlen($buffer) >= 2) {
            $opcode = ord($buffer[0]) & 0x0F;
            $length = ord($buffer[1]) & 0x7F;
            $offset = 2;
            if ($length === 126) {
                if (strlen($buffer) < 4) {
                    break;
                }
                $length = unpack('n', substr($buffer, 2, 2))[1];
                $offset = 4;
            } elseif ($length === 127) {
                if (strlen($buffer) < 10) {
                    break;
                }
                $length = unpack('J', substr($buffer, 2, 8))[1];
                $offset = 10;
            }
            if (strlen($buffer) < $offset + $length) {
                break;
            }
            $payload = substr($buffer, $offset, $length);
            $buffer = substr($buffer, $offset + $length);
            if ($opcode === 0x8) {
                $code = strlen($payload) >= 2 ? unpack('n', $payload)[1] : null;
                if ($code === 4201) {
                    factsHoldLine($file, ['event' => 'old_secret', 'refused' => factsOldSecretRefused($input, (string) $row->key, $secret)]);
                }
                factsHoldLine($file, ['event' => 'closed', 'code' => $code]);

                return ['held' => true];
            }
            if ($opcode === 0x9) {
                $pong->call($ws, $payload);
            } elseif ($opcode === 0x1 && (json_decode($payload, true)['event'] ?? null) === 'pusher:ping') {
                $ws->send(['event' => 'pusher:pong', 'data' => (object) []]);
            }
        }
    }
    factsHoldLine($file, ['event' => 'ended']);

    return ['held' => true];
}

/** Joins again with the key and subscribes with a signature of the secret the hold read before the rotation. */
function factsOldSecretRefused(array $input, string $key, string $oldSecret): ?bool
{
    $channel = 'private-orbit-proof-hold';
    $ws = new StreamWebSocketClient;
    $ws->connect(factsEndpoint($input, $key), 10);
    $deadline = microtime(true) + 10;
    while ($ws->isConnected() && microtime(true) < $deadline) {
        foreach ($ws->receive(0.2) as $frame) {
            $event = $frame['event'] ?? null;
            if ($event === 'pusher:connection_established') {
                $socket = json_decode($frame['data'], true, flags: JSON_THROW_ON_ERROR)['socket_id'];
                $ws->send(['event' => 'pusher:subscribe', 'data' => ['channel' => $channel,
                    'auth' => $key.':'.hash_hmac('sha256', $socket.':'.$channel, $oldSecret)]]);
            } elseif ($event === 'pusher_internal:subscription_succeeded') {
                $ws->close();

                return false;
            } elseif ($event === 'pusher:error' || $event === 'pusher:subscription_error') {
                $ws->close();

                return true;
            }
        }
    }
    $ws->close();

    return null;
}

function factsEnv(int $instance, string $name): array
{
    $app = DB::table('websocket_apps')->where('name', $name)->first();
    $values = [];
    foreach (DB::table('instance_environment_values')->where('instance_id', $instance)
        ->whereIn('env_key', ['REVERB_APP_ID', 'REVERB_APP_KEY', 'REVERB_APP_SECRET'])->get() as $row) {
        try {
            $values[$row->env_key] = Crypt::decryptString((string) $row->env_value);
        } catch (Throwable) {
            $values[$row->env_key] = null;
        }
    }
    $secret = $app === null ? null : Crypt::decryptString((string) $app->secret);

    return ['keys_present' => count($values) === 3,
        'app_id_matches' => $app !== null && ($values['REVERB_APP_ID'] ?? null) === (string) $app->app_id,
        'key_matches' => $app !== null && ($values['REVERB_APP_KEY'] ?? null) === (string) $app->key,
        'secret_matches_app' => $secret !== null && isset($values['REVERB_APP_SECRET']) && hash_equals($secret, (string) $values['REVERB_APP_SECRET'])];
}
