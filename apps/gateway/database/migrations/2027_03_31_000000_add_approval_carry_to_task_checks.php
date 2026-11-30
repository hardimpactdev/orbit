<?php

declare(strict_types=1);

use Illuminate\Database\Migrations\Migration;
use Illuminate\Database\Schema\Blueprint;
use Illuminate\Support\Facades\Schema;

/**
 * A carried approval (docs/reference/tasks.md#a-carried-approval): the merge facts a handoff check's commit recorded, and the check whose
 * approval carried to it. Expand only: both columns are nullable, and the check column carries no foreign key, like
 * `review_receipt_operation_id`, so SQLite adds it in place and never rebuilds `task_checks`.
 */
return new class extends Migration
{
    public function up(): void
    {
        Schema::table('task_checks', function (Blueprint $table): void {
            $table->json('merge_facts')->nullable();
            $table->unsignedBigInteger('approval_carried_from_check_id')->nullable();
        });
    }

    public function down(): void
    {
        Schema::table('task_checks', function (Blueprint $table): void {
            $table->dropColumn(['merge_facts', 'approval_carried_from_check_id']);
        });
    }
};
