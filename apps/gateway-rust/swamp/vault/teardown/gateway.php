<?php

declare(strict_types=1);

use App\Domain\Broadcasting\RecordBroadcast;
use App\Domain\Extensions\ExtensionStore;
use App\Infrastructure\Engine\RustFirewallNotices;
use App\Models\Node;
use App\Models\Operation;
use App\Models\Setting;
use Illuminate\Contracts\Console\Kernel as ConsoleKernel;
use Illuminate\Contracts\Http\Kernel;
use Illuminate\Http\Request;
use Illuminate\Support\Facades\DB;
use Orbit\Extensions\Vault\Domain\VaultConfiguration;
use Orbit\Extensions\Vault\Domain\VaultCredentials;
use Orbit\Extensions\Vault\Domain\VaultSettings;
use Orbit\Extensions\Vault\Models\VaultItem;

[, $checkout, $owner] = $argv;
chdir($checkout);
require 'vendor/autoload.php';
$app = require 'bootstrap/app.php';
$app->make(ConsoleKernel::class)->bootstrap();
set_exception_handler(static function (Throwable $exception): never {
    fwrite(STDERR, 'Vault proof failed at line '.$exception->getLine().' ('.$exception::class.")\n");
    exit(1);
});

$node = Node::withoutEvents(fn () => Node::query()->create([
    'name' => 'vault-proof', 'wireguard_ip' => '127.0.0.1', 'public_ssh_host' => '127.0.0.1', 'status' => 'active', 'platform' => 'linux', 'user' => 'orbit',
]));
$node->roles()->create(['role' => 'gateway', 'status' => 'active']);
app(ExtensionStore::class)->set('vault', true);
$settings = app(VaultSettings::class);
$settings->put(new VaultConfiguration(new VaultCredentials('https://vault.invalid', 'fixture-id', 'fixture-secret', 'fixture-password', 'fixture-device'),
    'fixture@example.invalid', 'org-id', 'Fixture Organization', 'collection-id', 'Fixture Collection'));
$settings->recordSuccess(now()->toImmutable());
$settings->recordVerified(now()->toImmutable());
$settings->recordError('vault.fixture_error', 'Synthetic previous error');
VaultItem::query()->create([
    'source' => 'fixture/source', 'cipher_id' => 'fixture-item', 'revision_date' => '2026-01-01T00:00:00Z', 'fingerprint' => str_repeat('a', 64),
]);

$notices = [];
$app['events']->listen(RecordBroadcast::class, static function (RecordBroadcast $event) use (&$notices): void {
    if (($event->data['kind'] ?? null) === 'vault.teardown') {
        $notices[] = [$event->channel, $event->data['status']];
    }
});
$kernel = $app->make(Kernel::class);
function callApi(Kernel $kernel, string $method, string $url, ?string $body = null): array
{
    $headers = ['REMOTE_ADDR' => '127.0.0.1', 'HTTP_ACCEPT' => 'application/json'];
    if ($body !== null) {
        $headers['HTTP_IDEMPOTENCY_KEY'] = 'vault-retention-proof';
        $headers['CONTENT_TYPE'] = 'application/json';
    }
    $request = Request::create($url, $method, server: $headers, content: $body);
    $response = $kernel->handle($request);
    $kernel->terminate($request, $response);

    return [$response->getStatusCode(), json_decode($response->getContent(), true, flags: JSON_THROW_ON_ERROR)];
}

$path = '/api/v1/vault';
[$admit, $body] = callApi($kernel, 'DELETE', $path, '{"keep_items":true}');
if ($admit !== 202) {
    throw new RuntimeException('Unexpected admission '.$admit.' '.($body['error']['code'] ?? ''));
}
$id = $body['data']['id'];
if ($owner === 'rust') {
    app(RustFirewallNotices::class)->relay();
}
$admissionNotices = $notices;
[$replay, $again] = callApi($kernel, 'DELETE', $path, '{"keep_items":true}');
[$conflict, $different] = callApi($kernel, 'DELETE', $path, '{"keep_items":false}');
[$read, $compact] = callApi($kernel, 'GET', "/api/v1/operations/$id");
$operation = Operation::query()->findOrFail($id);
$observed = [
    'admission' => $admit,
    'replay' => $replay,
    'replayed_same_operation' => ($again['data']['id'] ?? null) === $id,
    'conflict' => $conflict,
    'conflict_code' => $different['error']['code'] ?? null,
    'read' => $read,
    'status' => $body['data']['status'],
    'result' => $compact['data']['result'] ?? null,
    'version' => $operation->operation_version,
    'operations' => Operation::query()->count(),
    'vault_items' => VaultItem::query()->count(),
    'vault_settings' => Setting::query()->where('key', 'like', 'vault.%')->count(),
    'native_run_absent' => ($body['data']['run_id'] ?? null) === null,
    'pending_notices' => DB::table('rust_firewall_notices')->count(),
    'notices' => $admissionNotices,
];
echo json_encode($observed, JSON_THROW_ON_ERROR);
