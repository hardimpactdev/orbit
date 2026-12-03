<?php

declare(strict_types=1);

use App\Models\Instance;
use App\Models\Node;
use App\Models\Operation;
use App\Models\Project;
use Illuminate\Contracts\Console\Kernel;
use Illuminate\Support\Facades\DB;
use Orbit\Extensions\Conn\Models\ConnEnvironment;
use Orbit\Extensions\Conn\Models\ConnPairing;

require 'vendor/autoload.php';
$app = require 'bootstrap/app.php';
$app->make(Kernel::class)->bootstrap();

$file = $argv[2];
$switch = static fn () => DB::table('settings')->where('scope_type', 'gateway')->where('scope_id', 0)->where('key', 'extension.conn.enabled');
if ($argv[1] === 'cleanup') {
    $fixture = json_decode(file_get_contents($file), true, flags: JSON_THROW_ON_ERROR);
    DB::transaction(static function () use ($fixture, $switch): void {
        foreach ($fixture['legs'] as $leg) {
            Operation::query()->where('kind', 'conn.session_hold')->where('input->conn_environment_id', $leg['environment_id'])->delete();
            ConnPairing::query()->where('conn_environment_id', $leg['environment_id'])->delete();
            ConnEnvironment::query()->whereKey($leg['environment_id'])->delete();
            Instance::query()->whereKey($leg['instance_id'])->delete();
        }
        Project::query()->whereKey($fixture['project_id'])->delete();
        $switch()->delete();
        if ($fixture['switch'] !== null) {
            DB::table('settings')->insert($fixture['switch']);
        }
    });

    return;
}

if ($argv[1] === 'remove-held') {
    $fixture = json_decode(file_get_contents($file), true, flags: JSON_THROW_ON_ERROR);
    ConnPairing::query()->where('conn_environment_id', $fixture['legs']['rust']['environment_id'])
        ->whereNotNull('session')->delete();

    return;
}

if ($argv[1] === 'seed-held') {
    $fixture = json_decode(file_get_contents($file), true, flags: JSON_THROW_ON_ERROR);
    $token = bin2hex(random_bytes(24));
    ConnPairing::query()->create([
        'node_id' => $fixture['caller_id'], 'conn_environment_id' => $fixture['legs']['rust']['environment_id'],
        'client_label' => 'proof held session', 'held' => true, 'session' => $token, 'session_expires_at' => now()->addHour(),
    ]);
    $fixture['held_digest'] = hash('sha256', $token);
    file_put_contents($file, json_encode($fixture, JSON_THROW_ON_ERROR), LOCK_EX);

    return;
}

$fixture = DB::transaction(static function () use ($argv, $switch): array {
    $oldSetting = $switch()->first();
    if ($oldSetting === null) {
        DB::table('settings')->insert([
            'scope_type' => 'gateway', 'scope_id' => 0, 'key' => 'extension.conn.enabled',
            'value' => '1', 'is_secret' => false,
        ]);
    } else {
        $switch()->update(['value' => '1', 'is_secret' => false]);
    }
    $caller = Node::query()->where('wireguard_ip', $argv[3])->firstOrFail();
    $nonce = bin2hex(random_bytes(6));
    $project = Project::withoutEvents(static fn () => Project::query()->create([
        'name' => 'Conn proof '.$nonce, 'code' => 'ZCX', 'slug' => 'conn-proof-'.$nonce,
        'root' => '.', 'default_branch' => 'main', 'repository_url' => 'https://github.com/example/conn-proof',
    ]));
    $secret = bin2hex(random_bytes(24));
    $legs = [];
    foreach (['php', 'rust'] as $owner) {
        $selector = 'env-proof-'.$nonce.'-'.$owner;
        $instance = Instance::withoutEvents(static fn () => Instance::query()->create([
            'project_id' => $project->id, 'node_id' => $caller->id, 'name' => $selector,
            'checkout_path' => '/srv/'.$selector, 'status' => 'active',
        ]));
        $environment = ConnEnvironment::query()->create([
            'environment_id' => $selector, 'label' => $selector, 'url' => 'https://proof.example.invalid',
            'node_id' => $caller->id, 'admin_session' => $secret, 'admin_session_expires_at' => now()->addHour(),
            'registered_at' => now(),
        ]);
        $environment->forceFill(['instance_id' => $instance->id])->save();
        $legs[$owner] = ['selector' => $selector, 'environment_id' => $environment->id, 'instance_id' => $instance->id];
    }

    return ['project_id' => $project->id, 'caller_id' => $caller->id, 'switch' => $oldSetting, 'legs' => $legs];
});
file_put_contents($file, json_encode($fixture, JSON_THROW_ON_ERROR), LOCK_EX);
