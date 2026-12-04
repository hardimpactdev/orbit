<?php

declare(strict_types=1);

use App\Infrastructure\Swamp\SwampRunSubscriber;
use App\Models\Operation;
use Illuminate\Contracts\Console\Kernel;

require 'vendor/autoload.php';
$app = require 'bootstrap/app.php';
$app->make(Kernel::class)->bootstrap();
$id = (int) $argv[1];
$subscriber = app(SwampRunSubscriber::class);
$until = microtime(true) + 60;
do {
    $subscriber->follow($id);
    $subscriber->pass();
    if (Operation::findOrFail($id)->status->terminal()) {
        $subscriber->close();
        exit;
    }
    usleep(100000);
} while (microtime(true) < $until);
exit(1);
