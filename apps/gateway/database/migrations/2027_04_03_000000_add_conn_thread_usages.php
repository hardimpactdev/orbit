<?php

declare(strict_types=1);

use Illuminate\Database\Migrations\Migration;
use Illuminate\Database\Schema\Blueprint;
use Illuminate\Support\Facades\Schema;

/**
 * Conn thread usage (docs/reference/conn.md#thread-usage): each thread's snapshot as Conn Server sent it, and the richer usage columns
 * of an agent thread. Existing agent thread rows keep their values; the new columns start null.
 */
return new class extends Migration
{
    public function up(): void
    {
        Schema::create('conn_thread_usages', function (Blueprint $table): void {
            $table->id();
            $table->foreignId('conn_environment_id')->constrained()->cascadeOnDelete();
            $table->string('thread_id');
            $table->string('parent_thread_id')->nullable();
            $table->string('root_thread_id');
            $table->unsignedBigInteger('revision');
            $table->string('driver')->nullable();
            $table->string('provider_instance_id')->nullable();
            $table->string('model')->nullable();
            $table->json('usage');
            $table->string('body_hash', 64);
            $table->timestamps();
            $table->unique(['conn_environment_id', 'thread_id']);
            $table->index(['conn_environment_id', 'root_thread_id']);
        });
        Schema::table('agent_threads', function (Blueprint $table): void {
            $table->unsignedBigInteger('usage_revision')->nullable();
            $table->string('usage_root_thread_id')->nullable();
            $table->unsignedBigInteger('cache_creation_tokens')->nullable();
            $table->unsignedBigInteger('reasoning_tokens')->nullable();
            $table->unsignedBigInteger('tool_uses')->nullable();
            $table->unsignedBigInteger('duration_ms')->nullable();
            $table->json('by_model')->nullable();
        });
    }

    public function down(): void
    {
        Schema::table('agent_threads', function (Blueprint $table): void {
            $table->dropColumn(['usage_revision', 'usage_root_thread_id', 'cache_creation_tokens', 'reasoning_tokens', 'tool_uses', 'duration_ms', 'by_model']);
        });
        Schema::dropIfExists('conn_thread_usages');
    }
};
