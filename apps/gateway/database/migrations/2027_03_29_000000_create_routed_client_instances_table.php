<?php

declare(strict_types=1);

use Illuminate\Database\Migrations\Migration;
use Illuminate\Database\Schema\Blueprint;
use Illuminate\Support\Facades\Schema;

/**
 * The Conn provider instances the routed-client converge owns on each agent Node, with the digest of what it last applied
 * (docs/decisions/0274-provision-routed-agent-clients-on-agent-nodes.md#r5-ownership-of-conn-instances).
 */
return new class extends Migration
{
    public function up(): void
    {
        Schema::create('routed_client_instances', static function (Blueprint $table): void {
            $table->id();
            $table->foreignId('node_id')->constrained('nodes')->cascadeOnDelete();
            // The Conn Server registration the instance was applied to: a replacement server owns nothing of the one before.
            $table->string('environment_id');
            $table->string('instance_id');
            // The digest of the instance last applied enabled; null once the converge disabled it.
            $table->string('digest')->nullable();
            $table->timestamps();
            $table->unique(['node_id', 'environment_id', 'instance_id']);
        });
    }
};
