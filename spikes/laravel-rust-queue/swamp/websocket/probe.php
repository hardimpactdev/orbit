<?php

declare(strict_types=1);

use App\Models\WebSocketApp;
use GuzzleHttp\Client;
use Illuminate\Contracts\Console\Kernel;
use Pusher\Pusher;

require 'vendor/autoload.php';
$app = require 'bootstrap/app.php';
$app->make(Kernel::class)->bootstrap();

function check(bool $condition, string $message): void
{
    if (! $condition) {
        throw new RuntimeException($message);
    }
}

function signedEvent(Client $client, #[SensitiveParameter] WebSocketApp $app): int
{
    $path = '/apps/'.$app->app_id.'/events';
    $body = '{"name":"proof","channels":["proof"],"data":"{}"}';
    $query = Pusher::build_auth_query_params($app->key, $app->secret, 'POST', $path, ['body_md5' => md5($body)]);

    try {
        return $client->post('http://10.232.0.2:18080'.$path, ['query' => $query, 'body' => $body,
            'headers' => ['Content-Type' => 'application/json']])->getStatusCode();
    } catch (Throwable) {
        throw new RuntimeException('Signed fixture request could not reach Reverb.');
    }
}

[$script, $dir, $backend, $operation] = $argv;
$client = new Client(['base_uri' => 'https://gateway.orbit/api/v1/', 'verify' => "$dir/ca/root.pem",
    'proxy' => '', 'http_errors' => false, 'timeout' => 5, 'headers' => ['Accept' => 'application/json']]);
$name = basename($dir);
$before = WebSocketApp::query()->where('name', $name)->firstOrFail();
$runtime = Illuminate\Support\Facades\DB::table('websocket_runtimes');
$boot = $runtime->value('boot_id');
$revision = (int) $runtime->value('applied_revision');
check(signedEvent($client, $before) === 200, 'Seeded credential was refused before admission.');
[$method, $path, $options] = match ($operation) {
    'sync' => ['POST', 'websocket-sync', []],
    'app_create' => ['POST', 'websocket-apps', ['json' => ['name' => 'added-'.$name]]],
    'app_destroy' => ['DELETE', 'websocket-apps/'.$name, []],
    'app_rotate' => ['POST', 'websocket-apps/'.$name.'/rotate', []],
};
$options['headers'] = ['Idempotency-Key' => $name];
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
$deadline = hrtime(true) + 35_000_000_000;
do {
    $show = $client->get('operations/'.$id);
    $terminal = json_decode((string) $show->getBody(), true)['data'] ?? [];
    if (! in_array($terminal['status'] ?? null, ['queued', 'running'], true)) {
        break;
    }
    usleep(200_000);
} while (hrtime(true) < $deadline);
check(($terminal['status'] ?? null) === 'succeeded' && $terminal['result']['data']['backend'] === 'applied',
    'Reverb did not confirm the admitted revision.');
check($runtime->value('boot_id') === $boot && (int) $runtime->value('applied_revision') === $revision + (int) ($operation !== 'sync'),
    'Reverb restarted or applied an unexpected revision.');
$oldStatus = signedEvent($client, $before);
$newStatus = null;
if (in_array($operation, ['app_create', 'app_rotate'], true)) {
    $after = WebSocketApp::query()->where('name', $operation === 'app_create' ? 'added-'.$name : $name)->firstOrFail();
    $newStatus = signedEvent($client, $after);
    check($newStatus === 200, 'New credential was refused.');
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
echo json_encode(['kind' => $kind, 'http' => 202, 'replay' => true, 'terminal' => $terminal['status'],
    'backend' => $terminal['result']['data']['backend'], 'same_runtime' => true,
    'revision_delta' => (int) ($operation !== 'sync'), 'old_event_status' => $oldStatus, 'new_event_status' => $newStatus], JSON_THROW_ON_ERROR)."\n";
