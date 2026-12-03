<?php

declare(strict_types=1);

use App\Models\DatabaseConnection;
use App\Models\DatabaseServer;
use App\Models\Node;
use App\Models\Process;
use Illuminate\Contracts\Console\Kernel;

require 'vendor/autoload.php';
$app = require 'bootstrap/app.php';
$app->make(Kernel::class)->bootstrap();
$fixture = $argv[1];
$password = trim(stream_get_contents(STDIN));

foreach (['pgsql' => 'postgres:18', 'mysql' => 'mysql:8.4'] as $driver => $image) {
    $slug = $fixture.'-'.$driver;
    $process = Process::withoutEvents(fn () => Process::query()->create([
        'owner_type' => Node::class, 'owner_id' => 3, 'name' => $slug, 'runtime' => 'docker',
        'runtime_config' => ['image' => $image], 'desired_state' => 'running', 'status' => 'active',
    ]));
    $server = DatabaseServer::query()->create([
        'slug' => $slug, 'driver' => $driver, 'node_id' => 3, 'process_id' => $process->id,
        'tag' => explode(':', $image)[1], 'status' => 'active', 'port' => $driver === 'pgsql' ? 5432 : 3306,
        'root_password' => $password,
    ]);
    foreach (['php', 'rust'] as $leg) {
        DatabaseConnection::query()->create([
            'slug' => $slug.'-'.$leg, 'driver' => $driver, 'database_server_id' => $server->id,
            'database' => 'proof_'.$leg, 'username' => 'fixture', 'password' => $password,
        ]);
    }

    echo $driver.' orbit-process-'.$process->id.'-'.$slug."\n";
}
