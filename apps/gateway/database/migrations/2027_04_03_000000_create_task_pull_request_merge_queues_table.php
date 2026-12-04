<?php

declare(strict_types=1);

use Illuminate\Database\Migrations\Migration;
use Illuminate\Database\Schema\Blueprint;
use Illuminate\Support\Facades\Schema;

return new class extends Migration
{
    public function up(): void
    {
        Schema::create('task_pull_request_merge_queues', function (Blueprint $table): void {
            $table->id();
            $table->foreignId('operation_id')->unique()->constrained('operations')->cascadeOnDelete();
            $table->foreignId('project_id')->constrained('projects')->cascadeOnDelete();
            $table->foreignId('task_id')->nullable()->constrained('tasks')->cascadeOnDelete();
            $table->string('repository');
            $table->unsignedInteger('pr_number');
            $table->string('head_sha', 40);
            $table->string('base_ref');
            $table->string('status', 32)->default('pending');
            $table->string('queue_entry_id')->nullable();
            $table->string('merge_sha', 40)->nullable();
            $table->timestamp('reconciled_at')->nullable();
            $table->timestamps();

            $table->index(['status', 'id']);
            $table->index(['repository', 'pr_number', 'status']);
            $table->index(['task_id', 'status']);
        });
    }

    public function down(): void
    {
        Schema::dropIfExists('task_pull_request_merge_queues');
    }
};
