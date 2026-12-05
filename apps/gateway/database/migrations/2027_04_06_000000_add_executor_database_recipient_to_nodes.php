<?php

declare(strict_types=1);

use Illuminate\Database\Migrations\Migration;
use Illuminate\Database\Schema\Blueprint;
use Illuminate\Support\Facades\Schema;

/**
 * The public half of the executor's database recipient key (docs/reference/executor.md#the-database-recipient-key). The Node makes the
 * key pair during its converge and keeps the private half; the converge reports the public half and the Gateway records it here.
 */
return new class extends Migration
{
    public function up(): void
    {
        Schema::table('nodes', static function (Blueprint $table): void {
            $table->string('executor_database_recipient', 44)->nullable();
        });
    }

    public function down(): void
    {
        Schema::table('nodes', static function (Blueprint $table): void {
            $table->dropColumn('executor_database_recipient');
        });
    }
};
