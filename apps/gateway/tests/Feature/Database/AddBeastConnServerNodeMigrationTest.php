<?php

declare(strict_types=1);

use Illuminate\Foundation\Testing\RefreshDatabase;
use Illuminate\Support\Facades\DB;

uses(RefreshDatabase::class);

function beastConnServerNodeMigration(): object
{
    return require database_path('migrations/2027_04_04_000000_add_beast_conn_server_node.php');
}

function seedBeastNode(): void
{
    DB::table('nodes')->insert(['id' => 9, 'name' => 'beast', 'public_ssh_host' => '192.0.2.9', 'user' => 'nckrtl']);
}

it('enrolls node 9 as a non-canary Linux Conn Server', function (): void {
    seedBeastNode();

    beastConnServerNodeMigration()->up();

    $row = DB::table('conn_server_nodes')->where('node_id', 9)->first();
    expect($row)->not->toBeNull()
        ->and($row->platform)->toBe('linux')
        ->and($row->path)->toBe('/opt/conn-server/current')
        ->and($row->service)->toBe('conn-server')
        ->and((int) $row->port)->toBe(3773)
        ->and($row->user)->toBe('nckrtl')
        ->and((bool) $row->canary)->toBeFalse()
        ->and((bool) $row->notify_before_restart)->toBeFalse();
});

it('keeps an existing record for node 9 unchanged', function (): void {
    seedBeastNode();
    DB::table('conn_server_nodes')->insert([
        'node_id' => 9, 'platform' => 'linux', 'path' => '/srv/conn/current', 'service' => 'conn-server.service',
        'port' => 4000, 'user' => 'conn', 'canary' => true, 'notify_before_restart' => true,
    ]);

    beastConnServerNodeMigration()->up();

    expect(DB::table('conn_server_nodes')->count())->toBe(1);
    $row = DB::table('conn_server_nodes')->where('node_id', 9)->first();
    expect($row->path)->toBe('/srv/conn/current')
        ->and($row->service)->toBe('conn-server.service')
        ->and((int) $row->port)->toBe(4000)
        ->and((bool) $row->canary)->toBeTrue();
});

it('does not duplicate the record when it runs twice', function (): void {
    seedBeastNode();
    $migration = beastConnServerNodeMigration();

    $migration->up();
    $migration->up();

    expect(DB::table('conn_server_nodes')->where('node_id', 9)->count())->toBe(1);
});

it('changes nothing when node 9 does not exist', function (): void {
    beastConnServerNodeMigration()->up();

    expect(DB::table('conn_server_nodes')->count())->toBe(0);
});

it('removes only the record of node 9 on rollback', function (): void {
    seedBeastNode();
    DB::table('nodes')->insert(['id' => 8, 'name' => 'node-8', 'public_ssh_host' => '192.0.2.8', 'user' => 'nick']);
    DB::table('conn_server_nodes')->insert([
        'node_id' => 8, 'platform' => 'mac', 'path' => '~/Applications/Conn Server.app', 'service' => 'com.nckrtl.conn-server',
        'port' => 3780, 'user' => 'nick',
    ]);
    $migration = beastConnServerNodeMigration();
    $migration->up();

    $migration->down();

    expect(DB::table('conn_server_nodes')->pluck('node_id')->map(fn ($id): int => (int) $id)->all())->toBe([8]);
});
