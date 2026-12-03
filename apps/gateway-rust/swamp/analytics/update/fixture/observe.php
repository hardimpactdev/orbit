<?php

declare(strict_types=1);

use App\Domain\Analytics\AnalyticsRoleSettingsRepository;
use App\Domain\Analytics\PlausibleProcess;
use App\Domain\Processes\ProcessTargetResolver;
use App\Infrastructure\Processes\DockerProcessRenderer;
use App\Jobs\Operations\ReconcileSwampOperations;
use App\Models\Node;
use App\Models\Operation;
use Illuminate\Contracts\Console\Kernel;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\Facades\Http;

[$script, $base, $mode] = $argv;
function confirm(bool $ok, string $check): void
{
    if (! $ok) {
        fwrite(STDERR, "analytics fixture: {$check}\n");
        exit(1);
    }
}
confirm(preg_match('#^/home/orbit/analytics-pair-[a-zA-Z0-9]{8}/bundle/runs/analytics-[a-z0-9]{8}-(stock-php|rust)$#D', $base) === 1
    && getenv('DB_DATABASE') === "$base/gateway.sqlite", 'disposable-store');
require 'vendor/autoload.php';
$app = require 'bootstrap/app.php';
$app->make(Kernel::class)->bootstrap();
set_exception_handler(static function (Throwable $failure): never {
    fwrite(STDERR, 'analytics fixture: exception at line '.$failure->getLine()."\n");
    exit(1);
});
$version = '3.2.1';
$previous = '3.2.0';
$settings = app(AnalyticsRoleSettingsRepository::class);

if ($mode === 'seed') {
    $host = Node::query()->findOrFail(1);
    $host->roles()->create(['role' => 'analytics', 'status' => 'active']);
    $environment = [];
    foreach (file("$base/plausible.env", FILE_IGNORE_NEW_LINES | FILE_SKIP_EMPTY_LINES) ?: [] as $line) {
        [$name, $value] = explode('=', $line, 2);
        $environment[$name] = $value;
    }
    $process = $host->processes()->create([
        'name' => PlausibleProcess::NAME,
        'runtime' => 'docker',
        'runtime_config' => ['image' => PlausibleProcess::IMAGE.':v'.$previous, 'command' => PlausibleProcess::Startup,
            'environment' => $environment, 'ports' => [], 'volumes' => []],
        'restart_policy' => 'unless-stopped', 'desired_state' => 'running', 'status' => 'active',
    ]);
    $settings->storeVersion($host, $previous);
    $candidate = clone $process;
    $candidate->runtime_config = [...$process->runtime_config, 'image' => PlausibleProcess::IMAGE.':v'.$version];
    $renderer = app(DockerProcessRenderer::class);
    echo json_encode(['name' => $renderer->containerName($process), 'id' => $process->id,
        'spec' => $renderer->specHash($candidate, app(ProcessTargetResolver::class)->forInstallation($process))], JSON_THROW_ON_ERROR);
    exit;
}

confirm(in_array($mode, ['rust', 'stock-php'], true), 'owner');
$node = Node::query()->findOrFail(1);
$process = $node->processes()->where('name', PlausibleProcess::NAME)->sole();
$request = static fn () => Http::acceptJson()->withoutRedirecting()->timeout(6)
    ->withOptions(['verify' => "$base/cert.pem", 'proxy' => ''])
    ->withHeaders(['Idempotency-Key' => 'analytics-update-already-applied']);
$started = hrtime(true);
$admission = $request()->post('https://127.0.0.2:18443/api/v1/analytics/update', ['version' => $version]);
$id = $admission->json('data.id');
confirm($admission->status() === 202 && is_int($id), 'admission-'.$admission->status());
$operation = Operation::query()->findOrFail($id);
$activity = DB::table('activity_log')->where('request_id', $admission->header('X-Orbit-Request-Id'))->sole();
confirm($activity->status === 'succeeded' && $activity->command === 'analytics:update'
    && ! str_contains((string) $activity->properties, 'SECRET_KEY_BASE'), 'single-redacted-activity');
if ($mode === 'rust') {
    confirm(str_contains((string) file_get_contents("$base/rust-http.log"), '["POST","/api/v1/analytics/update","127.0.0.1",202]'),
        'public-rust-admission');
}

confirm(($operation->state['engine']['owner'] ?? null) === ($mode === 'rust' ? 'rust' : null), 'actual-owner');
for ($attempt = 0; $attempt < 100 && ! $operation->status->terminal(); $attempt++) {
    if ($mode === 'stock-php') {
        $app->call([new ReconcileSwampOperations, 'handle']);
    }
    usleep(1_000_000);
    $operation->refresh();
}
$elapsed = (int) ((hrtime(true) - $started) / 1_000_000);
$result = ['ready' => true, 'version' => $version, 'previous_version' => $previous];
confirm($operation->status->value === 'succeeded' && $operation->result === $result, 'terminal-'.$operation->status->value);
$receipt = $request()->get('https://127.0.0.2:18443/api/v1/operations/'.$id);
$replay = $request()->post('https://127.0.0.2:18443/api/v1/analytics/update', ['version' => $version]);
confirm($receipt->ok() && $receipt->json('data.result') === $result, 'public-result');
confirm($replay->status() === 202 && $replay->json('data.id') === $id, 'same-operation');
confirm($process->refresh()->runtime_config['image'] === PlausibleProcess::IMAGE.':v'.$version
    && $settings->version($node) === $version && $operation->lock_key === null, 'version-and-fence');
echo json_encode(['owner' => $mode, 'status' => 'succeeded', 'http_status' => 202, 'result' => $result,
    'run_id' => $operation->state['swamp_run_id'], 'same_receipt' => true, 'fence_released' => true, 'version_projected' => true,
    'engine_steps' => DB::table('operation_engine_steps')->where('operation_id', $id)->count(), 'terminal_ms' => $elapsed], JSON_THROW_ON_ERROR);
