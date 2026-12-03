<?php

declare(strict_types=1);

use App\Actions\Ci\ShowCiRunnersAction;
use App\Domain\Broadcasting\RecordBroadcast;
use App\Domain\Broadcasting\RealtimeConnection;
use App\Domain\Engine\MachineBus;
use App\Domain\Executor\ExecutorOrderPublisher;
use App\Domain\Fleet\FleetReboot;
use App\Domain\GitHub\GitHubAppStore;
use App\Domain\Nodes\NodeAccessAuthorizer;
use App\Domain\Proof\ProofCopyHosts;
use App\Http\Authorization\ServingNodeResolver;
use App\Http\Middleware\RecordCommandActivity;
use App\Http\Middleware\RequireActiveWireGuardPeer;
use App\Infrastructure\Engine\RustEngineWorker;
use App\Infrastructure\Metrics\GrafanaPrometheusClient;
use App\Infrastructure\Swamp\StartSwampRun;
use App\Infrastructure\Swamp\SwampDispatch;
use Illuminate\Cache\Events\CacheHit;
use Illuminate\Cache\Events\CacheMissed;
use Illuminate\Cache\Events\KeyWritten;
use Illuminate\Contracts\Console\Kernel;
use Illuminate\Database\Events\QueryExecuted;
use Illuminate\Foundation\Http\Events\RequestHandled;
use Illuminate\Http\Client\Events\RequestSending;
use Illuminate\Queue\Events\JobQueueing;
use Illuminate\Support\ServiceProvider;

require_once getenv('CI_FIXTURE_GATEWAY').'/vendor/autoload.php';
require_once __DIR__.'/fixture.php';
require_once __DIR__.'/measure.php';

function ciEvidence(string $name, array $row): void
{
    file_put_contents(getenv('CI_FIXTURE_LOGS')."/{$name}.jsonl", json_encode($row, JSON_THROW_ON_ERROR)."\n", FILE_APPEND | LOCK_EX);
}

final class CiRunnersObserver extends ServiceProvider
{
    public function boot(): void
    {
        if (PHP_SAPI !== 'fpm-fcgi' || parse_url($_SERVER['REQUEST_URI'], PHP_URL_PATH) !== '/api/v1/ci/runners') {
            return;
        }
        $front = realpath($_SERVER['SCRIPT_FILENAME']);
        if ($front !== base_path('public/index.php')) {
            throw new RuntimeException('Request did not enter the pinned public PHP front controller.');
        }
        ciEvidence('ingress', ['method' => $_SERVER['REQUEST_METHOD'], 'path' => '/api/v1/ci/runners',
            'remote_addr' => $_SERVER['REMOTE_ADDR'], 'front_sha256' => hash_file('sha256', $front)]);
        CiFixture::clock();
        CiFixture::adapters();

        $events = $this->app->make('events');
        $events->listen(QueryExecuted::class, self::query(...));
        foreach (['hit' => CacheHit::class, 'miss' => CacheMissed::class, 'write' => KeyWritten::class] as $kind => $class) {
            $events->listen($class, static function ($event) use ($kind): void {
                if (str_starts_with($event->key, 'orbit:ci-runners:') || $event->key === CiFixture::activityKey()) {
                    ciEvidence('cache', ['event' => $kind, 'key' => $event->key]);
                }
            });
        }
        $events->listen(RequestSending::class, static function (RequestSending $event): void {
            if ($event->request->url() !== CiFixture::PrivateUrl) {
                return;
            }
            $body = $event->request->data();
            $runners = array_merge(...array_column($body['nodes'], 'runners'));
            ciEvidence('private', ['method' => $event->request->method(), 'request_id' => $event->request->header('X-Orbit-Request-Id')[0] ?? null,
                'peer' => $event->request->header('X-Orbit-Ingress-Peer')[0] ?? null,
                'jobs' => count($body['jobs']), 'runners' => count($runners), 'names' => array_values(array_unique(array_column($runners, 'name')))]);
        });
        $events->listen(RequestHandled::class, static function (RequestHandled $event): void {
            ciEvidence('response', ['status' => $event->response->getStatusCode(),
                'request_id' => $event->response->headers->get('X-Orbit-Request-Id'),
                'body' => json_decode($event->response->getContent(), flags: JSON_THROW_ON_ERROR)]);
        });
        $events->listen(RecordBroadcast::class, static function (RecordBroadcast $event): void {
            ciEvidence('notices', ['type' => $event->type->value, 'status' => $event->data['status'] ?? null, 'request_id' => $event->data['request_id'] ?? null]);
        });
        foreach ([StartSwampRun::class, SwampDispatch::class, MachineBus::class, ExecutorOrderPublisher::class, RustEngineWorker::class] as $service) {
            $this->app->resolving($service, static fn () => ciEvidence('forbidden-effects', ['service' => $service]));
        }
        $events->listen(JobQueueing::class, static fn () => ciEvidence('forbidden-effects', ['queued' => true]));
    }

