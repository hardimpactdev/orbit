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

/** @param array<string,mixed> $fields */
function mcpOperationId(string $base, string $tool, string $key, array $fields = [], ?string &$requestId = null): int
{
    $reply = Http::acceptJson()->withoutRedirecting()->timeout(6)->withOptions(['verify' => "$base/root.pem", 'proxy' => ''])
        ->post('https://127.0.0.2:18443/mcp', ['jsonrpc' => '2.0', 'id' => 1, 'method' => 'tools/call',
            'params' => ['name' => $tool, 'arguments' => ['Idempotency-Key' => $key, ...$fields]]]);
    if (! $reply->ok() || $reply->json('result.isError') === true) {
        $content = $reply->json('result.content.0.text');
        $error = is_string($content) ? (json_decode($content, true)['error']['code'] ?? null) : null;
        $safe = is_string($error) && preg_match('/^[a-z_.]{1,60}$/D', $error) === 1 ? $error : 'unavailable';
        throw new VaultFixtureFailure("mcp-operation-{$reply->status()}-{$safe}");
    }
    $content = $reply->json('result.content.0.text');
    verify(is_string($content), 'mcp-content');
    $receipt = json_decode($content, true, flags: JSON_THROW_ON_ERROR);
    $id = $receipt['operation']['id'] ?? null;
    verify(is_int($id) && ($receipt['poll']['tool'] ?? null) === 'operation-show', 'mcp-poll-receipt');

    $requestId = $receipt['meta']['request_id'] ?? null;
    verify(is_string($requestId) && $requestId !== '', 'mcp-request-receipt');

    return $id;
}

function awaitOperation(string $base, int $id): Response
{
    $rust = getenv('ORBIT_RUST_FAMILIES') === 'vault';
    $owned = false;
    for ($i = 0; $i < 90; $i++) {
        $operation = Operation::query()->findOrFail($id);
        verify(! RustLocalOperation::owns($operation), 'native-swamp-settlement');
        $owned = $owned || isset($operation->state['vault_copy_pending']) || ($operation->state['swamp_start']['owner'] ?? null) === 'swamp';
        if ($operation->status->terminal()) {
            verify($owned === $rust, 'native-admission-owner');

            return api($base, 'operations/'.$id);
        }
        app()->call([new App\Jobs\Operations\ReconcileSwampOperations, 'handle']);
        sleep(1);
    }
    return api($base, 'operations/'.$id);
}

