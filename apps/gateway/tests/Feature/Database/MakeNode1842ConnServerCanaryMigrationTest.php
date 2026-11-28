<?php

declare(strict_types=1);

use Illuminate\Foundation\Testing\RefreshDatabase;
use Illuminate\Support\Facades\DB;

uses(RefreshDatabase::class);

function node1842ConnServerCanaryMigration(): object
{
    return require database_path('migrations/2027_03_29_000000_make_node_1842_conn_server_canary.php');
}

/** @param array<int, bool> $canaries */
function seedConnServerCanaries(array $canaries): void
{
    foreach ($canaries as $nodeId => $canary) {
        $linux = $nodeId === 1842;
        DB::table('nodes')->insert([
            'id' => $nodeId,
            'name' => 'node-'.$nodeId,
            'public_ssh_host' => '192.0.2.'.($nodeId % 250),
            'user' => $linux ? 'orbit' : 'nick',
        ]);
        DB::table('conn_server_nodes')->insert([
            'node_id' => $nodeId,
            'platform' => $linux ? 'linux' : 'mac',
            'path' => $linux ? '/opt/conn-server/current' : '~/Applications/Conn Server.app',
            'service' => $linux ? 'conn-server' : 'com.nckrtl.conn-server',
            'port' => 3773,
            'user' => $linux ? 'conn' : 'nick',
            'canary' => $canary,
        ]);
    }
}

/** @return array<int, bool> */
function connServerCanaries(): array
{
    return DB::table('conn_server_nodes')->orderBy('node_id')->get(['node_id', 'canary'])
        ->mapWithKeys(fn (object $row): array => [(int) $row->node_id => (bool) $row->canary])->all();
}

it('moves the canary from node 45 to node 1842 and back on rollback', function (): void {
    seedConnServerCanaries([8 => false, 11 => false, 45 => true, 1842 => false]);
    $migration = node1842ConnServerCanaryMigration();

    $migration->up();
    expect(connServerCanaries())->toBe([8 => false, 11 => false, 45 => false, 1842 => true]);

    $migration->down();
    expect(connServerCanaries())->toBe([8 => false, 11 => false, 45 => true, 1842 => false]);
});

it('leaves exactly one canary when another node held the flag', function (): void {
    seedConnServerCanaries([11 => true, 45 => false, 1842 => false]);

    node1842ConnServerCanaryMigration()->up();

    expect(connServerCanaries())->toBe([11 => false, 45 => false, 1842 => true]);
});

it('changes nothing when node 1842 has no Conn Server record', function (): void {
    seedConnServerCanaries([8 => false, 45 => true]);

    node1842ConnServerCanaryMigration()->up();

    expect(connServerCanaries())->toBe([8 => false, 45 => true]);
});
