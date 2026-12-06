<?php

declare(strict_types=1);

use Illuminate\Database\Migrations\Migration;
use Illuminate\Database\Schema\Blueprint;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\Facades\Schema;

/**
 * The pending agent key of a rekey (docs/reference/node-agent.md#agent-secret): its verifier on the Node row, encrypted like
 * agent_secret_hash, and its sealed transfer keyed by the Node, one per Node. Both go together: when the agent first logs in
 * with the pending key, when a rekey succeeds, or when anything else writes agent_secret_hash.
 */
return new class extends Migration
{
    public function up(): void
    {
        Schema::table('nodes', static function (Blueprint $table): void {
            $table->text('agent_secret_pending_hash')->nullable();
        });
        // Transfers were keyed by Operation and deleted on every terminal receipt, so none outlives its Operation.
        DB::table('node_agent_rekey_transfers')->delete();
        Schema::drop('node_agent_rekey_transfers');
        Schema::create('node_agent_rekey_transfers', static function (Blueprint $table): void {
            $table->foreignId('node_id')->primary()->constrained()->cascadeOnDelete();
            $table->char('verifier_hash', 64);
            $table->text('sealed');
        });
    }

    public function down(): void
    {
        Schema::drop('node_agent_rekey_transfers');
        Schema::create('node_agent_rekey_transfers', static function (Blueprint $table): void {
            $table->foreignId('operation_id')->primary()->constrained()->cascadeOnDelete();
            $table->text('sealed');
        });
        Schema::table('nodes', static function (Blueprint $table): void {
            $table->dropColumn('agent_secret_pending_hash');
        });
    }
};
