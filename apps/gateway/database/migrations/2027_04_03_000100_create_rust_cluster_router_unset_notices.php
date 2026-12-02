<?php

declare(strict_types=1);

use Illuminate\Database\Migrations\Migration;
use Illuminate\Database\Schema\Blueprint;
use Illuminate\Support\Facades\Schema;

return new class extends Migration
{
    public function up(): void
    {
        Schema::create('rust_cluster_router_unset_notices', function (Blueprint $table): void {
            $table->foreignId('operation_id')->primary()->constrained('operations');
            $table->unsignedBigInteger('cluster_id');
            $table->unsignedBigInteger('created_notice_id');
            $table->unsignedBigInteger('updated_notice_id');
        });
    }

    public function down(): void
    {
        Schema::dropIfExists('rust_cluster_router_unset_notices');
    }
};
