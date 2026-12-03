<?php

declare(strict_types=1);

use App\Models\Node;
use App\Models\Operation;
use Illuminate\Contracts\Console\Kernel;
use Illuminate\Support\Facades\DB;
use Orbit\Extensions\Conn\Models\ConnEnvironment;
use Orbit\Extensions\Conn\Models\ConnPairing;

require 'vendor/autoload.php';
$app = require 'bootstrap/app.php';
$app->make(Kernel::class)->bootstrap();

$switch = static fn () => DB::table('settings')->where('scope_type', 'gateway')->where('scope_id', 0)->where('key', 'extension.conn.enabled');
$file = $argv[2];
if ($argv[1] === 'cleanup') {
    $fixture = json_decode(file_get_contents($file), true, flags: JSON_THROW_ON_ERROR);
    DB::transaction(static function () use ($fixture, $switch): void {
        Operation::query()->where('kind', 'conn.gateway_sessions_revoke')->where('target_id', $fixture['id'])->delete();
        Operation::query()->whereIn('kind', ['conn.pairing_create', 'conn.pairing_revoke'])->where('input->conn_environment_id', $fixture['id'])->delete();
        ConnPairing::query()->where('conn_environment_id', $fixture['id'])->delete();
        ConnEnvironment::query()->whereKey($fixture['id'])->delete();
        $switch()->delete();
        if ($fixture['switch'] !== null) {
            DB::table('settings')->insert($fixture['switch']);
        }
    });
    exit;
}

$fixture = DB::transaction(static function () use ($argv, $switch): array {
    $previous = $switch()->first();
    DB::table('settings')->updateOrInsert(['scope_type' => 'gateway', 'scope_id' => 0, 'key' => 'extension.conn.enabled'],
        ['value' => '1', 'is_secret' => false]);
    $node = Node::query()->where('wireguard_ip', $argv[3])->firstOrFail();
    $environment = ConnEnvironment::query()->create([
        'environment_id' => 'cleanup-proof-'.bin2hex(random_bytes(6)),
        'label' => 'Cleanup proof', 'url' => 'https://proof.example.invalid', 'node_id' => $node->id,
        'admin_session' => bin2hex(random_bytes(24)), 'admin_session_expires_at' => now()->addHour(),
        'registered_at' => now(),
    ]);
    $environment->forceFill(['cleanup_version' => 1])->save();

    return ['id' => $environment->id, 'selector' => $environment->environment_id, 'switch' => $previous];
});
file_put_contents($file, json_encode($fixture, JSON_THROW_ON_ERROR), LOCK_EX);
echo $fixture['selector'];
