<?php

declare(strict_types=1);

use Illuminate\Database\Migrations\Migration;
use Illuminate\Database\Schema\Blueprint;
use Illuminate\Support\Facades\Schema;

return new class extends Migration
{
    public function up(): void
    {
        // The outgoing Gateway still writes launch intents, retries and wake notices during drain and rollback.
        Schema::table('executor_wake_notices', function (Blueprint $table): void {
            $table->boolean('reconcile_conn')->default(false)->change();
        });
    }
};
