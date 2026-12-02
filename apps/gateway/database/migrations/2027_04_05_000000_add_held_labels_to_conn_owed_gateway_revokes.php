<?php

declare(strict_types=1);

use Illuminate\Database\Migrations\Migration;
use Illuminate\Database\Schema\Blueprint;
use Illuminate\Support\Facades\Schema;

/**
 * The client labels of the held sessions an unregistered host server still has, which the Gateway revokes with the kept admin
 * session before it logs that session out (docs/reference/conn.md#unregister-a-host-server). Existing rows owe no held revoke.
 */
return new class extends Migration
{
    public function up(): void
    {
        Schema::table('conn_owed_gateway_revokes', function (Blueprint $table): void {
            $table->json('held_labels')->nullable();
        });
    }

    public function down(): void
    {
        Schema::table('conn_owed_gateway_revokes', function (Blueprint $table): void {
            $table->dropColumn('held_labels');
        });
    }
};
