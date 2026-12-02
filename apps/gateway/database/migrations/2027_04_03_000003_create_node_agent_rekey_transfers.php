<?php

declare(strict_types=1);

use Illuminate\Database\Migrations\Migration;
use Illuminate\Database\Schema\Blueprint;
use Illuminate\Support\Facades\Schema;

return new class extends Migration
{
    public function up(): void
    {
        Schema::create('node_agent_rekey_transfers', function (Blueprint $table): void {
            $table->foreignId('operation_id')->primary()->constrained()->cascadeOnDelete();
            $table->text('sealed');
        });
    }

    public function down(): void
    {
        Schema::dropIfExists('node_agent_rekey_transfers');
    }
};
