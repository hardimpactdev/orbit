<?php

declare(strict_types=1);

use App\Domain\Extensions\ExtensionStore;
use App\Domain\Instances\InstanceState;
use App\Domain\Operations\DirectOperation;
use App\Domain\Operations\OperationStatus;
use App\Infrastructure\Swamp\SwampCommandStep;
use App\Models\Instance;
use App\Models\Node;
use App\Models\Operation;
use App\Models\Project;
use Illuminate\Contracts\Console\Kernel;
use Illuminate\Contracts\Http\Kernel as HttpKernel;
use Illuminate\Http\Request;
use Illuminate\Support\Facades\Http;
use Orbit\Extensions\Conn\Domain\RustConnOperations;
use Orbit\Extensions\Conn\Models\ConnEnvironment;
use Orbit\Extensions\Conn\Models\ConnPairing;

require 'vendor/autoload.php';
$app = require 'bootstrap/app.php';
$app->make(Kernel::class)->bootstrap();

/** Fail without emitting a credential or provider response. */
function check(bool $passed, string $step): void
{
    if (! $passed) {
        throw new RuntimeException($step);
    }
}

try {
    $rust = $argv[2] === 'rust';
    if (! $rust) {
        $token = trim(file_get_contents(getenv('SWAMP_SERVER_TOKEN_FILE')));
        config(['swamp.run_token' => $token, 'swamp.read_token' => $token]);
    }
    app(ExtensionStore::class)->set('conn', true);
    $node = Node::withoutEvents(static fn () => Node::query()->create([
        'name' => 'conn-fixture', 'wireguard_ip' => '127.0.0.2', 'public_ssh_host' => '127.0.0.2', 'status' => 'active',
        'platform' => 'linux', 'architecture' => 'x86_64', 'user' => 'orbit',
    ]));
    $node->roles()->create(['role' => 'gateway', 'status' => 'active']);
    $project = Project::query()->create(['name' => 'Conn proof', 'slug' => 'conn-proof', 'repository_url' => 'https://example.test/fixture', 'default_branch' => 'main', 'root' => '.']);
    $instance = Instance::query()->create(['project_id' => $project->id, 'node_id' => $node->id, 'name' => 'conn-fixture',
        'checkout_path' => '/fixture/never-used', 'status' => InstanceState::Active]);
    $environment = ConnEnvironment::query()->create(['environment_id' => 'conn-fixture', 'label' => 'fixture', 'url' => $argv[1],
        'node_id' => $node->id, 'admin_session' => 'fixture-admin-token', 'admin_session_expires_at' => now()->addHour(), 'registered_at' => now()]);
    $environment->forceFill(['instance_id' => $instance->id])->save();
    $path = '/api/v1/conn/environments/'.$environment->environment_id;
    $observed = [];
    $http = app(HttpKernel::class);
    $call = static function (string $method, string $url, int $status, ?array $payload = null, ?string $key = null) use ($http): array {
        $headers = ['REMOTE_ADDR' => '127.0.0.2', 'HTTP_ACCEPT' => 'application/json', 'CONTENT_TYPE' => 'application/json'];
        if ($key !== null) {
            $headers['HTTP_IDEMPOTENCY_KEY'] = $key;
        }
        $request = Request::create($url, $method, server: $headers, content: json_encode($payload ?? (object) []));
        $response = $http->handle($request);
        $http->terminate($request, $response);
        $body = json_decode($response->getContent(), true);
        check($response->getStatusCode() === $status, $url.' HTTP '.$response->getStatusCode().' '.($body['error']['code'] ?? ''));
        return $body['data'];
    };
    $run = static function (string $kind, string $route, string $method = 'POST', ?array $payload = null) use ($call, $rust, &$observed): Operation {
        $key = $method === 'POST' ? $kind : null;
        $admitted = $call($method, $route, 202, $payload, $key);
        $operation = Operation::query()->findOrFail($admitted['id']);
        check($operation->kind === $kind && ($operation->state['engine']['owner'] ?? null) === ($rust ? 'rust' : null), $kind.' owner');
        $direct = app(DirectOperation::class);
        $until = microtime(true) + 35;
        do {
            $operation->refresh();
            $runId = $operation->state['swamp_run_id'] ?? '';
            if ($rust ? $operation->status->terminal() : Illuminate\Support\Str::isUuid($runId)) {
                break;
            }
            if ($operation->status->terminal() || microtime(true) >= $until) {
                throw new RuntimeException($kind.' dispatch '.$operation->status->value.' '.($operation->error_code ?? ''));
            }
            usleep(100_000);
        } while (true);
        if (! $rust) {
            $selector = $direct->definition($kind, $operation->operation_version)['terminal_result'];
            $until = microtime(true) + 35;
            do {
                try {
                    app(SwampCommandStep::class)->projectTerminal($operation, ['id' => $runId], $selector);
                    break;
                } catch (App\Infrastructure\Swamp\SwampTerminalReadUnavailable $e) {
                    if (microtime(true) >= $until) {
                        throw $e;
                    }
                    usleep(100_000);
                }
            } while (true);
        }
        $operation->refresh();
        check($operation->status === OperationStatus::Succeeded, $kind.' terminal '.($operation->error_code ?? ''));
        if ($rust) {
            app(RustConnOperations::class)->run($operation->id);
            $operation->refresh();
        }
        check(! isset($operation->state['engine']['conn_admin_snapshot']) && ! isset($operation->state['engine']['conn_attempts']), $kind.' retirement');
        if ($key !== null) {
            check($call($method, $route, 202, $payload, $key)['id'] === $operation->id, $kind.' HTTP replay');
        }
        $read = $call('GET', '/api/v1/conn/operations/'.$operation->id, 200);
        check($read['id'] === $operation->id && $read['status'] === 'succeeded', $kind.' public poll');
        $result = $read['result'];
        check(! str_contains(json_encode($result, JSON_THROW_ON_ERROR), 'fixture-link-credential')
            && ! str_contains(json_encode($result, JSON_THROW_ON_ERROR), 'fixture-held-session'), $kind.' public result redaction');
        unset($result['expires_at'], $result['link_expires_at'], $result['session_expires_at']);
        $observed[$kind] = ['status' => $read['status'], 'result' => $result];

        return $operation;
    };

    $issued = $run('conn.pairing_create', $path.'/pairings');
    $pairing = ConnPairing::query()->findOrFail($issued->target_id);
    check($pairing->credential === 'fixture-link-credential' && ! isset($issued->result['private_result']), 'pairing credential custody');

    $held = $run('conn.session_hold', $path.'/session', 'GET');
    check(ConnPairing::query()->findOrFail($held->target_id)->session === 'fixture-held-session'
        && ! isset($held->result['private_result']), 'held credential custody');

    $revoke = $run('conn.pairing_revoke', $path.'/pairings/revoke', payload: ['pairing_id' => $pairing->id]);
    check($revoke->result['revoked_sessions'] === 1 && $pairing->refresh()->revoked_at !== null && $pairing->credential === null, 'pairing revocation');

    $environment->forceFill(['cleanup_version' => 1])->save();
    $cleanup = $run('conn.gateway_sessions_revoke', $path.'/sessions/cleanup');
    check($cleanup->result['revoked_sessions'] === 1 && $environment->refresh()->cleanup_completed_version === 1, 'cleanup revision');
    $counts = Http::withoutRedirecting()->withOptions(['proxy' => ''])->withToken('fixture-admin-token')->get($argv[1].'/counts')->json();
    check($counts === ['issue' => 2, 'redeem' => 1, 'session' => 2, 'link' => 1, 'inventory' => 2], 'provider call counts');
    check(Operation::query()->count() === 4, 'one operation per mutation');
    echo json_encode(['operations' => $observed, 'provider_calls' => $counts], JSON_THROW_ON_ERROR)."\n";
} catch (Throwable $e) {
    $message = get_class($e) === RuntimeException::class ? $e->getMessage() : get_class($e);
    fwrite(STDERR, $message.' at '.basename($e->getFile()).':'.$e->getLine().' (status '.$e->getCode().")\n");
    exit(1);
}
