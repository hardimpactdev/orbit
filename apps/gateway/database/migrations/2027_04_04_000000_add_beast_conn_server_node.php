<?php

declare(strict_types=1);

use Illuminate\Database\Migrations\Migration;
use Illuminate\Support\Facades\DB;

/**
 * Enrolls Node 9 (beast), a Linux host that runs Conn Server under systemd, in the Conn Server rollout
 * (docs/reference/development-containers.md#conn-server-rollout). Changes nothing when Node 9 does not exist or already has a record.
 */
return new class extends Migration
{
    private const NODE_ID = 9;

    public function up(): void
    {
        if (! DB::table('nodes')->where('id', self::NODE_ID)->exists()
            || DB::table('conn_server_nodes')->where('node_id', self::NODE_ID)->exists()) {
            return;
        }

        DB::table('conn_server_nodes')->insert([
            'node_id' => self::NODE_ID,
            'platform' => 'linux',
            'path' => '/opt/conn-server/current',
            'service' => 'conn-server',
            'port' => 3773,
            'user' => 'nckrtl',
            'canary' => false,
            'notify_before_restart' => false,
            'created_at' => now(),
            'updated_at' => now(),
        ]);
    }

    public function down(): void
    {
        DB::table('conn_server_nodes')->where('node_id', self::NODE_ID)->delete();
    }
};
