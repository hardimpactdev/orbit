<?php

declare(strict_types=1);

use App\Domain\Metrics\MetricsMutationFence;
use App\Domain\Settings\SettingRepository;
use App\Domain\Settings\SettingScope;
use App\Domain\Settings\SettingScopeType;
use App\Domain\Settings\SettingValueProtection;
use App\Infrastructure\Metrics\NativeMetricsCredentialManager;
use App\Jobs\Operations\ReconcileSwampOperations;
use App\Models\Node;
use App\Models\Operation;
use App\Models\Setting;
use Illuminate\Contracts\Console\Kernel;
use Illuminate\Http\Client\Response;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\Facades\Http;

function requireObservation(bool $matches, string $check): void
{
    if (! $matches) {
        fwrite(STDERR, "metrics-credentials fixture: {$check}\n");
        exit(1);
    }
}

function gateway(string $base, string $path, string $method = 'GET'): Response
{
    $request = Http::acceptJson()->withoutRedirecting()->timeout(5)
        ->withOptions(['verify' => "$base/cert.pem", 'proxy' => '']);
    if ($method === 'POST') {
        $request = $request->withHeader('Idempotency-Key', 'rotate-grafana-admin-once')->withBody('{}', 'application/json');
    }

    return $request->send($method, 'https://127.0.0.2:18443/api/v1/'.$path);
}

