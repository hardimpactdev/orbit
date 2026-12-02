<?php

declare(strict_types=1);

use App\Domain\Engine\RustLocalOperation;
use App\Domain\Extensions\ExtensionStore;
use App\Models\DatabaseConnection;
use App\Models\Node;
use App\Models\Operation;
use App\Models\Setting;
use Illuminate\Contracts\Console\Kernel;
use Illuminate\Http\Client\Response;
use Illuminate\Support\Facades\Http;
use Illuminate\Support\Facades\Process;
use Orbit\Extensions\Vault\Domain\VaultSettings;
use Orbit\Extensions\Vault\Models\VaultItem;

function verify(bool $condition, string $phase): void
{
    if (! $condition) {
        fwrite(STDERR, "vault fixture: {$phase}\n");
        exit(1);
    }
}

function api(string $base, string $path, string $method = 'GET', array $body = []): Response
{
    $request = Http::acceptJson()->withoutRedirecting()->timeout(6)->withOptions(['verify' => "$base/root.pem", 'proxy' => '']);
    if ($method !== 'GET') {
        $request = $request->withHeader('Idempotency-Key', "vault-pair-{$method}")
            ->withBody(json_encode((object) $body, JSON_THROW_ON_ERROR), 'application/json');
    }

    return $request->send($method, 'https://127.0.0.2:18443/api/v1/'.$path);
}

function awaitOperation(string $base, int $id, bool $rust): Response
{
    for ($i = 0; $i < 90; $i++) {
        $operation = Operation::query()->findOrFail($id);
        verify(RustLocalOperation::owns($operation) === $rust, 'worker-selection');
        if ($operation->status->terminal()) {
            return api($base, 'operations/'.$id);
        }
        if (! $rust) {
            app()->call([new App\Jobs\Operations\ReconcileSwampOperations, 'handle']);
        }
        sleep(1);
    }
    return api($base, 'operations/'.$id);
}

