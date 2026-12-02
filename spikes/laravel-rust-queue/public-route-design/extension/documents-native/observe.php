<?php

declare(strict_types=1);

use App\Domain\Broadcasting\RecordBroadcast;
use App\Domain\Engine\MachineBus;
use App\Domain\Executor\ExecutorOrderPublisher;
use App\Domain\Nodes\NodeAccessAuthorizer;
use App\Domain\Nodes\RoleName;
use App\Http\Authorization\ServingNodeResolver;
use App\Http\Middleware\RecordCommandActivity;
use App\Http\Middleware\RequireActiveWireGuardPeer;
use App\Infrastructure\Engine\RustEngineWorker;
use App\Infrastructure\Swamp\StartSwampRun;
use App\Infrastructure\Swamp\SwampDispatch;
use App\Models\Node;
use App\Models\Setting;
use Illuminate\Contracts\Console\Kernel;
use Illuminate\Database\Events\QueryExecuted;
use Illuminate\Foundation\Http\Events\RequestHandled;
use Illuminate\Http\Client\Events\RequestSending;
use Illuminate\Queue\Events\JobQueueing;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\ServiceProvider;

require_once getenv('DOCUMENTS_FIXTURE_GATEWAY').'/vendor/autoload.php';

function documentsEvidence(string $name, array $row): void
{
    file_put_contents(getenv('DOCUMENTS_FIXTURE_LOGS')."/{$name}.jsonl",
        json_encode($row, JSON_THROW_ON_ERROR)."\n", FILE_APPEND | LOCK_EX);
}

final class DocumentsWriteObserver extends ServiceProvider
{
    public function boot(): void
    {
        if (PHP_SAPI !== 'fpm-fcgi') {
            return;
        }

        $front = realpath($_SERVER['SCRIPT_FILENAME']);
        if ($front !== base_path('public/index.php')) {
            throw new RuntimeException('Request did not use the pinned PHP front controller.');
        }
        $path = parse_url($_SERVER['REQUEST_URI'], PHP_URL_PATH);
        if ($path === '/up') {
            $pdo = (new Setting)->getConnection()->getPdo();
            $main = array_find($pdo->query('PRAGMA database_list')->fetchAll(PDO::FETCH_ASSOC),
                static fn (array $attachment): bool => $attachment['name'] === 'main')['file'] ?? null;
            if ($main !== getenv('DB_DATABASE')) {
                throw new RuntimeException('The effective PHP write PDO opened another database.');
            }
            $configured = stat($main);
            foreach (glob('/proc/self/fd/[0-9]*') ?: [] as $descriptor) {
                if (@readlink($descriptor) === $main && ($opened = @stat($descriptor)) !== false
                    && $opened['dev'] === $configured['dev'] && $opened['ino'] === $configured['ino']) {
                    documentsEvidence('opened-php', ['device' => $opened['dev'], 'inode' => $opened['ino'],
                        'php_clock' => now()->utc()->format('Y-m-d H:i:s')]);

                    return;
                }
            }

            throw new RuntimeException('Could not correlate the effective PHP write PDO to an open fixture descriptor.');
        }
        if (! in_array($path, ['/api/v1/extensions', '/api/v1/extensions/documents/'.getenv('DOCUMENTS_FIXTURE_ACTION')], true)) {
            return;
        }

        documentsEvidence('ingress', ['method' => $_SERVER['REQUEST_METHOD'], 'path' => $path,
            'remote_addr' => $_SERVER['REMOTE_ADDR'], 'front' => hash_file('sha256', $front)]);
        foreach ([MachineBus::class, ExecutorOrderPublisher::class, RustEngineWorker::class, SwampDispatch::class, StartSwampRun::class] as $service) {
            $this->app->resolving($service, static fn () => documentsEvidence('forbidden-effects', ['service' => $service]));
        }

        $events = $this->app->make('events');
        $events->listen(JobQueueing::class, static fn () => documentsEvidence('forbidden-effects', ['queue' => true]));
        $events->listen(RequestSending::class, static fn (RequestSending $event) => documentsEvidence('outbound', [
            'method' => $event->request->method(),
            'path' => parse_url($event->request->url(), PHP_URL_PATH),
            'request_id' => $event->request->header('X-Orbit-Request-Id')[0] ?? null,
        ]));
        $events->listen(RequestHandled::class, static fn (RequestHandled $event) => documentsEvidence('response', [
            'status' => $event->response->getStatusCode(),
            'request_id_header' => $event->response->headers->get('X-Orbit-Request-Id'),
            'body' => json_decode($event->response->getContent(), flags: JSON_THROW_ON_ERROR),
            'php_clock' => now()->utc()->format('Y-m-d H:i:s'),
        ]));
        $events->listen(RecordBroadcast::class, static fn (RecordBroadcast $event) => documentsEvidence('notices', [
            'type' => $event->type->value, 'status' => $event->data['status'] ?? null,
            'request_id' => $event->data['request_id'] ?? null,
        ]));
        $events->listen(QueryExecuted::class, static function (QueryExecuted $query): void {
            $sql = strtolower($query->sql);
            $stack = array_map(static fn (array $frame): string => ($frame['class'] ?? '').'::'.$frame['function'],
                debug_backtrace(DEBUG_BACKTRACE_IGNORE_ARGS));
            $scope = match (true) {
                str_contains($sql, '"settings"') => 'settings',
                str_contains($sql, '"activity_log"'),
                in_array(RecordCommandActivity::class.'::callerNodeId', $stack, true) => 'activity',
                in_array(RequireActiveWireGuardPeer::class.'::activeNodeAt', $stack, true),
                array_any($stack, static fn (string $frame): bool => str_starts_with($frame, ServingNodeResolver::class.'::')
                    || str_starts_with($frame, NodeAccessAuthorizer::class.'::')) => 'authority',
                default => 'other',
            };
            documentsEvidence('queries', ['scope' => $scope, 'kind' => strtok($sql, ' '),
                'request_id' => request()->attributes->get('orbit.request_id'), 'sql' => $query->sql]);
        });
    }
}