    private static function query(QueryExecuted $query): void
    {
        $sql = $query->sql;
        $stack = debug_backtrace(DEBUG_BACKTRACE_IGNORE_ARGS);
        $classes = array_column($stack, 'class');
        $calls = array_map(static fn (array $frame): string => ($frame['class'] ?? '').'::'.$frame['function'], $stack);
        $kind = strtok(strtolower($sql), ' ');
        $scope = match (true) {
            in_array(RecordCommandActivity::class.'::callerNodeId', $calls, true) => 'activity_caller',
            str_contains($sql, '"activity_log"') => 'activity_row',
            in_array(RealtimeConnection::class, $classes, true) => 'notice_discovery',
            in_array(RequireActiveWireGuardPeer::class.'::activeNodeAt', $calls, true),
            in_array(ServingNodeResolver::class, $classes, true),
            in_array(NodeAccessAuthorizer::class, $classes, true) => 'authority',
            in_array(GitHubAppStore::class, $classes, true) => 'github_credentials',
            in_array(FleetReboot::class.'::ciRepositories', $calls, true) => 'github_projects',
            in_array(GrafanaPrometheusClient::class, $classes, true) => 'grafana_resolution',
            in_array(ProofCopyHosts::class.'::takesCopies', $calls, true) => 'places_eligibility',
            in_array(ShowCiRunnersAction::class.'::proofCopies', $calls, true) => 'bulk_copies',
            in_array(ShowCiRunnersAction::class, $classes, true) && str_contains($sql, 'from "node_facts"') => 'bulk_facts',
            in_array(ShowCiRunnersAction::class, $classes, true) && str_contains($sql, 'from "nodes"') => 'bulk_nodes',
            default => 'other',
        };
        ciEvidence('sql', ['scope' => $scope, 'kind' => $kind, 'sql' => $sql]);
    }
}

if (PHP_SAPI !== 'cli' || realpath($_SERVER['SCRIPT_FILENAME']) !== __FILE__) {
    return;
}

$app = require getcwd().'/bootstrap/app.php';
$app->make(Kernel::class)->bootstrap();
set_exception_handler(static function (Throwable $exception): never {
    $frame = array_find($exception->getTrace(), static fn (array $frame): bool => ($frame['file'] ?? null) === __DIR__.'/fixture.php');
    $where = $frame === null ? '' : ' at fixture.php:'.$frame['line'];
    $previous = $exception->getPrevious();
    $engineReason = $previous instanceof PDOException ? ($previous->errorInfo[2] ?? '') : '';
    preg_match('/(?:NOT NULL|UNIQUE) constraint failed: [a-z_.]+/i', $engineReason, $reason);
    fwrite(STDERR, 'CI fixture helper failed: '.$exception::class.$where.' '.($reason[0] ?? '')."\n");
    exit(1);
});

match ($argv[1] ?? null) {
    'seed' => (static function (): void {
        CiFixture::clock();
        CiFixture::seed();
    })(),
    'before', 'after' => (static function (string $which): void {
        CiFixture::clock($which === 'before' ? 0 : 20);
        echo json_encode(CiFixture::snapshot(), JSON_THROW_ON_ERROR)."\n";
    })($argv[1]),
    default => throw new RuntimeException('Unknown CI fixture helper command.'),
};
