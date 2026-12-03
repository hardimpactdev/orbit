<?php

declare(strict_types=1);

use Illuminate\Database\Migrations\Migration;
use Illuminate\Database\Schema\Blueprint;
use Illuminate\Support\Facades\Schema;

return new class extends Migration
{
    public function up(): void
    {
        Schema::create('rust_broadcast_outbox', static function (Blueprint $table): void {
            $table->id();
            $table->string('event');
            $table->string('channel');
            $table->text('snapshot');
            $table->timestamp('created_at')->useCurrent();
        });
    }

    public function down(): void
    {
        Schema::dropIfExists('rust_broadcast_outbox');
    }
};
