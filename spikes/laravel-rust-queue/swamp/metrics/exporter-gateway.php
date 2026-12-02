<?php

declare(strict_types=1);

use App\Domain\Metrics\ExporterPreference;
use App\Domain\Metrics\ExporterPreferenceRepository;
use App\Infrastructure\Engine\GatewayBus;
use App\Infrastructure\Engine\NatsCredentials;
use App\Infrastructure\Swamp\SwampRunSubscriber;
use App\Models\Node;
use App\Models\Operation;
use Illuminate\Contracts\Console\Kernel as ConsoleKernel;
use Illuminate\Contracts\Http\Kernel;
use Illuminate\Http\Request;
use Illuminate\Support\Facades\DB;

[, $checkout, $mode, $verb] = $argv;
$leg = getcwd();
chdir($checkout);
require 'vendor/autoload.php';
$app = require 'bootstrap/app.php';
$app->make(ConsoleKernel::class)->bootstrap();
set_exception_handler(static function (Throwable $exception): never {
    fwrite(STDERR, 'Metrics proof failed at line '.$exception->getLine().' ('.$exception::class.")\n");
    exit(1);
});

$preferences = app(ExporterPreferenceRepository::class);
if ($mode === 'seed') {
    $makeNode = static fn (string $name, string $address): Node => Node::withoutEvents(fn () => Node::query()->create([
        'name' => $name, 'wireguard_ip' => $address, 'public_ssh_host' => $address, 'status' => 'active',
        'platform' => 'linux', 'user' => 'orbit', 'ssh_host_fingerprint' => 'SHA256:fixture',
        'ssh_host_key_type' => 'ssh-ed25519', 'ssh_host_key' => 'fixture',
    ]));
    $gateway = $makeNode('metrics-proof-gateway', '127.0.0.1');
    $gateway->roles()->create(['role' => 'gateway', 'status' => 'active']);
    $gateway->roles()->create(['role' => 'swamp', 'status' => 'active']);
    $target = $makeNode('metrics-proof-target', '127.0.0.2');
    $preferences->put($target->id, $verb === 'enable' ? ExporterPreference::Disabled : ExporterPreference::Enabled);
    exit;
}
if ($mode === 'bus') {
    $seed = NatsCredentials::newSeed();
    file_put_contents("$leg/account.seed", $seed."\n");
    file_put_contents("$leg/gateway.seed", NatsCredentials::userSeed($seed, 'gateway'));
    exit;
}
if ($mode === 'config') {
    echo str_replace('/var/lib/nats', "$leg/nats-data", GatewayBus::config());
    exit;
}

$kernel = $app->make(Kernel::class);
function callApi(Kernel $kernel, string $method, string $url): array
{
    $headers = ['REMOTE_ADDR' => '127.0.0.1', 'HTTP_ACCEPT' => 'application/json'];
    $start = $method !== 'GET';
    if ($start) {
        $headers['HTTP_IDEMPOTENCY_KEY'] = 'metrics-exporter-proof';
        $headers['CONTENT_TYPE'] = 'application/json';
    }
    $request = Request::create($url, $method, server: $headers, content: $start ? '{}' : null);
    $response = $kernel->handle($request);
    $kernel->terminate($request, $response);

    return [$response->getStatusCode(), json_decode($response->getContent(), true, flags: JSON_THROW_ON_ERROR)];
}
$method = $verb === 'enable' ? 'PUT' : 'DELETE';
$path = '/api/v1/metrics/exporters/2';
[$admit, $body] = callApi($kernel, $method, $path);
if ($admit !== 202) {
    fwrite(STDERR, 'Unexpected admission '.$admit.' '.($body['error']['code'] ?? '')."\n");
    exit(1);
}
$id = $body['data']['id'];
$subscriber = $mode === 'php' ? app(SwampRunSubscriber::class) : null;
$until = microtime(true) + 35;
try {
    do {
        $subscriber?->follow($id);
        $subscriber?->pass();
        $row = Operation::query()->findOrFail($id);
        if ($row->status->terminal()) {
            break;
        }
        usleep(100_000);
    } while (microtime(true) < $until);
} finally {
    $subscriber?->close();
}
if ($row->status->value !== 'succeeded') {
    fwrite(STDERR, 'Terminal status '.$row->status->value.' '.($row->error_code ?? '')."\n");
    exit(1);
}
[$read, $compact] = callApi($kernel, 'GET', "/api/v1/operations/$id");
[$replay, $again] = callApi($kernel, $method, $path);
$runId = $row->state['swamp_run_id'] ?? '';
$runtime = match (true) {
    ($row->state['engine']['owner'] ?? null) === 'rust' && $runId === "engine-$id" => 'rust',
    preg_match('/^[a-f0-9-]{36}$/D', $runId) === 1 => 'swamp',
    default => 'unknown',
};
echo json_encode([
    'admission' => $admit, 'initial_status' => $body['data']['status'],
    'read' => $read, 'status' => $compact['data']['status'], 'replay' => $replay,
    'same_operation' => $again['data']['id'] === $id,
    'operations' => Operation::query()->count(), 'engine_steps' => DB::table('operation_engine_steps')->count(),
    'preference' => $preferences->get(2)?->value, 'result' => $compact['data']['result'], 'runtime' => $runtime,
], JSON_THROW_ON_ERROR);
