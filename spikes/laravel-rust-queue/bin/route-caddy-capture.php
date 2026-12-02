<?php

declare(strict_types=1);

// Read the then-current plan for an admitted manual build.
if ($argc !== 2 || ! ctype_digit($argv[1])) {
    exit(2);
}
require 'vendor/autoload.php';
$app = require 'bootstrap/app.php';
$app->make(Illuminate\Contracts\Console\Kernel::class)->bootstrap();
$operation = App\Models\Operation::query()->findOrFail((int) $argv[1]);
if ($operation->kind !== 'route.caddy_converge' || ! App\Infrastructure\Engine\RustEngineWorker::owns($operation)) {
    exit(2);
}

$plan = app(App\Domain\Routes\NativeCaddyPublicationInput::class)->forOperation($operation);
echo json_encode($plan['caddy_publication']['caddy'], JSON_THROW_ON_ERROR);
