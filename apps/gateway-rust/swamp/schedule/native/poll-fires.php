<?php

declare(strict_types=1);

use App\Infrastructure\Swamp\SwampScheduledResults;
use Illuminate\Contracts\Console\Kernel;

require 'vendor/autoload.php';
$app = require 'bootstrap/app.php';
$app->make(Kernel::class)->bootstrap();

$poll = app(SwampScheduledResults::class);
$until = hrtime(true) + 180_000_000_000;
do {
    $poll->poll();
    sleep(2);
} while (hrtime(true) < $until);
