<?php

declare(strict_types=1);

use App\Jobs\Operations\StartAdmittedSwampRun;
use App\Models\Operation;
use Illuminate\Contracts\Console\Kernel;
use Illuminate\Support\Facades\Bus;
use Illuminate\Support\Facades\DB;

$gateway = getenv('HOME').'/orbit/apps/gateway';
require $gateway.'/vendor/autoload.php';
$app = require $gateway.'/bootstrap/app.php';
$app->make(Kernel::class)->bootstrap();

$id = (int) $argv[1];
$operation = Operation::query()->whereKey($id)->where('idempotency_key', $argv[2])
    ->whereIn('kind', ['database.create', 'database.destroy', 'database.update', 'database_user.create', 'database_server.create', 'database_server.close', 'database_server.destroy'])->where('state->swamp_start->owner', 'swamp')
    ->firstOrFail();
if (! DB::table('rust_firewall_starts')->where('operation_id', $id)->exists()) {
    exit(1);
}
Bus::dispatch(new StartAdmittedSwampRun($operation->id));
DB::table('rust_firewall_starts')->where('operation_id', $id)->delete();
