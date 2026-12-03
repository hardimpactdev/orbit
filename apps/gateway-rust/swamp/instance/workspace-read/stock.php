<?php

declare(strict_types=1);

use App\Infrastructure\Instances\ContainerWorkspaceRead;
use App\Models\Instance;
use Illuminate\Contracts\Console\Kernel;
use Illuminate\Support\Facades\DB;

require 'vendor/autoload.php';
$app = require 'bootstrap/app.php';
$app->make(Kernel::class)->bootstrap();

if ($argv[1] === 'prepare') {
    // All placement edits apply to a private fixture database, never to the Gateway store.
    DB::statement('VACUUM INTO ?', [$argv[2]]);
    config(['database.connections.sqlite.database' => $argv[2]]);
    DB::purge('sqlite');
    DB::statement('PRAGMA foreign_keys = OFF');
    foreach (DB::select("select name from sqlite_master where type='trigger'") as $trigger) {
        DB::unprepared('DROP TRIGGER "'.str_replace('"', '""', $trigger->name).'"');
    }
    $source = (int) $argv[3];
    $copy = (int) $argv[4];
    DB::table('instances')->where('id', $source)->update(['id' => $copy, 'name' => 'workspace-proof']);
    DB::table('instance_runtimes')->where('instance_id', $source)->update([
        'instance_id' => $copy, 'container_name' => 'instance-'.$copy,
        'workspace_baseline' => json_encode([
            'heads' => [$argv[5]], 'untracked' => ['baseline.txt'], 'stashes' => [],
        ], JSON_THROW_ON_ERROR),
    ]);

    return;
}

config(['database.connections.sqlite.database' => $argv[2]]);
DB::purge('sqlite');
$instance = Instance::query()->findOrFail((int) $argv[1]);
echo json_encode(app(ContainerWorkspaceRead::class)->read($instance), JSON_THROW_ON_ERROR).PHP_EOL;
