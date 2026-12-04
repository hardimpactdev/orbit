<?php

declare(strict_types=1);

use Illuminate\Database\Migrations\Migration;
use Illuminate\Database\Schema\Blueprint;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\Facades\Schema;

return new class extends Migration
{
    public function up(): void
    {
        Schema::table('schedules', function (Blueprint $table): void {
            $table->string('runtime_owner')->nullable();
        });
        Schema::create('schedule_native_definitions', function (Blueprint $table): void {
            $table->string('schedule_id')->primary();
            $table->string('revision')->unique();
            $table->string('material_revision')->unique();
            $table->string('command_sha256');
            $table->string('placement_hash');
            $table->unsignedBigInteger('trigger_epoch')->default(0);
            $table->unsignedBigInteger('last_fire_sequence')->default(0);
            $table->foreign('schedule_id')->references('id')->on('schedules')->restrictOnDelete();
        });
        Schema::create('schedule_native_material', function (Blueprint $table): void {
            $table->string('schedule_id')->primary();
            $table->string('revision')->unique();
            $table->text('wrapped_key');
            $table->text('content');
            $table->foreign('schedule_id')->references('schedule_id')->on('schedule_native_definitions')->restrictOnDelete();
        });
        Schema::create('schedule_native_triggers', function (Blueprint $table): void {
            $table->string('schedule_id')->primary();
            $table->string('definition_revision');
            $table->unsignedBigInteger('epoch');
            $table->unsignedBigInteger('enabled_after');
            $table->unsignedBigInteger('cursor');
            $table->unsignedBigInteger('next_due')->index();
            $table->foreign('schedule_id')->references('schedule_id')->on('schedule_native_definitions')->restrictOnDelete();
        });
        DB::statement(<<<'SQL'
            CREATE VIEW schedule_native_effective AS
            SELECT trigger.*, schedule.calendar
            FROM schedule_native_triggers AS trigger
            JOIN schedule_native_definitions AS definition ON definition.schedule_id = trigger.schedule_id
                AND definition.revision = trigger.definition_revision AND definition.trigger_epoch = trigger.epoch
            JOIN schedules AS schedule ON schedule.id = definition.schedule_id
            WHERE schedule.runtime_owner = 'rust_schedule_v1' AND schedule.status = 'active' AND schedule.desired_timer_state = 'enabled'
            SQL);
        Schema::create('schedule_native_fires', function (Blueprint $table): void {
            $table->string('schedule_id');
            $table->unsignedBigInteger('sequence')->nullable();
            $table->unsignedBigInteger('trigger_epoch')->nullable();
            $table->unsignedBigInteger('due_at')->nullable();
            $table->unsignedBigInteger('operation_id')->nullable()->unique();
            $table->string('disposition');
            $table->unique(['schedule_id', 'trigger_epoch', 'due_at']);
            $table->unique(['schedule_id', 'sequence']);
        });
        Schema::create('schedule_native_lease', function (Blueprint $table): void {
            $table->unsignedInteger('id')->primary();
            $table->unsignedBigInteger('epoch');
            $table->string('worker');
            $table->unsignedBigInteger('expires_at');
            $table->unsignedBigInteger('started_at');
        });
    }

    public function down(): void
    {
        Schema::dropIfExists('schedule_native_lease');
        Schema::dropIfExists('schedule_native_fires');
        DB::statement('DROP VIEW IF EXISTS schedule_native_effective');
        Schema::dropIfExists('schedule_native_triggers');
        Schema::dropIfExists('schedule_native_material');
        Schema::dropIfExists('schedule_native_definitions');
        Schema::table('schedules', function (Blueprint $table): void {
            $table->dropColumn('runtime_owner');
        });
    }
};
