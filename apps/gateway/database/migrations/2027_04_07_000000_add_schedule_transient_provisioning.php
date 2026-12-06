<?php

declare(strict_types=1);

use Illuminate\Database\Migrations\Migration;
use Illuminate\Database\Schema\Blueprint;
use Illuminate\Support\Facades\Schema;

/**
 * Product-path provisioning for the Gateway's native Schedule cron (docs/reference/executor.md#the-transient-recipient-key).
 *
 * - `nodes.executor_transient_recipient`: the public half of the Node's transient recipient key. Converge makes the key pair on the
 *   Node, keeps the private half there, and reports the public half.
 * - `schedule_native_material_key`: one row with the fingerprint of the Gateway's Schedule material key. The Gateway never makes a
 *   key while stored commands exist, and refuses a key whose fingerprint differs from this row.
 * - `schedule_native_material.key_id`: the fingerprint of the key that sealed the row. Null for rows sealed before this migration.
 */
return new class extends Migration
{
    public function up(): void
    {
        Schema::table('nodes', static function (Blueprint $table): void {
            $table->string('executor_transient_recipient', 44)->nullable();
        });
        Schema::create('schedule_native_material_key', static function (Blueprint $table): void {
            $table->unsignedTinyInteger('id')->primary();
            $table->string('key_id', 64);
            $table->timestamp('recorded_at');
        });
        Schema::table('schedule_native_material', static function (Blueprint $table): void {
            $table->string('key_id', 64)->nullable();
        });
    }

    public function down(): void
    {
        Schema::table('schedule_native_material', static function (Blueprint $table): void {
            $table->dropColumn('key_id');
        });
        Schema::dropIfExists('schedule_native_material_key');
        Schema::table('nodes', static function (Blueprint $table): void {
            $table->dropColumn('executor_transient_recipient');
        });
    }
};