function bw(string $base, array $arguments, #[SensitiveParameter] array $environment): string
{
    $command = $arguments[0];
    $safe = in_array($command, ['config', 'login', 'unlock', 'sync', 'list', 'logout'], true) ? $command : 'command';
    try {
        $result = Process::timeout(45)->env($environment)->run(["$base/bitwarden/node_modules/.bin/bw", ...$arguments]);
    } catch (Illuminate\Process\Exceptions\ProcessTimedOutException) {
        throw new VaultFixtureFailure('independent-bitwarden-timeout-'.$safe);
    }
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


/** @param array<int, string> $admissions
 * @param list<string> $secrets
 * @return list<array<string,mixed>>
 */
function reverbObservations(string $base, array $admissions, #[SensitiveParameter] array $secrets): array
{
    $capture = "$base/reverb-capture/frames.jsonl";
    $ids = array_keys($admissions);
    $indices = array_flip($ids);
    $requests = [];
    foreach ($admissions as $id => $requestId) {
        $requests[$requestId] = $indices[$id] + 1;
    }
    for ($attempt = 0; $attempt < 50; $attempt++) {
        $records = [];
        foreach (is_file($capture) ? file($capture, FILE_IGNORE_NEW_LINES | FILE_SKIP_EMPTY_LINES) : [] as $line) {
            $frame = json_decode($line, true);
            if (($frame['channel'] ?? null) !== 'private-orbit') {
                continue;
            }
            $notice = json_decode($frame['data'], true, flags: JSON_THROW_ON_ERROR);
            $data = $notice['data'];
            $type = $notice['type'];
            if (str_starts_with($type, 'operation.') && isset($indices[$notice['id']])) {
                $index = $indices[$notice['id']] + 1;
                if ($type === 'operation.updated') {
                    if ($data['status'] !== 'succeeded') {
                        continue;
                    }
                    $data['sequence'] = 'terminal';
                }
            } elseif (str_starts_with($type, 'activity.') && isset($requests[$data['request_id']])) {
                $index = $requests[$data['request_id']];
                $data['request_id'] = $index;
                $data['occurred_at'] = 'timestamp';
                if ($data['duration_ms'] !== null) {
                    $data['duration_ms'] = 0;
                }
            } else {
                continue;
            }
            foreach ($secrets as $secret) {
                verify(! str_contains($frame['data'], $secret), 'reverb-credential-redaction');
            }
            $data['id'] = $index;
            $records[$type.':'.$index][] = $data;
        }
        if (count($records) === 4 * count($ids)) {
            break;
        }
        usleep(100_000);
    }
    foreach ($ids as $index => $id) {
        foreach (['operation.created', 'operation.updated', 'activity.created', 'activity.updated'] as $type) {
            $number = $index + 1;
            verify(isset($records[$type.':'.$number]), "reverb-missing-{$type}-{$number}");
        }
    }
    ksort($records);
    foreach ($records as $events) {
        verify(count($events) === 1, 'reverb-exactly-once');
    }

    return array_map(static fn (array $events): array => $events[0], $records);
}

try {
    $base = realpath($argv[1] ?? '');
    $owner = $argv[2] ?? '';
    verify(is_string($base) && str_starts_with($base, '/home/orbit/') && getenv('DB_DATABASE') === "$base/gateway.sqlite"
        && in_array($owner, ['stock-php', 'rust', 'seed', 'heartbeat'], true), 'disposable-store');
    require 'vendor/autoload.php';
    $app = require 'bootstrap/app.php';
    $app->make(Kernel::class)->bootstrap();
    if ($owner === 'heartbeat') {
        App\Models\WebSocketRuntime::query()->update(['reported_at' => now()]);
        exit;
    }
    if ($owner === 'seed') {
        $gateway = Node::withoutEvents(fn (): Node => Node::query()->create([
            'name' => 'gateway', 'wireguard_ip' => '127.0.0.1', 'status' => 'active', 'platform' => 'linux',
            'architecture' => 'x86_64', 'public_ssh_host' => '127.0.0.1', 'user' => 'orbit',
        ]));
        foreach (['gateway', 'swamp', 'vpn', 'websocket'] as $role) {
            $gateway->roles()->create(['role' => $role, 'status' => 'active']);
        }
        app(ExtensionStore::class)->set('vault', true);
        (new App\Infrastructure\WebSocket\WebSocketDnsTarget)->markServing($gateway->id);
        $reverb = (new App\Domain\WebSocket\WebSocketAppIssuer)->issue(App\Models\WebSocketApp::GatewayName);
        App\Models\WebSocketRuntime::query()->create([
            'id' => (string) Illuminate\Support\Str::uuid(), 'node_id' => $gateway->id, 'slot' => 'default',
            'registry_token' => Illuminate\Support\Str::random(64), 'required' => true,
            'boot_id' => (string) Illuminate\Support\Str::uuid(),
            'epoch' => (new App\Domain\WebSocket\WebSocketRegistry)->version()['epoch'],
            'applied_revision' => 1, 'state' => 'serving', 'reported_at' => now(),
        ]);
        foreach (['ID' => $reverb->app_id, 'KEY' => $reverb->key, 'SECRET' => $reverb->secret] as $name => $value) {
            echo 'REVERB_APP_'.$name.'='.escapeshellarg($value).PHP_EOL;
        }
        exit;
    }
    $gateway = Node::query()->where('name', 'gateway')->where('wireguard_ip', '127.0.0.1')->sole();
    verify(app(VaultSettings::class)->configuration() === null && VaultItem::query()->count() === 0, 'initial-empty-ledger');
    $account = json_decode((string) file_get_contents("$base/credentials.json"), true, flags: JSON_THROW_ON_ERROR);
    $observer = openObserver($base, $account);
    $observe = static fn (): array => readInventory($base, $account['collection'], $observer);
    verify($observe() === [[], []], 'initial-empty-collection');
    $setupBody = ['url' => 'https://vault-proof.orbit', ...array_intersect_key($account, array_flip(['client_id', 'client_secret', 'master_password', 'organization', 'collection']))];
    $setup = api($base, 'vault', 'PUT', $setupBody);
    $setupId = $setup->json('data.id');
    $setupRequest = $setup->json('meta.request_id');
    verify(is_string($setupRequest) && $setupRequest !== '', 'setup-request-receipt');
    verify($setup->status() === 202 && is_int($setupId), 'ordinary-setup-admission');
    $settledSetup = awaitOperation($base, $setupId);
    verify($settledSetup->json('data.status') === 'succeeded' && $settledSetup->json('data.result.data.backend') === 'configured', 'ordinary-setup-terminal');
    verify(app(VaultSettings::class)->configuration()?->collectionName === $account['collection']
        && $observe() === [[], []], 'setup-probe-confirmed-absent');

    $password = bin2hex(random_bytes(24));
    $database = DatabaseConnection::query()->create(['slug' => 'vault-proof-database', 'driver' => 'pgsql', 'host' => 'proof-database.orbit',
        'database' => 'proof', 'port' => 5432, 'username' => 'proof', 'password' => $password]);
    $syncId = mcpOperationId($base, 'vault-sync', 'vault-initial-sync', requestId: $syncRequest);
    $sync = api($base, 'vault/sync', 'POST', key: 'vault-initial-sync');
    verify($sync->status() === 202 && $sync->json('data.id') === $syncId, 'ordinary-sync-replay');
    $settledSync = awaitOperation($base, $syncId);
    [$items, $trash] = $observe();
    $marker = 'database-connection:'.$database->id;
    $ledger = VaultItem::query()->sole();
    verify($settledSync->json('data.status') === 'succeeded' && $settledSync->json('data.result.data.backend') === 'synced'
        && $ledger->source === $marker && count($items) === 1 && $trash === [], 'ordinary-sync-terminal');
    $fields = array_column($items[0]['fields'], 'value', 'name');
    verify($items[0]['id'] === $ledger->cipher_id && $fields['orbit.source'] === $marker && $fields['username'] === 'proof'
        && $fields['password'] === $password && app(VaultSettings::class)->lastVerifiedAt() !== null, 'independent-database-cipher');

    $extendedEvidence = [];
    $responses = [$setup, $settledSetup, $sync, $settledSync];
    $secrets = [$account['client_secret'], $account['master_password'], $password];
    $extended = is_file("$base/extended");
    if ($extended) {
        $currentId = $ledger->cipher_id;
        $currentRevision = $ledger->revision_date;
        $rotation = bin2hex(random_bytes(24));
        $database->update(['password' => $rotation]);
        $edit = api($base, 'vault/sync', 'POST', key: 'vault-edit-existing');
        $editId = $edit->json('data.id');
        verify($edit->status() === 202 && is_int($editId), 'ordinary-edit-admission');
        $settledEdit = awaitOperation($base, $editId);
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
        $settledReplace = awaitOperation($base, $replaceId);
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
        $settledAdopt = awaitOperation($base, $adoptId);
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
        $settledDelete = awaitOperation($base, $deleteId);
        verify($settledDelete->json('data.status') === 'succeeded' && VaultItem::query()->count() === 0
            && $observe() === [[], []], 'existing-cipher-deleted');

        array_push($secrets, $rotation, $adoptedPassword);
        array_push($responses, $edit, $settledEdit, $replace, $settledReplace, $adopt, $settledAdopt, $delete, $settledDelete);
        $extendedEvidence = [
            'edit_run' => Operation::query()->findOrFail($editId)->state['swamp_run_id'], 'edited_existing_cipher' => true,
            'replace_run' => Operation::query()->findOrFail($replaceId)->state['swamp_run_id'], 'replaced_trashed_cipher' => true,
            'adopt_run' => Operation::query()->findOrFail($adoptId)->state['swamp_run_id'], 'adopted_kept_marker' => true,
            'delete_run' => Operation::query()->findOrFail($deleteId)->state['swamp_run_id'], 'deleted_existing_cipher' => true,
        ];
    }

    foreach ($extended ? ['first', 'second'] : ['second'] as $name) {
        $extraPassword = bin2hex(random_bytes(24));
        $secrets[] = $extraPassword;
        DatabaseConnection::query()->create(['slug' => 'vault-proof-'.$name, 'driver' => 'pgsql', 'host' => 'proof-database.orbit',
            'database' => $name, 'port' => 5432, 'username' => 'proof', 'password' => $extraPassword]);
    }
    $multiId = mcpOperationId($base, 'vault-sync', 'vault-multi');
    verify(awaitOperation($base, $multiId)->json('data.status') === 'succeeded'
        && VaultItem::query()->count() === 2 && count($observe()[0]) === 2, 'multi-item-reconciliation');
    $removeId = mcpOperationId($base, 'vault-destroy', 'vault-remove', requestId: $removeRequest);
    verify(awaitOperation($base, $removeId)->json('data.status') === 'succeeded'
        && app(VaultSettings::class)->configuration() === null
        && VaultItem::query()->count() === 0 && $observe() === [[], []], 'remote-vault-teardown');
    $setupAgainId = mcpOperationId($base, 'vault-setup', 'vault-reconfigure', $setupBody);
    verify(awaitOperation($base, $setupAgainId)->json('data.status') === 'succeeded', 'vault-reconfigure');
    $republishId = mcpOperationId($base, 'vault-sync', 'vault-republish');
    verify(awaitOperation($base, $republishId)->json('data.status') === 'succeeded'
        && count($observe()[0]) === 2, 'vault-republish');
    $retainId = mcpOperationId($base, 'vault-destroy', 'vault-retain', ['keep_items' => true], $retainRequest);
    $retained = api($base, 'operations/'.$retainId);
    verify($retained->json('data.status') === 'succeeded' && app(VaultSettings::class)->configuration() === null
        && VaultItem::query()->count() === 0 && count($observe()[0]) === 2, 'retain-vault-items');
    verify(mcpOperationId($base, 'vault-destroy', 'vault-retain', ['keep_items' => true]) === $retainId,
        'retain-idempotency');

    foreach ($secrets as $private) {
        foreach ($responses as $response) {
            verify(! str_contains($response->body(), $private), 'no-private-result-fields');
        }
    }
    verify(! Operation::query()->where('lock_key', 'vault:'.$gateway->id)->exists()
        && ! Setting::query()->where('key', 'like', 'vault.operation.%')->exists(), 'vault-fence-released');
    $broadcasts = reverbObservations($base, [
        $setupId => $setupRequest, $syncId => $syncRequest, $removeId => $removeRequest, $retainId => $retainRequest,
    ], $secrets);
    bw($base, ['logout'], $observer);
    echo json_encode(['owner' => $owner, 'setup_run' => Operation::query()->findOrFail($setupId)->state['swamp_run_id'],
        'sync_run' => Operation::query()->findOrFail($syncId)->state['swamp_run_id'], 'setup' => 'configured', 'sync' => 'synced',
        ...$extendedEvidence,
        'probe_leftovers' => 0, 'verified_database_items' => 1, 'released' => true,
        'multi_item_reconciliation' => true, 'teardown_deleted' => true, 'teardown_retained' => true, 'broadcasts' => $broadcasts], JSON_THROW_ON_ERROR).PHP_EOL;
} catch (VaultFixtureFailure $failure) {
    fwrite(STDERR, 'vault fixture: '.$failure->getMessage().PHP_EOL);
    exit(1);
} catch (Throwable $failure) {
    $type = strtolower((new ReflectionClass($failure))->getShortName());
    fwrite(STDERR, 'vault fixture: unexpected-'.$type.'-'.$failure->getLine().PHP_EOL);
    exit(1);
}
