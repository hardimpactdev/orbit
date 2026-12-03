<?php

declare(strict_types=1);

use App\Domain\Engine\MachineBus;
use App\Domain\Executor\ExecutorOrderPublisher;
use App\Domain\Extensions\ExtensionStore;
use App\Domain\Nodes\RoleName;
use App\Domain\Settings\SettingRepository;
use App\Domain\Settings\SettingScope;
use App\Domain\Settings\SettingScopeType;
use App\Domain\Settings\SettingValueProtection;
use App\Infrastructure\Engine\RustEngineWorker;
use App\Infrastructure\Swamp\StartSwampRun;
use App\Infrastructure\Swamp\SwampDispatch;
use App\Models\Node;
use Illuminate\Contracts\Console\Kernel;
use Illuminate\Database\Events\QueryExecuted;
use Illuminate\Http\Client\Events\RequestSending;
use Illuminate\Queue\Events\JobQueueing;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\ServiceProvider;

require_once getenv('EXTENSION_FIXTURE_GATEWAY').'/vendor/autoload.php';

function extensionEvidence(string $name, array $row): void
{
    file_put_contents(getenv('EXTENSION_FIXTURE_LOGS')."/{$name}.jsonl",
        json_encode($row, JSON_THROW_ON_ERROR)."\n", FILE_APPEND | LOCK_EX);
}

/** Fixture-only read observers. The pinned front controller and runtime bindings serve the request. */
final class ExtensionReadObserver extends ServiceProvider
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
            $pdo = DB::connection()->getPdo();
            $main = array_find($pdo->query('PRAGMA database_list')->fetchAll(PDO::FETCH_ASSOC),
                static fn (array $attachment): bool => $attachment['name'] === 'main')['file'] ?? null;
            if ($main !== getenv('DB_DATABASE')) {
                throw new RuntimeException('The actual PHP PDO opened another database.');
            }
            $configured = stat($main);
            foreach (glob('/proc/self/fd/[0-9]*') ?: [] as $descriptor) {
                if (@readlink($descriptor) !== $main) {
                    continue;
                }
                $opened = @stat($descriptor);
                if ($opened !== false && $opened['dev'] === $configured['dev'] && $opened['ino'] === $configured['ino']) {
                    extensionEvidence('opened-php', ['device' => $opened['dev'], 'inode' => $opened['ino'], 'front' => hash_file('sha256', $front)]);

                    return;
                }
            }

            throw new RuntimeException('Could not correlate the PHP PDO to an open fixture descriptor.');
        }
        if ($path !== '/api/v1/extensions') {
            return;
        }

        extensionEvidence('ingress', [
            'method' => $_SERVER['REQUEST_METHOD'],
            'path' => $path,
            'remote_addr' => $_SERVER['REMOTE_ADDR'],
            'front' => hash_file('sha256', $front),
        ]);

        $events = $this->app->make('events');
        $events->listen(QueryExecuted::class, static function (QueryExecuted $query): void {
            if (str_contains($query->sql, 'from "settings"')) {
                foreach (debug_backtrace(DEBUG_BACKTRACE_IGNORE_ARGS) as $frame) {
                    if (($frame['class'] ?? null) === ExtensionStore::class && $frame['function'] === 'all') {
                        extensionEvidence('php-settings', ['select' => true]);

                        return;
                    }
                }
            }
        });
        foreach ([MachineBus::class, ExecutorOrderPublisher::class, RustEngineWorker::class, SwampDispatch::class, StartSwampRun::class] as $service) {
            $this->app->resolving($service, static fn () => extensionEvidence('dispatch-services', ['service' => $service]));
        }
        $events->listen(JobQueueing::class, static fn () => extensionEvidence('dispatch-services', ['service' => 'queue']));
        $events->listen(RequestSending::class, static function (RequestSending $event): void {
            extensionEvidence('outbound', [
                'method' => $event->request->method(),
                'path' => parse_url($event->request->url(), PHP_URL_PATH),
            ]);
        });
    }
}

if (realpath($_SERVER['SCRIPT_FILENAME']) !== __FILE__) {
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

    $scope = new SettingScope(SettingScopeType::Gateway);
    $settings = app(SettingRepository::class);
    $settings->put($scope, 'extension.tasks.enabled', null, SettingValueProtection::Secret);
    $settings->put($scope, 'extension.ai-router.enabled', '0');
    $settings->put($scope, 'extension.documents.enabled', '1');
    $settings->put($scope, 'extension.conn.enabled', '01');
} elseif ($argv[1] === 'snapshot') {
    $file = stat(getenv('DB_DATABASE'));
    echo json_encode([
        'device' => $file['dev'],
        'inode' => $file['ino'],
        'settings' => DB::table('settings')->orderBy('scope_type')->orderBy('scope_id')->orderBy('key')
            ->get(['scope_type', 'scope_id', 'key', 'value', 'is_secret', 'updated_at'])->all(),
        'operations' => DB::table('operations')->count(),
        'jobs' => DB::table('jobs')->count(),
    ], JSON_THROW_ON_ERROR)."\n";
} else {
    throw new RuntimeException('Unknown fixture observer command.');
}