function bw(string $base, array $arguments, #[SensitiveParameter] array $environment): string
{
    $result = Process::timeout(12)->env($environment)->run(["$base/bitwarden/node_modules/.bin/bw", ...$arguments]);
    verify($result->successful(), 'independent-bitwarden-read');

    return $result->output();
}

function readInventory(string $base, #[SensitiveParameter] array $account): array
{
    $folder = "$base/observer-bw";
    if (! is_dir($folder)) {
        mkdir($folder, 0700);
    }
    $configuration = ['BITWARDENCLI_APPDATA_DIR' => $folder, 'BW_NOINTERACTION' => 'true', 'NODE_EXTRA_CA_CERTS' => "$base/root.pem",
        'HTTPS_PROXY' => false, 'HTTP_PROXY' => false, 'ALL_PROXY' => false];
    bw($base, ['config', 'server', 'https://vault-proof.orbit'], $configuration);
    bw($base, ['login', '--apikey'], [...$configuration, 'BW_CLIENTID' => $account['client_id'], 'BW_CLIENTSECRET' => $account['client_secret']]);
    $session = trim(bw($base, ['unlock', '--passwordenv', 'BW_PASSWORD', '--raw'], [...$configuration, 'BW_PASSWORD' => $account['master_password']]));
    $configuration['BW_SESSION'] = $session;
    try {
        bw($base, ['sync'], $configuration);
        $collections = json_decode(bw($base, ['list', 'collections'], $configuration), true, flags: JSON_THROW_ON_ERROR);
        $collection = array_values(array_filter($collections, fn ($row): bool => $row['name'] === $account['collection']));
        verify(count($collection) === 1, 'independent-private-collection');
        $scope = ['--organizationid', $collection[0]['organizationId'], '--collectionid', $collection[0]['id']];

        return [json_decode(bw($base, ['list', 'items', ...$scope], $configuration), true, flags: JSON_THROW_ON_ERROR),
            json_decode(bw($base, ['list', 'items', '--trash', ...$scope], $configuration), true, flags: JSON_THROW_ON_ERROR)];
    } finally {
        bw($base, ['logout'], $configuration);
    }
}

try {
    $base = realpath($argv[1] ?? '');
    $owner = $argv[2] ?? '';
    verify(is_string($base) && str_starts_with($base, '/home/orbit/') && getenv('DB_DATABASE') === "$base/gateway.sqlite"
        && in_array($owner, ['stock-php', 'rust', 'seed'], true), 'disposable-store');
    require 'vendor/autoload.php';
    $app = require 'bootstrap/app.php';
    $app->make(Kernel::class)->bootstrap();
    if ($owner === 'seed') {
        $gateway = Node::withoutEvents(fn (): Node => Node::query()->create([
            'name' => 'gateway', 'wireguard_ip' => '127.0.0.1', 'status' => 'active', 'platform' => 'linux',
            'architecture' => 'x86_64', 'public_ssh_host' => '127.0.0.1', 'user' => 'orbit',
        ]));
        foreach (['gateway', 'swamp', 'vpn'] as $role) {
            $gateway->roles()->create(['role' => $role, 'status' => 'active']);
        }
        app(ExtensionStore::class)->set('vault', true);
        exit;
    }
    $gateway = Node::query()->where('name', 'gateway')->where('wireguard_ip', '127.0.0.1')->sole();
    verify(app(VaultSettings::class)->configuration() === null && VaultItem::query()->count() === 0, 'initial-empty-ledger');
    $account = json_decode((string) file_get_contents("$base/credentials.json"), true, flags: JSON_THROW_ON_ERROR);
    verify(readInventory($base, $account) === [[], []], 'initial-empty-collection');
    $setup = api($base, 'vault', 'PUT', ['url' => 'https://vault-proof.orbit', ...array_intersect_key($account, array_flip(['client_id', 'client_secret', 'master_password', 'organization', 'collection']))]);
    $setupId = $setup->json('data.id');
    verify($setup->status() === 202 && is_int($setupId), 'ordinary-setup-admission');
    $settledSetup = awaitOperation($base, $setupId, $owner === 'rust');
    verify($settledSetup->json('data.status') === 'succeeded' && $settledSetup->json('data.result.data.backend') === 'configured', 'ordinary-setup-terminal');
    verify(app(VaultSettings::class)->configuration()?->collectionName === $account['collection']
        && readInventory($base, $account) === [[], []], 'setup-probe-confirmed-absent');

    $password = bin2hex(random_bytes(24));
    $database = DatabaseConnection::query()->create(['slug' => 'vault-proof-database', 'driver' => 'pgsql', 'host' => 'proof-database.orbit',
        'database' => 'proof', 'port' => 5432, 'username' => 'proof', 'password' => $password]);
    $sync = api($base, 'vault/sync', 'POST');
    $syncId = $sync->json('data.id');
    verify($sync->status() === 202 && is_int($syncId), 'ordinary-sync-admission');
    $settledSync = awaitOperation($base, $syncId, $owner === 'rust');
    [$items, $trash] = readInventory($base, $account);
    $marker = 'database-connection:'.$database->id;
    $ledger = VaultItem::query()->sole();
    verify($settledSync->json('data.status') === 'succeeded' && $settledSync->json('data.result.data.backend') === 'synced'
        && $ledger->source === $marker && count($items) === 1 && $trash === [], 'ordinary-sync-terminal');
    $fields = array_column($items[0]['fields'], 'value', 'name');
    verify($items[0]['id'] === $ledger->cipher_id && $fields['orbit.source'] === $marker && $fields['username'] === 'proof'
        && $fields['password'] === $password && app(VaultSettings::class)->lastVerifiedAt() !== null, 'independent-database-cipher');
    foreach ([$account['client_secret'], $account['master_password'], $password] as $private) {
        foreach ([$setup, $settledSetup, $sync, $settledSync] as $response) {
            verify(! str_contains($response->body(), $private), 'no-private-result-fields');
        }
    }
    verify(! Operation::query()->where('lock_key', 'vault:'.$gateway->id)->exists()
        && ! Setting::query()->where('key', 'like', 'vault.operation.%')->exists(), 'vault-fence-released');
    echo json_encode(['owner' => $owner, 'setup_run' => Operation::query()->findOrFail($setupId)->state['swamp_run_id'],
        'sync_run' => Operation::query()->findOrFail($syncId)->state['swamp_run_id'], 'setup' => 'configured', 'sync' => 'synced',
        'probe_leftovers' => 0, 'verified_database_items' => 1, 'released' => true], JSON_THROW_ON_ERROR).PHP_EOL;
} catch (Throwable) {
    fwrite(STDERR, "vault fixture: unexpected-fixture-failure\n");
    exit(1);
}
