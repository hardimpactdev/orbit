<?php

declare(strict_types=1);

use Illuminate\Database\Migrations\Migration;
use Illuminate\Database\Schema\Blueprint;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\Facades\Schema;

/**
 * Append-only, effective-dated model list prices for API-equivalent USD cost estimation
 * (docs/reference/conn.md#model-prices).
 */
return new class extends Migration
{
    public function up(): void
    {
        Schema::create('conn_model_prices', function (Blueprint $table): void {
            $table->id();
            $table->string('model');
            $table->string('effective_from', 32);
            $table->double('input');
            $table->double('cached_input');
            $table->double('cache_creation');
            $table->double('output');
            $table->string('source_url', 2048)->nullable();
            $table->timestamp('created_at')->nullable();
            $table->unique(['model', 'effective_from']);
            $table->index(['model', 'effective_from']);
        });

        $effectiveFrom = '2025-01-01T00:00:00.000000Z';
        $createdAt = now()->utc()->format('Y-m-d H:i:s');
        $anthropic = 'https://platform.claude.com/docs/en/about-claude/pricing';
        $openai = 'https://developers.openai.com/api/docs/pricing';

        DB::table('conn_model_prices')->insert([
            ['model' => 'claude-fable-5-2', 'effective_from' => $effectiveFrom, 'input' => 8.0, 'cached_input' => 0.2, 'cache_creation' => 10.0, 'output' => 40.0, 'source_url' => $anthropic, 'created_at' => $createdAt],
            ['model' => 'claude-fable-5-1', 'effective_from' => $effectiveFrom, 'input' => 10.0, 'cached_input' => 0.25, 'cache_creation' => 12.5, 'output' => 50.0, 'source_url' => $anthropic, 'created_at' => $createdAt],
            ['model' => 'claude-fable-5', 'effective_from' => $effectiveFrom, 'input' => 10.0, 'cached_input' => 1.0, 'cache_creation' => 12.5, 'output' => 50.0, 'source_url' => $anthropic, 'created_at' => $createdAt],
            ['model' => 'claude-opus-5-5', 'effective_from' => $effectiveFrom, 'input' => 4.0, 'cached_input' => 0.2, 'cache_creation' => 5.0, 'output' => 20.0, 'source_url' => $anthropic, 'created_at' => $createdAt],
            ['model' => 'claude-opus-5', 'effective_from' => $effectiveFrom, 'input' => 5.0, 'cached_input' => 0.5, 'cache_creation' => 6.25, 'output' => 25.0, 'source_url' => $anthropic, 'created_at' => $createdAt],
            ['model' => 'claude-opus-4-8', 'effective_from' => $effectiveFrom, 'input' => 5.0, 'cached_input' => 0.5, 'cache_creation' => 6.25, 'output' => 25.0, 'source_url' => $anthropic, 'created_at' => $createdAt],
            ['model' => 'claude-opus-4-7', 'effective_from' => $effectiveFrom, 'input' => 5.0, 'cached_input' => 0.5, 'cache_creation' => 6.25, 'output' => 25.0, 'source_url' => $anthropic, 'created_at' => $createdAt],
            ['model' => 'claude-opus-4-6', 'effective_from' => $effectiveFrom, 'input' => 5.0, 'cached_input' => 0.5, 'cache_creation' => 6.25, 'output' => 25.0, 'source_url' => $anthropic, 'created_at' => $createdAt],
            ['model' => 'claude-opus-4-5', 'effective_from' => $effectiveFrom, 'input' => 5.0, 'cached_input' => 0.5, 'cache_creation' => 6.25, 'output' => 25.0, 'source_url' => $anthropic, 'created_at' => $createdAt],
            ['model' => 'claude-sonnet-5-5', 'effective_from' => $effectiveFrom, 'input' => 2.0, 'cached_input' => 0.1, 'cache_creation' => 2.5, 'output' => 10.0, 'source_url' => $anthropic, 'created_at' => $createdAt],
            ['model' => 'claude-sonnet-5', 'effective_from' => $effectiveFrom, 'input' => 2.0, 'cached_input' => 0.2, 'cache_creation' => 2.5, 'output' => 10.0, 'source_url' => $anthropic, 'created_at' => $createdAt],
            ['model' => 'claude-sonnet-4-6', 'effective_from' => $effectiveFrom, 'input' => 3.0, 'cached_input' => 0.3, 'cache_creation' => 3.75, 'output' => 15.0, 'source_url' => $anthropic, 'created_at' => $createdAt],
            ['model' => 'claude-haiku-5-5', 'effective_from' => $effectiveFrom, 'input' => 0.1, 'cached_input' => 0.01, 'cache_creation' => 0.125, 'output' => 0.5, 'source_url' => $anthropic, 'created_at' => $createdAt],
            ['model' => 'claude-haiku-4-5', 'effective_from' => $effectiveFrom, 'input' => 1.0, 'cached_input' => 0.1, 'cache_creation' => 1.25, 'output' => 5.0, 'source_url' => $anthropic, 'created_at' => $createdAt],
            ['model' => 'gpt-6.2-astra', 'effective_from' => $effectiveFrom, 'input' => 8.0, 'cached_input' => 0.4, 'cache_creation' => 10.0, 'output' => 40.0, 'source_url' => $openai, 'created_at' => $createdAt],
            ['model' => 'gpt-6.2-sol', 'effective_from' => $effectiveFrom, 'input' => 2.0, 'cached_input' => 0.1, 'cache_creation' => 2.5, 'output' => 10.0, 'source_url' => $openai, 'created_at' => $createdAt],
            ['model' => 'gpt-6-astra', 'effective_from' => $effectiveFrom, 'input' => 10.0, 'cached_input' => 1.0, 'cache_creation' => 12.5, 'output' => 50.0, 'source_url' => $openai, 'created_at' => $createdAt],
            ['model' => 'gpt-6.1-sol', 'effective_from' => $effectiveFrom, 'input' => 2.0, 'cached_input' => 0.1, 'cache_creation' => 2.5, 'output' => 10.0, 'source_url' => $openai, 'created_at' => $createdAt],
            ['model' => 'gpt-6.1-terra', 'effective_from' => $effectiveFrom, 'input' => 1.0, 'cached_input' => 0.05, 'cache_creation' => 1.25, 'output' => 5.0, 'source_url' => $openai, 'created_at' => $createdAt],
            ['model' => 'gpt-6-luna', 'effective_from' => $effectiveFrom, 'input' => 0.1, 'cached_input' => 0.01, 'cache_creation' => 0.125, 'output' => 0.5, 'source_url' => $openai, 'created_at' => $createdAt],
            ['model' => 'gpt-6-sol', 'effective_from' => $effectiveFrom, 'input' => 2.0, 'cached_input' => 0.2, 'cache_creation' => 2.5, 'output' => 10.0, 'source_url' => $openai, 'created_at' => $createdAt],
            ['model' => 'gpt-5.6-sol', 'effective_from' => $effectiveFrom, 'input' => 5.0, 'cached_input' => 0.5, 'cache_creation' => 6.25, 'output' => 30.0, 'source_url' => $openai, 'created_at' => $createdAt],
            ['model' => 'gpt-5.6-terra', 'effective_from' => $effectiveFrom, 'input' => 2.0, 'cached_input' => 0.2, 'cache_creation' => 2.5, 'output' => 12.0, 'source_url' => $openai, 'created_at' => $createdAt],
            ['model' => 'gpt-5.6-luna', 'effective_from' => $effectiveFrom, 'input' => 0.2, 'cached_input' => 0.02, 'cache_creation' => 0.25, 'output' => 1.2, 'source_url' => $openai, 'created_at' => $createdAt],
            ['model' => 'gpt-5.5', 'effective_from' => $effectiveFrom, 'input' => 5.0, 'cached_input' => 0.5, 'cache_creation' => 5.0, 'output' => 30.0, 'source_url' => $openai, 'created_at' => $createdAt],
            ['model' => 'gpt-5.4', 'effective_from' => $effectiveFrom, 'input' => 2.5, 'cached_input' => 0.25, 'cache_creation' => 2.5, 'output' => 15.0, 'source_url' => $openai, 'created_at' => $createdAt],
            ['model' => 'gpt-5.4-mini', 'effective_from' => $effectiveFrom, 'input' => 0.75, 'cached_input' => 0.075, 'cache_creation' => 0.75, 'output' => 4.5, 'source_url' => $openai, 'created_at' => $createdAt],
            ['model' => 'gpt-5.3-codex', 'effective_from' => $effectiveFrom, 'input' => 1.75, 'cached_input' => 0.175, 'cache_creation' => 1.75, 'output' => 14.0, 'source_url' => $openai, 'created_at' => $createdAt],
            ['model' => 'gpt-5.2-codex', 'effective_from' => $effectiveFrom, 'input' => 1.75, 'cached_input' => 0.175, 'cache_creation' => 1.75, 'output' => 14.0, 'source_url' => $openai, 'created_at' => $createdAt],
        ]);
    }

    public function down(): void
    {
        Schema::dropIfExists('conn_model_prices');
    }
};
