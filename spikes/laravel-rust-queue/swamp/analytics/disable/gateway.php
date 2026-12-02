<?php

declare(strict_types=1);

use App\Domain\Broadcasting\RecordBroadcast;
use App\Infrastructure\Engine\RustFirewallNotices;
use App\Models\Operation;
use App\Models\Setting;
use Illuminate\Contracts\Console\Kernel as ConsoleKernel;
use Illuminate\Contracts\Http\Kernel;
use Illuminate\Http\Request;
use Illuminate\Support\Facades\DB;

[, $checkout, $owner] = $argv;
chdir($checkout);
require 'vendor/autoload.php';
$app = require 'bootstrap/app.php';
$app->make(ConsoleKernel::class)->bootstrap();
set_exception_handler(static function (Throwable $exception): never {
    fwrite(STDERR, 'Analytics proof failed at line '.$exception->getLine().' ('.$exception::class.")\n");
    exit(1);
});

$notices = [];
$app['events']->listen(RecordBroadcast::class, static function (RecordBroadcast $event) use (&$notices): void {
    if (($event->data['kind'] ?? null) === 'analytics.disable') {
        $notices[] = [$event->channel, $event->data['status']];
    }
});
$kernel = $app->make(Kernel::class);
function callApi(Kernel $kernel, string $method, string $url, ?string $body = null): array
{
    $headers = ['REMOTE_ADDR' => '127.0.0.1', 'HTTP_ACCEPT' => 'application/json'];
    if ($body !== null) {
        $headers['HTTP_IDEMPOTENCY_KEY'] = 'analytics-detach-proof';
        $headers['CONTENT_TYPE'] = 'application/json';
    }
    $request = Request::create($url, $method, server: $headers, content: $body);
    $response = $kernel->handle($request);
    $kernel->terminate($request, $response);

    return [$response->getStatusCode(), json_decode($response->getContent(), true, flags: JSON_THROW_ON_ERROR)];
}

$path = '/api/v1/instances/1/analytics';
[$admit, $body] = callApi($kernel, 'DELETE', $path, '{}');
if ($admit !== 202) {
    throw new RuntimeException('Unexpected admission '.$admit.' '.($body['error']['code'] ?? ''));
}
$id = $body['data']['id'];
if ($owner === 'rust') {
    app(RustFirewallNotices::class)->relay();
}
$admissionNotices = $notices;
[$replay, $again] = callApi($kernel, 'DELETE', $path, '{}');
[$viewStatus, $view] = callApi($kernel, 'GET', $path);
if ($viewStatus !== 200 || (Operation::query()->findOrFail($id)->worker === 'rust') !== ($owner === 'rust')) {
    throw new RuntimeException('Unexpected view or Operation owner');
}
[$read, $compact] = callApi($kernel, 'GET', "/api/v1/operations/$id");
$operation = Operation::query()->findOrFail($id);
$observed = [
    'admission' => $admit,
    'replay' => $replay,
    'same_operation' => ($again['data']['id'] ?? null) === $id,
    'read' => $read,
    'status' => $body['data']['status'],
    'result' => $compact['data']['result'] ?? null,
    'version' => $operation->operation_version,
    'operations' => Operation::query()->count(),
    'site_detached' => ! Setting::query()->where('scope_type', 'gateway')->where('key', 'analytics.site.1')->exists(),
    'retained_settings' => Setting::query()->count(),
    'retained_routes' => DB::table('routes')->count(),
    'retained_targets' => DB::table('route_targets')->count(),
    'tracking_hosts' => $view['data']['hosts'],
    'enabled' => $view['data']['enabled'],
    'native_run_absent' => ($body['data']['run_id'] ?? null) === null,
    'pending_notices' => DB::table('rust_firewall_notices')->count(),
    'notices' => $admissionNotices,
];
echo json_encode($observed, JSON_THROW_ON_ERROR);
