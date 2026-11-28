<?php

declare(strict_types=1);

use App\Domain\Operations\OperationStatus;
use App\Domain\Operations\RoutePublicationHolds;
use App\Domain\Operations\RouteWriteNodes;
use Illuminate\Database\Migrations\Migration;
use Illuminate\Database\Schema\Blueprint;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\Facades\Schema;

/**
 * The Nodes a Route write changes files on (RouteWriteNodes::of), kept beside its input so the engine bind reads them without
 * the input (ORB-6343). Only an open or timed-out Route write can still fence a bind, so only those rows are filled here; every
 * later save fills its own row (Operation::booted).
 */
return new class extends Migration
{
    public function up(): void
    {
        Schema::table('operations', function (Blueprint $table): void {
            $table->json('write_nodes')->nullable();
        });
        DB::table('operations')->select(['id', 'input'])->whereIn('kind', RoutePublicationHolds::trackedKinds())
            ->where(static fn ($query) => $query->whereNotIn('status', OperationStatus::terminalValues())->orWhere('error_code', 'operation.timed_out'))
            ->orderBy('id')->each(static function (object $row): void {
                $input = json_decode((string) $row->input, true);
                DB::table('operations')->where('id', $row->id)->update(['write_nodes' => json_encode(RouteWriteNodes::of(is_array($input) ? $input : []))]);
            });
    }

    public function down(): void
    {
        Schema::table('operations', function (Blueprint $table): void {
            $table->dropColumn('write_nodes');
        });
    }
};
