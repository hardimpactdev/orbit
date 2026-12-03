<?php

declare(strict_types=1);

use Illuminate\Database\Migrations\Migration;
use Illuminate\Database\Schema\Blueprint;
use Illuminate\Support\Facades\Schema;

return new class extends Migration
{
    public function up(): void
    {
        Schema::create('fleet_publication_leases', static function (Blueprint $table): void {
            $table->foreignId('node_id')->primary()->constrained('nodes')->cascadeOnDelete();
            $table->foreignId('operation_id')->constrained('operations')->cascadeOnDelete();
            $table->index('operation_id');
        });
    }

    public function down(): void
    {
        Schema::dropIfExists('fleet_publication_leases');
    }
};