if (PHP_SAPI !== 'cli' || realpath($_SERVER['SCRIPT_FILENAME']) !== __FILE__) {
    return;
}

$app = require getcwd().'/bootstrap/app.php';
$app->make(Kernel::class)->bootstrap();

if ($argv[1] === 'seed') {
    DB::table('nodes')->insert([
        ['id' => 1, 'name' => 'fixture-gateway', 'status' => 'active', 'platform' => 'linux', 'user' => 'orbit',
            'wireguard_ip' => '10.45.0.1', 'public_ssh_host' => '10.45.0.1'],
        ['id' => 2, 'name' => 'fixture-caller', 'status' => 'active', 'platform' => 'linux', 'user' => 'orbit',
            'wireguard_ip' => '10.45.0.2', 'public_ssh_host' => '10.45.0.2'],
    ]);
    DB::table('node_roles')->insert(['node_id' => 1, 'role' => RoleName::Gateway->value, 'status' => 'active']);
    Node::query()->findOrFail(2)->accessibleNodes()->attach(1);

    $at = '2026-01-01 00:00:00';
    foreach (['fixture.documents.sentinel' => 'sentinel', 'extension.ai-router.enabled' => '0'] as $key => $value) {
        DB::table('settings')->insert(['scope_type' => 'gateway', 'scope_id' => 0, 'key' => $key,
            'value' => $value, 'is_secret' => 0, 'created_at' => $at, 'updated_at' => $at]);
    }
    if (getenv('DOCUMENTS_FIXTURE_ACTION') === 'disable') {
        DB::table('settings')->insert(['scope_type' => 'gateway', 'scope_id' => 0, 'key' => 'extension.documents.enabled',
            'value' => '1', 'is_secret' => 0, 'created_at' => $at, 'updated_at' => $at]);
    }
} elseif ($argv[1] === 'snapshot') {
    $file = stat(getenv('DB_DATABASE'));
    echo json_encode([
        'database' => ['device' => $file['dev'], 'inode' => $file['ino']],
        'settings' => DB::table('settings')->select('*')->selectRaw('typeof(value) as storage_type')->orderBy('id')->get()->all(),
        'sequence' => DB::table('sqlite_sequence')->where('name', 'settings')->value('seq'),
        'activity' => DB::table('activity_log')->orderBy('id')->get(['command', 'status', 'request_id', 'caller_node_id', 'target_node_id', 'error_code'])->all(),
        'operations' => DB::table('operations')->count(),
        'jobs' => DB::table('jobs')->count(),
    ], JSON_THROW_ON_ERROR)."\n";
} else {
    throw new RuntimeException('Unknown fixture observer command.');
}
