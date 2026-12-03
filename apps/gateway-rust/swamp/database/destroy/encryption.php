<?php

declare(strict_types=1);

require 'vendor/autoload.php';
$app = require 'bootstrap/app.php';
$app->make(Illuminate\Contracts\Console\Kernel::class)->bootstrap();

// This goes only to a mode-0600 staging file, which is removed after sourcing.
foreach ([
    'APP_KEY' => config('app.key'),
    'APP_CIPHER' => config('app.cipher'),
    'ORBIT_SWAMP_SSH_PUBLIC_KEY' => config('swamp.ssh_public_key'),
    'APP_PREVIOUS_KEYS' => implode(',', config()->array('app.previous_keys')),
] as $name => $value) {
    echo 'export ', $name, '=', escapeshellarg($value ?? ''), PHP_EOL;
}
