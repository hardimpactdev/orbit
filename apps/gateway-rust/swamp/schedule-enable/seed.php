<?php

declare(strict_types=1);

use App\Infrastructure\AgentView\CacheAgentStateView;
use App\Models\NodeFact;
use Illuminate\Support\Facades\DB;

require getcwd().'/vendor/autoload.php';
$app = require 'bootstrap/app.php';
$app->make(Illuminate\Contracts\Console\Kernel::class)->bootstrap();
[$program, $dir, $mode] = $argv;
$fixture = json_decode(file_get_contents($dir.'/fixture.json'), true, flags: JSON_THROW_ON_ERROR);
[$name, , , , , $home, $shell] = explode(':', trim(file_get_contents($dir.'/account')));
$group = trim(file_get_contents($dir.'/group'));
if ($mode === 'presence') {
    // Bridge the independently confirmed live executor topology to the fixture's observation-only cache.
    $view = $app->make(CacheAgentStateView::class);
    $view->putNode(2, [], null, 1, CacheAgentStateView::now(), null);
    $view->putSubscriber(true, true, 1);
    exit;
}
$time = now();
DB::transaction(function () use ($dir, $fixture, $name, $group, $home, $shell, $time): void {
    DB::table('nodes')->insert([
        ['id' => 1, 'name' => 'schedule-gateway', 'status' => 'active', 'platform' => 'linux', 'user' => 'orbit',
            'public_ssh_host' => '10.231.0.1', 'public_ssh_port' => 22, 'wireguard_ip' => '10.231.0.1', 'ssh_host_fingerprint' => null],
        ['id' => 2, 'name' => 'schedule-app-dev', 'status' => 'active', 'platform' => 'linux', 'user' => $name,
            'public_ssh_host' => '10.231.0.2', 'public_ssh_port' => 2222, 'wireguard_ip' => '10.231.0.2',
            'ssh_host_fingerprint' => trim(file_get_contents($dir.'/host-fingerprint'))],
    ]);
    foreach ([1 => ['gateway', 'swamp'], 2 => ['app-dev']] as $node => $roles) {
        foreach ($roles as $role) {
            DB::table('node_roles')->insert(['node_id' => $node, 'role' => $role, 'status' => 'active',
                'created_at' => $time, 'updated_at' => $time]);
        }
    }
    $project = DB::table('projects')->insertGetId(['name' => 'Retained timer proof', 'slug' => 'retained-timer-proof', 'code' => 'SEP', 'type' => 'laravel-package', 'root' => '.',
        'repository_url' => 'https://example.invalid/schedule-timer-proof.git',
        'repository_identity' => 'example.invalid/schedule-timer-proof', 'default_branch' => 'main']);
    $instance = DB::table('instances')->insertGetId(['project_id' => $project, 'node_id' => 2, 'name' => 'timer-owner',
        'status' => 'active', 'provisioning_step' => 'active', 'source_is_laravel' => false,
        'checkout_path' => $fixture['checkout'], 'created_at' => $time, 'updated_at' => $time]);
    foreach (['schedule', 'sibling'] as $key) {
        App\Models\Schedule::query()->create(['id' => $fixture[$key], 'name' => $key, 'calendar' => $fixture['calendar'],
            'command' => '/bin/true', 'timeout_seconds' => 30, 'desired_timer_state' => 'disabled', 'status' => 'active',
            'target_type' => 'instance', 'target_id' => $instance, 'host_node_id' => 2, 'trigger' => 'node']);
    }
    $fact = ['accounts' => [['user' => $name, 'group' => $group, 'home' => $home, 'shell' => $shell]]];
    NodeFact::query()->create(['node_id' => 2, 'kind' => 'accounts', 'subject' => '',
        'digest' => hash('sha256', json_encode($fact, JSON_THROW_ON_ERROR)), 'data' => $fact,
        'observed_at' => $time, 'received_at' => $time]);
});
