<?php

declare(strict_types=1);

use App\Domain\Extensions\ExtensionStore;
use App\Domain\Nodes\RoleName;
use App\Domain\Settings\SettingRepository;
use App\Domain\Settings\SettingScope;
use App\Domain\Settings\SettingScopeType;
use App\Domain\Settings\SettingValueProtection;
use App\Infrastructure\Engine\GatewayBus;
use App\Infrastructure\Engine\NatsCredentials;
use App\Models\Node;
use Illuminate\Contracts\Console\Kernel;
use Illuminate\Support\Facades\DB;
use Orbit\Extensions\Vault\Domain\VaultConfiguration;
use Orbit\Extensions\Vault\Domain\VaultCredentials;
use Orbit\Extensions\Vault\Domain\VaultSettings;
use Orbit\Extensions\Vault\Models\VaultItem;

$app = require 'bootstrap/app.php';
$app->make(Kernel::class)->bootstrap();

if ($argv[1] === 'bus') {
    echo str_replace('/var/lib/nats', $argv[2], GatewayBus::config())."http: 127.0.0.1:18222\n";

    return;
}

[, , $org, $collection, $item, $revision, $directory] = $argv;
file_put_contents($directory.'/nats.seed', NatsCredentials::newSeed());
$node = static fn (string $name, string $address): Node => Node::withoutEvents(static fn (): Node => Node::query()->create([
    'name' => $name, 'wireguard_ip' => $address, 'public_ssh_host' => $address,
    'platform' => 'linux', 'status' => 'active', 'user' => 'fixture',
]));
$gateway = $node('fixture-gateway', '127.0.0.1');
$gateway->roles()->create(['role' => RoleName::Gateway, 'status' => 'active']);
$caller = $node('fixture-caller', '127.0.0.2');
$caller->accessibleNodes()->attach($gateway);
app(ExtensionStore::class)->set('vault', true);

$settings = app(VaultSettings::class);
$settings->put(new VaultConfiguration(new VaultCredentials('https://vault.orbit:18444', 'fixture-id', 'fixture-secret', 'fixture-password', 'fixture-device'),
    'fixture@example.invalid', $org, 'Fixture Organization', $collection, 'Fixture Collection'));
$settings->recordSuccess(now()->toImmutable());
$settings->recordVerified(now()->toImmutable());
$settings->recordError('vault.fixture_previous_error', 'Synthetic previous error');
VaultItem::query()->create(['source' => 'fixture/source', 'cipher_id' => $item, 'revision_date' => $revision, 'fingerprint' => str_repeat('a', 64)]);

$rows = DB::table('operations');
$record = ['target_type' => 'vault', 'target_id' => $caller->id, 'node_id' => $caller->id, 'input' => '[]', 'state' => '[]', 'sequence' => 1, 'attempts' => 0];
$finished = $rows->insertGetId([...$record, 'kind' => 'vault.setup', 'status' => 'succeeded']);
$pending = $rows->insertGetId([...$record, 'kind' => 'vault.sync', 'status' => 'queued']);
$repository = app(SettingRepository::class);
$scope = new SettingScope(SettingScopeType::Gateway);
foreach ([$finished, $pending, 99999] as $id) {
    $repository->put($scope, "vault.operation.{$id}", 'synthetic snapshot', SettingValueProtection::Secret);
}
$repository->put(new SettingScope(SettingScopeType::Node, $caller->id), 'vault.operation.99999', 'other scope');

$manifest = getenv('APP_PACKAGES_CACHE');
$packages = require $manifest;
$packages['fixture/notice-observer'] = ['providers' => [VaultRetentionNoticeObserver::class]];
file_put_contents($manifest, '<?php return '.var_export($packages, true).';');
echo json_encode(['gateway' => $gateway->id, 'caller' => $caller->id, 'pending_snapshot' => $pending], JSON_THROW_ON_ERROR);
