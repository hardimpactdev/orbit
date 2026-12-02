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
    $intent = $operation->input['route_update'];
    $revision = $intent['plan']['r3'] ?? null;
    if (is_array($revision) && $revision['resume'] === false) {
        $node = App\Models\Node::query()->findOrFail($operation->node_id);
        $before = app(App\Infrastructure\Caddy\Build\NodeCaddyfileRenderer::class)->render($node);
        if (! $before->buildable() || hash('sha256', $before->content) !== $revision['prior_sha256']) {
            exit(1);
        }
    }
    echo App\Domain\Routes\RouteUpdateEngineFlow::assertCurrent($operation), "\n";
} catch (App\Domain\Engine\EngineStepRefusal $error) {
    exit(1);
}
