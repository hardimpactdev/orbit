<?php

declare(strict_types=1);

require 'vendor/autoload.php';
$app = require 'bootstrap/app.php';
$app->make(Illuminate\Contracts\Console\Kernel::class)->bootstrap();
$bus = app(App\Infrastructure\Engine\EngineBus::class);
emit([
    'node' => 2,
    'features' => $bus->nodeFeatures(2),
    'actions' => $bus->nodeActions(2),
    'clock_synchronized' => $bus->nodeClock(2),
]);

function emit(array $record): void
{
    echo json_encode($record, JSON_THROW_ON_ERROR), "\n";
}
