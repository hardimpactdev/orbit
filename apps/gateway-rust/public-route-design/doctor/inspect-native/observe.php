<?php

declare(strict_types=1);

use App\Actions\Doctor\RunDoctorAction;
use App\Domain\Broadcasting\RecordBroadcast;
use App\Domain\Doctor\FactDoctor;
use App\Domain\Engine\MachineBus;
use App\Domain\Executor\SignedExecutorOrder;
use App\Http\Controllers\Api\DoctorRunsController;
use App\Http\Middleware\RecordCommandActivity;
use App\Infrastructure\Activity\CommandActivityTargetResolver;
use App\Infrastructure\AgentView\CacheAgentStateView;
use App\Infrastructure\Swamp\StartSwampRun;
use App\Infrastructure\Swamp\SwampDispatch;
use App\Models\Node;
use Illuminate\Contracts\Console\Kernel;
use Illuminate\Database\Events\QueryExecuted;
use Illuminate\Foundation\Http\Events\RequestHandled;
use Illuminate\Http\Client\Events\RequestSending;
use Illuminate\Queue\Events\JobQueueing;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\ServiceProvider;

require_once getenv('DOCTOR_FIXTURE_GATEWAY').'/vendor/autoload.php';

function doctorEvidence(string $name, array $row): void
{
    file_put_contents(getenv('DOCTOR_FIXTURE_LOGS')."/{$name}.jsonl",
        json_encode($row, JSON_THROW_ON_ERROR)."\n", FILE_APPEND | LOCK_EX);
}

final class DoctorFixtureMachineBus implements MachineBus
{
    public function publishOrder(int $node, SignedExecutorOrder $order, ?Closure $claim = null): void
    {
        $this->unexpected(__FUNCTION__);
    }

    public function publishStart(int $operation): void
    {
        $this->unexpected(__FUNCTION__);
    }

    public function scheduleDeadline(int $operation, string $step, int $sends, int $atMs): void
    {
        $this->unexpected(__FUNCTION__);
    }

    public function nudge(int $operation, string $id): void
    {
        $this->unexpected(__FUNCTION__);
    }

    public function putContent(int $node, string $content): array
    {
        $this->unexpected(__FUNCTION__);
    }

    public function nodeActions(int $node): array
    {
        $this->unexpected(__FUNCTION__);
    }

    public function nodeTargetActions(int $node): array
    {
        $this->unexpected(__FUNCTION__);
    }

    public function nodeFeatures(int $node): array
    {
        $this->unexpected(__FUNCTION__);
    }

    public function nodeClock(int $node): ?bool
    {
        $this->unexpected(__FUNCTION__);
    }

    private function unexpected(string $method): never
    {
        doctorEvidence('forbidden-effects', ['machine_bus' => $method]);

        throw new RuntimeException('Unexpected Doctor machine bus call.');
    }
}

final class DoctorInspectObserver extends ServiceProvider
{
    public function boot(): void
    {
        if (PHP_SAPI !== 'fpm-fcgi' || parse_url($_SERVER['REQUEST_URI'], PHP_URL_PATH) !== '/api/v1/doctor') {
            return;
        }
        $front = realpath($_SERVER['SCRIPT_FILENAME']);
        if ($front !== base_path('public/index.php')) {
            throw new RuntimeException('Doctor did not enter the pinned public PHP front controller.');
        }
        doctorEvidence('ingress', [
            'method' => $_SERVER['REQUEST_METHOD'],
            'path' => '/api/v1/doctor',
            'remote_addr' => $_SERVER['REMOTE_ADDR'],
            'front_sha256' => hash_file('sha256', $front),
        ]);
        // The qualified role path has no machine-bus work. Refuse and record even an attempted call.
        $this->app->bind(MachineBus::class, DoctorFixtureMachineBus::class);
        foreach ([StartSwampRun::class, SwampDispatch::class] as $service) {
            $this->app->resolving($service, static fn () => doctorEvidence('forbidden-effects', ['service' => $service]));
        }
        $events = $this->app->make('events');
        $events->listen(JobQueueing::class, static fn () => doctorEvidence('forbidden-effects', ['queued' => true]));
        $events->listen(RequestSending::class, static function (RequestSending $event): void {
            doctorEvidence('outbound', [
                'method' => $event->request->method(),
                'path' => parse_url($event->request->url(), PHP_URL_PATH),
                'request_id' => $event->request->header('X-Orbit-Request-Id')[0] ?? null,
            ]);
        });
        $events->listen(RequestHandled::class, static function (RequestHandled $event): void {
            doctorEvidence('response', [
                'status' => $event->response->getStatusCode(),
                'request_id_header' => $event->response->headers->get('X-Orbit-Request-Id'),
                'body' => json_decode($event->response->getContent(), flags: JSON_THROW_ON_ERROR),
            ]);
        });
        $events->listen(RecordBroadcast::class, static function (RecordBroadcast $event): void {
            doctorEvidence('notices', ['type' => $event->type->value, 'status' => $event->data['status'] ?? null,
                'request_id' => $event->data['request_id'] ?? null, 'activity_id' => $event->id]);
        });
        $events->listen(QueryExecuted::class, self::query(...));
    }

