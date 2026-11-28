<?php

declare(strict_types=1);

use Illuminate\Database\Migrations\Migration;
use Illuminate\Support\Facades\DB;

/**
 * Makes the primary agent Node 1842 the designated Conn Server canary in place of Node 45 (nick-vm), which is no longer in use.
 * Leaves the flags alone when the Node that should become the canary has no Conn Server record.
 */
return new class extends Migration
{
    public function up(): void
    {
        $this->designate(1842);
    }

    public function down(): void
    {
        $this->designate(45);
    }

    private function designate(int $nodeId): void
    {
        if (! DB::table('conn_server_nodes')->where('node_id', $nodeId)->exists()) {
            return;
        }

        DB::transaction(static function () use ($nodeId): void {
            DB::table('conn_server_nodes')->where('node_id', '!=', $nodeId)->where('canary', true)->update(['canary' => false]);
            DB::table('conn_server_nodes')->where('node_id', $nodeId)->update(['canary' => true]);
        });
    }
};
