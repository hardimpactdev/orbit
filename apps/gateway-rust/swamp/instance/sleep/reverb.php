<?php

declare(strict_types=1);

use Illuminate\Contracts\Console\Kernel;

require 'vendor/autoload.php';
$app = require 'bootstrap/app.php';
$kernel = $app->make(Kernel::class);
$kernel->bootstrap();
$tenant = json_decode(file_get_contents($argv[1]), true, flags: JSON_THROW_ON_ERROR);
config(['reverb.apps.provider' => 'config', 'reverb.apps.apps' => [[
    'app_id' => $tenant['id'], 'key' => $tenant['key'], 'secret' => $tenant['secret'],
    'allowed_origins' => ['*'], 'ping_interval' => 60, 'activity_timeout' => 30, 'max_message_size' => 65_536,
    'accept_client_events_from' => 'members',
]]]);
exit($kernel->call('reverb:start', ['--host' => '127.0.0.1', '--port' => 18080], new Symfony\Component\Console\Output\ConsoleOutput));
