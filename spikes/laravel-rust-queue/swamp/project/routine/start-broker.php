<?php

declare(strict_types=1);

use App\Infrastructure\Engine\NatsCredentials;

require 'vendor/autoload.php';

$root = $argv[1];
$seed = NatsCredentials::userSeed(NatsCredentials::newSeed(), 'project-proof');
file_put_contents($root.'/worker.seed', $seed);
$key = NatsCredentials::publicKey($seed);
file_put_contents($root.'/nats.conf', <<<CONF
host: 127.0.0.1
port: -1
ports_file_dir: "$root"
authorization { users: [{nkey: "$key"}] }
jetstream { store_dir: "$root/jetstream" }
CONF);
