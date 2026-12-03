<?php

declare(strict_types=1);

use App\Domain\Engine\MachineBus;
use App\Infrastructure\Swamp\SwampRunSubscriber;
use App\Models\Operation;
use Illuminate\Contracts\Console\Kernel;

require getcwd().'/vendor/autoload.php';
$app = require getcwd().'/bootstrap/app.php';
$app->make(Kernel::class)->bootstrap();
if ($argv[1] === 'actions') {
    echo json_encode(app(MachineBus::class)->nodeActions(2), JSON_THROW_ON_ERROR);
    exit;
}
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
throw new RuntimeException("No terminal projection for Operation $id");
