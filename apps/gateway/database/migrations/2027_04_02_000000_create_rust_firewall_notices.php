<?php

declare(strict_types=1);

use Illuminate\Database\Migrations\Migration;
use Illuminate\Database\Schema\Blueprint;
use Illuminate\Support\Facades\Schema;

return new class extends Migration
{
    public function up(): void
    {
        Schema::create('rust_firewall_notices', function (Blueprint $table): void {
            $table->id();
            $table->string('type');
            $table->json('notice');
            $table->boolean('fleet');
            $table->timestamp('created_at')->useCurrent();
        });
    }

    public function down(): void
    {
        Schema::dropIfExists('rust_firewall_notices');
    }
};