function login(#[SensitiveParameter] string $password): Response
{
    return Http::acceptJson()->withoutRedirecting()->timeout(5)->withOptions(['proxy' => ''])
        ->withBasicAuth('admin', $password)->get('http://127.0.0.3:3000/api/user');
}

try {
    $mode = $argv[1] ?? '';
    $base = realpath($argv[2] ?? '');
    requireObservation(is_string($base) && str_starts_with($base, '/home/orbit/')
        && getenv('ORBIT_HOME') === "$base/orbit" && getenv('DB_DATABASE') === "$base/gateway.sqlite", 'disposable-store-required');
    require 'vendor/autoload.php';
    $app = require 'bootstrap/app.php';
    $app->make(Kernel::class)->bootstrap();

    $target = Node::query()->where('name', 'target')->where('wireguard_ip', '127.0.0.3')->sole();
    $scope = new SettingScope(SettingScopeType::Node, $target->id);
    $settings = app(SettingRepository::class);
    $activeKey = NativeMetricsCredentialManager::ActivePasswordKey;
    $pendingKey = NativeMetricsCredentialManager::PendingPasswordKey;
    if ($mode === 'seed') {
        $knownHost = explode(' ', trim((string) file_get_contents("$base/host.pub")));
        $rawPin = base64_decode($knownHost[1] ?? '', true);
        requireObservation($knownHost[0] === 'ssh-ed25519' && is_string($rawPin) && $rawPin !== '', 'fixture-host-key');
        $target->forceFill(['ssh_host_key_type' => $knownHost[0], 'ssh_host_key' => $knownHost[1],
            'ssh_host_fingerprint' => 'SHA256:'.rtrim(base64_encode(hash('sha256', $rawPin, true)), '=')])->saveQuietly();
        $target->roles()->create(['role' => 'metrics', 'status' => 'active']);
        requireObservation((fileperms("$base/grafana-password") & 0077) === 0, 'private-fixture-password-file');
        $secret = trim((string) file_get_contents("$base/grafana-password"));
        requireObservation($secret !== '', 'fixture-password-present');
        $settings->put($scope, $activeKey, $secret, SettingValueProtection::Secret);
        exit;
    }

    $owner = $argv[3] ?? '';
    requireObservation($mode === 'observe' && in_array($owner, ['stock-php', 'rust'], true), 'known-observation-mode');
    $health = Http::acceptJson()->withoutRedirecting()->timeout(5)->withOptions(['proxy' => ''])
        ->get('http://127.0.0.3:3000/api/health');
    requireObservation($health->status() === 200 && $health->json('version') === '12.1.1'
        && $health->json('database') === 'ok', 'pinned-grafana-fixture');
    $old = $settings->get($scope, $activeKey);
    requireObservation(is_string($old) && $old !== '' && $settings->get($scope, $pendingKey) === null, 'clean-credential-generation');
    $initial = login($old);
    requireObservation($initial->status() === 200 && $initial->json('login') === 'admin'
        && $initial->json('isGrafanaAdmin') === true, 'initial-admin-login');

    if ($owner === 'rust') {
        $url = 'https://127.0.0.2:18443';
        $client = static fn () => Http::acceptJson()->withoutRedirecting()->timeout(5)
            ->withOptions(['verify' => "$base/cert.pem", 'proxy' => '']);
        $activityCount = static fn (): int => DB::table('activity_log')->where('command', 'metrics:credentials:reset')->count();
        foreach ([
            '127.0.0.3' => 'node_access.required',
            '127.0.0.4' => 'peer.identity_unknown',
            '127.0.0.5' => 'peer.identity_unknown',
        ] as $peer => $error) {
            $count = $activityCount();
            $denied = $client()->withOptions(['curl' => [CURLOPT_INTERFACE => $peer]])
                ->withHeader('X-Orbit-Ingress-Peer', '127.0.0.1')
                ->withBody('{}', 'application/json')->send('POST', 'http://127.0.0.2:18431/api/v1/metrics/credentials/reset');
            requireObservation($denied->status() === 403 && $denied->json('error.code') === $error
                && $activityCount() === $count + 1, 'peer-access-refusal-with-one-activity');
        }
        $settings->delete($scope, $activeKey);
        try {
            $count = $activityCount();
            $missing = $client()->withBody('{}', 'application/json')->send('POST', $url.'/api/v1/metrics/credentials/reset');
            if ($missing->status() !== 409 || $activityCount() !== $count + 1) {
                fwrite(STDERR, sprintf(
                    "metrics credential refusal status=%d activities=%d expected_code=%s\n",
                    $missing->status(),
                    $activityCount() - $count,
                    $missing->json('error.code') === 'metrics.credentials_missing' ? 'yes' : 'no',
                ));
            }
            requireObservation($missing->status() === 409 && $missing->json('error.code') === 'metrics.credentials_missing'
                && $activityCount() === $count + 1, 'credential-failure-with-one-activity');

            $mcp = $client()->post($url.'/mcp', ['jsonrpc' => '2.0', 'id' => 1, 'method' => 'tools/call',
                'params' => ['name' => 'metrics-credentials-reset', 'arguments' => (object) []]]);
            requireObservation($mcp->ok() && str_contains($mcp->body(), 'metrics.credentials_missing')
                && $activityCount() === $count + 2, 'mcp-credential-failure-with-one-activity');
        } finally {
            $settings->put($scope, $activeKey, $old, SettingValueProtection::Secret);
        }
        $malformed = $client()->post($url.'/api/v1/metrics/credentials/reset', ['password' => 'fixture-redaction-marker']);
        $activity = DB::table('activity_log')->where('request_id', $malformed->header('X-Orbit-Request-Id'))->sole();
        requireObservation($malformed->status() === 422 && $malformed->json('error.code') === 'validation.failed'
            && ! str_contains((string) $activity->properties, 'fixture-redaction-marker'), 'validation-redacts-activity');
        $socket = getenv('ORBIT_RUST_SOCKET');
        requireObservation(is_string($socket) && rename($socket, $socket.'.offline'), 'simulate-listener-outage');
        try {
            $count = $activityCount();
            $down = $client()->withBody('{}', 'application/json')->send('POST', $url.'/api/v1/metrics/credentials/reset');
            requireObservation($down->status() === 503 && $down->json('error.code') === 'metrics.gateway_unavailable'
                && $activityCount() === $count + 1, 'outage-with-one-php-activity');
        } finally {
            rename($socket.'.offline', $socket);
        }
        requireObservation(Operation::query()->where('kind', 'metrics.credentials_reset')->count() === 0, 'refused-requests-did-not-admit');
    }

    $start = hrtime(true);
    $response = gateway($base, 'metrics/credentials/reset', 'POST');
    $id = $response->json('data.id');
    requireObservation($response->status() === 202 && is_int($id) && $id > 0, 'ordinary-admission');
    $requestId = $response->header('X-Orbit-Request-Id');
    requireObservation(is_string($requestId) && $requestId !== '', 'response-request-id');
    $activity = DB::table('activity_log')->where('request_id', $requestId)->where('command', 'metrics:credentials:reset')->get();
    requireObservation($activity->count() === 1 && $activity->sole()->status === 'succeeded', 'single-admission-activity');

    $operation = Operation::query()->findOrFail($id);
    $rust = $owner === 'rust';
    if ($rust) {
        $trace = (string) file_get_contents("$base/rust-http.log");
        requireObservation(str_contains($trace, '"POST","/api/v1/metrics/credentials/reset"'), 'rust-public-admission');
    }
    requireObservation(($operation->state['engine']['owner'] ?? null) === ($rust ? 'rust' : null), 'expected-worker-owner');
    requireObservation($operation->kind === 'metrics.credentials_reset' && $operation->node_id === $target->id,
        'admitted-metrics-target');

    for ($i = 0; $i < 45 && ! $operation->status->terminal(); $i++) {
        if (! $rust) {
            $app->call([new ReconcileSwampOperations, 'handle']);
        }
        usleep(1_000_000);
        $operation->refresh();
    }
    $terminal = gateway($base, 'operations/'.$id);
    requireObservation($terminal->status() === 200 && $terminal->json('data.status') === 'succeeded'
        && $terminal->json('data.result') === ['reset' => true], 'ordinary-terminal-result');
    $terminalMs = (int) ((hrtime(true) - $start) / 1e6);
    $pending = $settings->get($scope, $pendingKey);
    $current = $settings->get($scope, $activeKey);
    requireObservation($pending === null && is_string($current) && ! hash_equals($old, $current)
        && Setting::query()->where('scope_type', 'node')->where('scope_id', $target->id)
            ->where('key', $activeKey)->where('is_secret', true)->exists(), 'protected-generation-promoted');
    $obsolete = login($old);
    $new = login($current);
    requireObservation($obsolete->status() === 401 && $new->status() === 200 && $new->json('login') === 'admin'
        && $new->json('isGrafanaAdmin') === true, 'independent-grafana-readback');
    $replay = gateway($base, 'metrics/credentials/reset', 'POST');
    requireObservation($replay->status() === 202 && $replay->json('data.id') === $id && Operation::query()
        ->where('kind', 'metrics.credentials_reset')->count() === 1, 'same-idempotency-receipt');
    if ($rust) {
        $count = $activityCount();
        $switchback = Http::acceptJson()->withoutRedirecting()->timeout(5)->withOptions(['proxy' => ''])
            ->withHeader('Idempotency-Key', 'rotate-grafana-admin-once')->withBody('{}', 'application/json')
            ->send('POST', 'http://127.0.0.2:18432/api/v1/metrics/credentials/reset');
        requireObservation($switchback->status() === 202 && $switchback->json('data.id') === $id
            && $activityCount() === $count + 1 && Operation::query()->where('kind', 'metrics.credentials_reset')->count() === 1,
            'switchback-replays-with-one-activity');
    }
    $operation->refresh();
    requireObservation($operation->lock_key === null && ! Operation::query()->where('lock_key', MetricsMutationFence::LockKey)->exists(),
        'metrics-fence-released');
    $run = $operation->state['swamp_run_id'] ?? null;
    requireObservation(is_string($run) && ($rust ? $run === 'engine-'.$id && ! isset($operation->state['swamp_start'])
        : preg_match('/\A[0-9a-f]{8}(-[0-9a-f]{4}){3}-[0-9a-f]{12}\z/', $run) === 1), 'confirmed-run-identity');
    requireObservation(! DB::table('operation_engine_steps')->where('operation_id', $id)->exists(), 'no-host-engine-steps');
    echo json_encode(['owner' => $owner, 'status' => 'succeeded', 'http_status' => 202, 'result' => ['reset' => true],
        'run_id' => $run, 'protected_generation_promoted' => true, 'old_login' => 401, 'new_admin_login' => 200,
        'same_receipt' => true, 'fence_released' => true, 'host_engine_steps' => 0, 'grafana_version' => '12.1.1',
        'terminal_ms' => $terminalMs,
        ...(is_file("$base/vault-probe-passed") ? ['swamp_vault_probe' => 'succeeded'] : []),
    ], JSON_THROW_ON_ERROR).PHP_EOL;
} catch (Throwable) {
    // Framework exceptions may contain credentials. The fixture emits only fixed diagnostic codes.
    fwrite(STDERR, "metrics-credentials fixture: unexpected-fixture-failure\n");
    exit(1);
}
