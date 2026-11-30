<?php

declare(strict_types=1);

use Illuminate\Database\Migrations\Migration;
use Illuminate\Database\Schema\Blueprint;
use Illuminate\Support\Facades\Schema;

/**
 * A development container's own key for the public GitHub read token (docs/reference/development-containers.md#github-read-token).
 * Nullable with no default, so the previous release ignores it and a code rollback leaves it unread.
 */
return new class extends Migration
{
    public function up(): void
    {
        Schema::table('instance_runtimes', static function (Blueprint $table): void {
            $table->string('github_key_hash', 64)->nullable()->unique();
        });
    }

    public function down(): void
    {
        Schema::table('instance_runtimes', static function (Blueprint $table): void {
            $table->dropUnique(['github_key_hash']);
            $table->dropColumn('github_key_hash');
        });
    }
};
