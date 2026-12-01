<?php

declare(strict_types=1);

// Read-only re-render under the owning Rust Operation's Node hold.
if ($argc !== 2 || ! ctype_digit($argv[1])) {
    exit(2);
}
require 'vendor/autoload.php';
$app = require 'bootstrap/app.php';
$app->make(Illuminate\Contracts\Console\Kernel::class)->bootstrap();
$operation = App\Models\Operation::query()->findOrFail((int) $argv[1]);
if ($operation->kind !== 'route.update' || ! App\Infrastructure\Engine\RustEngineWorker::owns($operation)) {
    exit(2);
}
try {
    echo App\Domain\Routes\RouteUpdateEngineFlow::assertCurrent($operation), "\n";
} catch (App\Domain\Engine\EngineStepRefusal $error) {
    exit(1);
}
