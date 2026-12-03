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

final class VaultFixtureFailure extends RuntimeException {}

function verify(bool $condition, string $phase): void
{
    if (! $condition) {
        throw new VaultFixtureFailure($phase);
    }
}

function api(string $base, string $path, string $method = 'GET', array $body = [], ?string $key = null): Response
{
    $request = Http::acceptJson()->withoutRedirecting()->timeout(6)->withOptions(['verify' => "$base/root.pem", 'proxy' => '']);
    if ($method !== 'GET') {
        $request = $request->withHeader('Idempotency-Key', $key ?? "vault-pair-{$method}")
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
    $result = Process::timeout(20)->env($environment)->run(["$base/bitwarden/node_modules/.bin/bw", ...$arguments]);
    $command = $arguments[0];
    $safe = in_array($command, ['config', 'login', 'unlock', 'sync', 'list', 'logout'], true) ? $command : 'command';
    verify($result->successful(), 'independent-bitwarden-'.$safe);

    return $result->output();
}

function openObserver(string $base, #[SensitiveParameter] array $account): array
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
    verify($session !== '', 'independent-bitwarden-session');

    return [...$configuration, 'BW_SESSION' => $session];
}

function readInventory(string $base, string $collectionName, #[SensitiveParameter] array $configuration): array
{
    bw($base, ['sync'], $configuration);
    $collections = json_decode(bw($base, ['list', 'collections'], $configuration), true, flags: JSON_THROW_ON_ERROR);
    $collection = array_values(array_filter($collections, fn ($row): bool => $row['name'] === $collectionName));
    verify(count($collection) === 1, 'independent-private-collection');
    $scope = ['--organizationid', $collection[0]['organizationId'], '--collectionid', $collection[0]['id']];

    return [json_decode(bw($base, ['list', 'items', ...$scope], $configuration), true, flags: JSON_THROW_ON_ERROR),
        json_decode(bw($base, ['list', 'items', '--trash', ...$scope], $configuration), true, flags: JSON_THROW_ON_ERROR)];
}

/** Exercise a CLI failure before the write reaches the disposable Vaultwarden. */
function refuseCreate(string $base, string $path, string $method, string $effect, string $error, #[SensitiveParameter] array $body = []): array
{
    touch("$base/refuse-cipher-create");
    $admission = api($base, $path, $method, $body, 'vault-refuse-'.$effect);
    $id = $admission->json('data.id');
    verify($admission->status() === 202 && is_int($id), 'ordinary-fault-admission');
    $settled = awaitOperation($base, $id, true);
    $operation = Operation::query()->findOrFail($id);
    verify($settled->json('data.status') === 'failed' && $operation->error_code === $error
        && $operation->state['engine']['vault_effects'][$effect]['phase'] === 'not_applied'
        && is_file("$base/cipher-create-refused") && ! is_file("$base/refuse-cipher-create")
        && $operation->lock_key === null && VaultItem::query()->count() === 0, 'cipher-create-definite-failure');
    unlink("$base/cipher-create-refused");

    return [$operation->state['swamp_run_id'], $admission, $settled];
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
    $observer = openObserver($base, $account);
    $observe = static fn (): array => readInventory($base, $account['collection'], $observer);
    verify($observe() === [[], []], 'initial-empty-collection');
    $setupBody = ['url' => 'https://vault-proof.orbit', ...array_intersect_key($account, array_flip(['client_id', 'client_secret', 'master_password', 'organization', 'collection']))];
    $faultRuns = [];
    $faultResponses = [];
    if ($owner === 'rust') {
        [$faultRuns['setup'], $fault, $settledFault] = refuseCreate($base, 'vault', 'PUT', 'probe-create', 'vault.setup_failed', $setupBody);
        array_push($faultResponses, $fault, $settledFault);
        verify(app(VaultSettings::class)->configuration() === null && $observe() === [[], []], 'failed-setup-unchanged');
    }
    $setup = api($base, 'vault', 'PUT', $setupBody);
    $setupId = $setup->json('data.id');
    verify($setup->status() === 202 && is_int($setupId), 'ordinary-setup-admission');
    $settledSetup = awaitOperation($base, $setupId, $owner === 'rust');
    verify($settledSetup->json('data.status') === 'succeeded' && $settledSetup->json('data.result.data.backend') === 'configured', 'ordinary-setup-terminal');
    verify(app(VaultSettings::class)->configuration()?->collectionName === $account['collection']
        && $observe() === [[], []], 'setup-probe-confirmed-absent');

    $password = bin2hex(random_bytes(24));
    $database = DatabaseConnection::query()->create(['slug' => 'vault-proof-database', 'driver' => 'pgsql', 'host' => 'proof-database.orbit',
        'database' => 'proof', 'port' => 5432, 'username' => 'proof', 'password' => $password]);
    if ($owner === 'rust') {
        [$faultRuns['sync'], $fault, $settledFault] = refuseCreate($base, 'vault/sync', 'POST', 'cipher-create', 'vault.sync_failed');
        array_push($faultResponses, $fault, $settledFault);
        verify($observe() === [[], []], 'failed-sync-unchanged');
    }
    $sync = api($base, 'vault/sync', 'POST');
    $syncId = $sync->json('data.id');
    verify($sync->status() === 202 && is_int($syncId), 'ordinary-sync-admission');
    $settledSync = awaitOperation($base, $syncId, $owner === 'rust');
    [$items, $trash] = $observe();
    $marker = 'database-connection:'.$database->id;
    $ledger = VaultItem::query()->sole();
    verify($settledSync->json('data.status') === 'succeeded' && $settledSync->json('data.result.data.backend') === 'synced'
        && $ledger->source === $marker && count($items) === 1 && $trash === [], 'ordinary-sync-terminal');
    $fields = array_column($items[0]['fields'], 'value', 'name');
    verify($items[0]['id'] === $ledger->cipher_id && $fields['orbit.source'] === $marker && $fields['username'] === 'proof'
        && $fields['password'] === $password && app(VaultSettings::class)->lastVerifiedAt() !== null, 'independent-database-cipher');

    $currentId = $ledger->cipher_id;
    $currentRevision = $ledger->revision_date;
    $rotation = bin2hex(random_bytes(24));
    $database->update(['password' => $rotation]);
    $edit = api($base, 'vault/sync', 'POST', key: 'vault-edit-existing');
    $editId = $edit->json('data.id');
    verify($edit->status() === 202 && is_int($editId), 'ordinary-edit-admission');
    $settledEdit = awaitOperation($base, $editId, $owner === 'rust');
    [$items, $trash] = $observe();
    $ledger = VaultItem::query()->sole();
    verify($settledEdit->json('data.status') === 'succeeded' && $ledger->source === $marker && $ledger->cipher_id === $currentId
        && $ledger->revision_date !== $currentRevision && count($items) === 1 && $items[0]['id'] === $currentId && $trash === []
        && array_column($items[0]['fields'], 'value', 'name')['password'] === $rotation, 'existing-cipher-edited');

    bw($base, ['delete', 'item', $currentId], $observer);
    [$items, $trash] = $observe();
    verify($items === [] && count($trash) === 1 && $trash[0]['id'] === $currentId, 'recorded-cipher-trashed');
    $replace = api($base, 'vault/sync', 'POST', key: 'vault-replace-trashed');
    $replaceId = $replace->json('data.id');
    verify($replace->status() === 202 && is_int($replaceId), 'ordinary-replace-admission');
    $settledReplace = awaitOperation($base, $replaceId, $owner === 'rust');
    [$items, $trash] = $observe();
    verify($settledReplace->json('data.status') === 'succeeded', 'trashed-replacement-terminal');
    verify(count($items) === 1 && $trash === [], 'trashed-replacement-inventory');
    $ledger = VaultItem::query()->sole();
    $replacementId = $ledger->cipher_id;
    verify($ledger->source === $marker && $replacementId !== $currentId && $items[0]['id'] === $replacementId && array_column($items[0]['fields'], 'value', 'name')['password'] === $rotation,
        'trashed-recorded-cipher-replaced');

    $revision = $ledger->revision_date;
    $ledger->delete();
    $adoptedPassword = bin2hex(random_bytes(24));
    $database->update(['password' => $adoptedPassword]);
    $adopt = api($base, 'vault/sync', 'POST', key: 'vault-adopt-marker');
    $adoptId = $adopt->json('data.id');
    verify($adopt->status() === 202 && is_int($adoptId), 'ordinary-adopt-admission');
    $settledAdopt = awaitOperation($base, $adoptId, $owner === 'rust');
    [$items, $trash] = $observe();
    $ledger = VaultItem::query()->sole();
    verify($settledAdopt->json('data.status') === 'succeeded' && $ledger->source === $marker
        && $ledger->cipher_id === $replacementId && $ledger->revision_date !== $revision
        && count($items) === 1 && $items[0]['id'] === $replacementId && $trash === []
        && array_column($items[0]['fields'], 'value', 'name')['password'] === $adoptedPassword,
        'kept-marker-adopted');

    $database->delete();
    $delete = api($base, 'vault/sync', 'POST', key: 'vault-delete-existing');
    $deleteId = $delete->json('data.id');
    verify($delete->status() === 202 && is_int($deleteId), 'ordinary-delete-admission');
    $settledDelete = awaitOperation($base, $deleteId, $owner === 'rust');
    verify($settledDelete->json('data.status') === 'succeeded' && VaultItem::query()->count() === 0
        && $observe() === [[], []], 'existing-cipher-deleted');

    foreach ([$account['client_secret'], $account['master_password'], $password, $rotation, $adoptedPassword] as $private) {
        foreach ([$setup, $settledSetup, $sync, $settledSync, $edit, $settledEdit, $replace, $settledReplace, $adopt, $settledAdopt, $delete, $settledDelete, ...$faultResponses] as $response) {
            verify(! str_contains($response->body(), $private), 'no-private-result-fields');
        }
    }
    verify(! Operation::query()->where('lock_key', 'vault:'.$gateway->id)->exists()
        && ! Setting::query()->where('key', 'like', 'vault.operation.%')->exists(), 'vault-fence-released');
    bw($base, ['logout'], $observer);
    echo json_encode(['owner' => $owner, 'setup_run' => Operation::query()->findOrFail($setupId)->state['swamp_run_id'],
        'sync_run' => Operation::query()->findOrFail($syncId)->state['swamp_run_id'], 'setup' => 'configured', 'sync' => 'synced',
        'edit_run' => Operation::query()->findOrFail($editId)->state['swamp_run_id'], 'edited_existing_cipher' => true,
        'replace_run' => Operation::query()->findOrFail($replaceId)->state['swamp_run_id'], 'replaced_trashed_cipher' => true,
        'adopt_run' => Operation::query()->findOrFail($adoptId)->state['swamp_run_id'], 'adopted_kept_marker' => true,
        'fault_runs' => $faultRuns,
        'delete_run' => Operation::query()->findOrFail($deleteId)->state['swamp_run_id'], 'deleted_existing_cipher' => true,
        'probe_leftovers' => 0, 'verified_database_items' => 1, 'released' => true], JSON_THROW_ON_ERROR).PHP_EOL;
} catch (VaultFixtureFailure $failure) {
    fwrite(STDERR, 'vault fixture: '.$failure->getMessage().PHP_EOL);
    exit(1);
} catch (Throwable) {
    fwrite(STDERR, "vault fixture: unexpected-fixture-failure\n");
    exit(1);
}