    private static function query(QueryExecuted $query): void
    {
        $sql = $query->sql;
        $kind = strtok(strtolower($sql), ' ');
        $stack = array_map(static fn (array $frame): string => ($frame['class'] ?? '').'::'.$frame['function'],
            debug_backtrace(DEBUG_BACKTRACE_IGNORE_ARGS));
        $scope = 'other';
        if (in_array(CommandActivityTargetResolver::class.'::doctorNode', $stack, true)) {
            $scope = 'activity_target';
        } elseif (in_array(RecordCommandActivity::class.'::callerNodeId', $stack, true)) {
            $scope = 'activity_caller';
        } elseif ($kind === 'select' && str_contains($sql, 'from "nodes"') && $query->bindings === [3]) {
            $scope = match (true) {
                in_array(RunDoctorAction::class.'::execute', $stack, true) && str_contains($sql, ' in (') => 'report_node',
                in_array(RunDoctorAction::class.'::execute', $stack, true) && str_contains($sql, 'limit 1') => 'action_node',
                in_array(DoctorRunsController::class.'::store', $stack, true) && str_contains($sql, 'limit 1') => 'controller_node',
                default => 'other',
            };
        } elseif ($kind === 'select' && str_contains($sql, 'from "node_facts"')
            && in_array(FactDoctor::class.'::node', $stack, true)) {
            $scope = 'facts';
        } elseif ($kind === 'select' && str_contains($sql, 'from "node_roles"')
            && in_array(FactDoctor::class.'::roleFamily', $stack, true)) {
            $scope = 'ordered_roles';
        }
        doctorEvidence('queries', ['scope' => $scope, 'kind' => $kind, 'sql' => $sql]);
    }
}

if (PHP_SAPI !== 'cli' || realpath($_SERVER['SCRIPT_FILENAME']) !== __FILE__) {
    return;
}

$app = require getcwd().'/bootstrap/app.php';
$app->make(Kernel::class)->bootstrap();
set_exception_handler(static function (Throwable $exception): never {
    fwrite(STDERR, 'Doctor fixture helper failed: '.$exception::class."\n");
    exit(1);
});

if ($argv[1] === 'seed') {
    $nodes = [
        ['id' => 1, 'name' => 'fixture-gateway', 'wireguard_ip' => '10.45.0.1'],
        ['id' => 2, 'name' => 'fixture-caller', 'wireguard_ip' => '10.45.0.2'],
        ['id' => 3, 'name' => 'fixture-observed', 'wireguard_ip' => '10.45.0.3'],
    ];
    foreach ($nodes as $node) {
        DB::table('nodes')->insert([...$node, 'status' => 'active', 'platform' => 'linux', 'user' => 'orbit',
            'public_ssh_host' => $node['wireguard_ip'],
            'ssh_host_fingerprint' => $node['id'] === 3 ? 'SHA256:fixture-observed' : null]);
    }
    DB::table('node_roles')->insert([
        ['id' => 1, 'node_id' => 1, 'role' => 'gateway', 'status' => 'active'],
        ['id' => 11, 'node_id' => 3, 'role' => 'app-dev', 'status' => 'failed'],
        ['id' => 12, 'node_id' => 3, 'role' => 'vpn', 'status' => 'active'],
        ['id' => 13, 'node_id' => 3, 'role' => 'app-prod', 'status' => 'active'],
        ['id' => 14, 'node_id' => 3, 'role' => 'agent', 'status' => 'active'],
    ]);
    Node::query()->findOrFail(2)->accessibleNodes()->attach(3);

    $at = '2026-01-01 00:00:00';
    $units = [
        ['runtime' => 'systemd', 'name' => 'wg-quick@orbit.service', 'state' => 'active'],
        ['runtime' => 'systemd', 'name' => 'caddy.service', 'state' => false],
        ['runtime' => 'systemd', 'name' => 'caddy.service', 'state' => 'not-found'],
        ['runtime' => 'systemd', 'name' => 'caddy.service', 'state' => 'active'],
    ];
    foreach (['host' => ['os' => 'linux'], 'units' => ['units' => $units], 'ufw' => ['active' => true]] as $kind => $fact) {
        $data = json_encode($fact, JSON_THROW_ON_ERROR);
        DB::table('node_facts')->insert(['node_id' => 3, 'kind' => $kind, 'digest' => hash('sha256', $data),
            'data' => $data, 'observed_at' => $at, 'received_at' => $at]);
    }
    DB::table('problem_fingerprints')->insert(['fingerprint' => str_repeat('a', 64), 'source' => 'doctor',
        'occurrences' => 1, 'first_seen' => $at, 'last_seen' => $at, 'evidence' => '{}']);
} elseif ($argv[1] === 'liveness') {
    $cache = $app->make(CacheAgentStateView::class);
    $cache->putSubscriber(true, true, 1);
    // This historical view says dnsmasq was active. Its stored Units observation has no dnsmasq entry.
    $cache->putNode(3, ['dnsmasq.service' => 'active'], null, 1, 1767225600, null);
} elseif ($argv[1] === 'snapshot') {
    $file = stat(getenv('DB_DATABASE'));
    echo json_encode([
        'database' => ['device' => $file['dev'], 'inode' => $file['ino']],
        'facts' => DB::table('node_facts')->orderBy('id')->get()->all(),
        'problems' => DB::table('problem_fingerprints')->orderBy('id')->get()->all(),
        'problem_state' => DB::table('problem_collector_state')->orderBy('id')->get()->all(),
        'activities' => DB::table('activity_log')->orderBy('id')->get(['id', 'command', 'status', 'request_id',
            'caller_node_id', 'target_node_id', 'error_code', 'properties'])->all(),
        'operations' => DB::table('operations')->count(),
        'jobs' => DB::table('jobs')->count(),
    ], JSON_THROW_ON_ERROR)."\n";
} else {
    throw new RuntimeException('Unknown Doctor fixture observer command.');
}
