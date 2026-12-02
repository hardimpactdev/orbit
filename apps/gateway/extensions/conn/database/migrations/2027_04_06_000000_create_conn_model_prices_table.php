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
            $table->timestamp('effective_from');
            $table->double('input');
            $table->double('cached_input');
            $table->double('cache_creation');
            $table->double('output');
            $table->string('source_url', 2048)->nullable();
            $table->timestamp('created_at')->nullable();
            $table->unique(['model', 'effective_from']);
            $table->index(['model', 'effective_from']);
        });

        $effectiveFrom = '2025-01-01 00:00:00';
        $createdAt = now()->utc()->format('Y-m-d H:i:s');
        $anthropic = 'https://docs.anthropic.com/en/docs/about-claude/pricing';
        $openai = 'https://openai.com/api/pricing/';

        DB::table('conn_model_prices')->insert([
            ['model' => 'claude-opus-5-5', 'effective_from' => $effectiveFrom, 'input' => 15.0, 'cached_input' => 1.5, 'cache_creation' => 18.75, 'output' => 75.0, 'source_url' => $anthropic, 'created_at' => $createdAt],
            ['model' => 'claude-sonnet-5-5', 'effective_from' => $effectiveFrom, 'input' => 3.0, 'cached_input' => 0.3, 'cache_creation' => 3.75, 'output' => 15.0, 'source_url' => $anthropic, 'created_at' => $createdAt],
            ['model' => 'claude-haiku-5-5', 'effective_from' => $effectiveFrom, 'input' => 0.8, 'cached_input' => 0.08, 'cache_creation' => 1.0, 'output' => 4.0, 'source_url' => $anthropic, 'created_at' => $createdAt],
            ['model' => 'claude-opus-4-6', 'effective_from' => $effectiveFrom, 'input' => 15.0, 'cached_input' => 1.5, 'cache_creation' => 18.75, 'output' => 75.0, 'source_url' => $anthropic, 'created_at' => $createdAt],
            ['model' => 'claude-sonnet-4-6', 'effective_from' => $effectiveFrom, 'input' => 3.0, 'cached_input' => 0.3, 'cache_creation' => 3.75, 'output' => 15.0, 'source_url' => $anthropic, 'created_at' => $createdAt],
            ['model' => 'claude-haiku-4-5', 'effective_from' => $effectiveFrom, 'input' => 1.0, 'cached_input' => 0.1, 'cache_creation' => 1.25, 'output' => 5.0, 'source_url' => $anthropic, 'created_at' => $createdAt],
            ['model' => 'gpt-5.6-luna', 'effective_from' => $effectiveFrom, 'input' => 2.5, 'cached_input' => 0.25, 'cache_creation' => 2.5, 'output' => 15.0, 'source_url' => $openai, 'created_at' => $createdAt],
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
