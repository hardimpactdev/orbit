<?php

declare(strict_types=1);

use App\Domain\Broadcasting\RecordBroadcast;
use App\Domain\GitHub\GitHubAppCredentials;
use App\Domain\GitHub\GitHubAppStore;
use App\Domain\Nodes\RoleName;
use App\Domain\Settings\SettingRepository;
use App\Domain\Settings\SettingScope;
use App\Domain\Settings\SettingScopeType;
use App\Domain\Settings\SettingValueProtection;
use App\Models\Node;
use Illuminate\Contracts\Console\Kernel;
use Illuminate\Database\Connectors\SQLiteConnector;
use Illuminate\Database\Events\QueryExecuted;
use Illuminate\Encryption\Encrypter;
use Illuminate\Foundation\Http\Events\RequestHandled;
use Illuminate\Http\Client\Events\RequestSending;
use Illuminate\Queue\Events\JobQueueing;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\ServiceProvider;

require_once getenv('DESTROY_GATEWAY').'/vendor/autoload.php';

final class GitHubAppDestroyProbe extends ServiceProvider
{
    public static function phase(): ?string
    {
        if (PHP_SAPI !== 'fpm-fcgi' || ($_SERVER['REQUEST_URI'] ?? null) !== '/api/v1/github/app') {
            return null;
        }

        return match ($_SERVER['REQUEST_METHOD'] ?? null) {
            'DELETE' => 'destroy',
            'GET' => 'show',
            default => null,
        };
    }

    public static function observe(string $stream, array $data): void
    {
        $data['phase'] = self::phase();
        file_put_contents(getenv('DESTROY_EVIDENCE')."/{$stream}.jsonl", json_encode($data, JSON_THROW_ON_ERROR)."\n", FILE_APPEND | LOCK_EX);
    }

    public function register(): void
    {
        if (self::phase() === null) {
            return;
        }
        $this->app->bind('db.connector.sqlite', static fn () => new class extends SQLiteConnector
        {
            protected function createPdoConnection($dsn, $username, #[SensitiveParameter] $password, $options): PDO
            {
                return new GitHubAppProbePdo($dsn, $username, $password, $options);
            }
        });
        $this->app->extend('encrypter', static function (Encrypter $inner): Encrypter {
            return new class($inner) extends Encrypter
            {
                public function __construct(Encrypter $inner)
                {
                    parent::__construct($inner->getKey(), config('app.cipher'));
                    $this->previousKeys($inner->getPreviousKeys());
                }

                public function decryptString(#[SensitiveParameter] $payload)
                {
                    GitHubAppDestroyProbe::observe('decrypt', ['boundary' => 'encrypter']);

                    return parent::decryptString($payload);
                }
            };
        });
    }

    public function boot(): void
    {
        if (PHP_SAPI === 'fpm-fcgi' && ($_SERVER['REQUEST_URI'] ?? null) === '/up') {
            $main = array_find(DB::connection()->getPdo()->query('PRAGMA database_list')->fetchAll(PDO::FETCH_ASSOC),
                static fn (array $attachment): bool => $attachment['name'] === 'main')['file'] ?? null;
            if ($main !== getenv('DB_DATABASE')) {
                throw new RuntimeException('Fixture PDO opened a different SQLite file.');
            }
            $identity = stat($main);
            foreach (glob('/proc/self/fd/[0-9]*') ?: [] as $descriptor) {
                if (@readlink($descriptor) === $main && ($opened = @stat($descriptor)) !== false
                    && $opened['dev'] === $identity['dev'] && $opened['ino'] === $identity['ino']) {
                    self::observe('opened-php', ['device' => $opened['dev'], 'inode' => $opened['ino']]);

                    return;
                }
            }
            throw new RuntimeException('Fixture PDO has no matching open descriptor.');
        }
        if (self::phase() === null) {
            return;
        }
        if (realpath($_SERVER['SCRIPT_FILENAME']) !== base_path('public/index.php')) {
            throw new RuntimeException('Request did not use the packaged front controller.');
        }
        $events = $this->app->make('events');
        $events->listen(QueryExecuted::class, static function (QueryExecuted $query): void {
            if (str_contains($query->sql, '"settings"')) {
                $keys = array_values(array_filter($query->bindings, static fn (mixed $binding): bool => is_string($binding)
                    && in_array($binding, ['github.app', 'github.app.private_key', 'github.app.registration', 'github.app.installations'], true)));
                if ($keys !== []) {
                    self::observe('settings', ['sql' => $query->sql, 'keys' => $keys]);
                }
            }
        });
        $events->listen(RequestHandled::class, static function (RequestHandled $event): void {
            self::observe('wire', ['status' => $event->response->getStatusCode(), 'header_request_id' => $event->response->headers->get('X-Orbit-Request-Id'),
                'peer' => $event->request->server->getString('REMOTE_ADDR'), 'body' => json_decode($event->response->getContent(), true, flags: JSON_THROW_ON_ERROR)]);
        });
        $events->listen(RequestSending::class, static fn (RequestSending $event) => self::observe('transport', [
            'method' => $event->request->method(), 'url' => $event->request->url(),
        ]));
        $events->listen(JobQueueing::class, static fn () => self::observe('dispatch', ['transport' => 'queue']));
        $events->listen(RecordBroadcast::class, static fn (RecordBroadcast $event) => self::observe('notices', ['type' => $event->type->value, 'channel' => $event->channel]));
    }
}

final class GitHubAppProbePdo extends Pdo\Sqlite
{
    private function identityProbe(string $query): void
    {
        if (strcasecmp(trim($query), 'PRAGMA database_list') === 0) {
            GitHubAppDestroyProbe::observe('pdo', ['event' => 'probe_main']);
        }
    }

    public function query(string $query, ?int $fetchMode = null, mixed ...$fetchModeArgs): PDOStatement|false
    {
        $this->identityProbe($query);

        return parent::query($query, $fetchMode, ...$fetchModeArgs);
    }

    public function prepare(string $query, array $options = []): PDOStatement|false
    {
        $this->identityProbe($query);

        return parent::prepare($query, $options);
    }

    public function exec(string $statement): int|false
    {
        if (str_starts_with(strtoupper(trim($statement)), 'BEGIN')) {
            GitHubAppDestroyProbe::observe('pdo', ['event' => 'begin']);
        }

        return parent::exec($statement);
    }

    public function commit(): bool
    {
        $committed = parent::commit();
        GitHubAppDestroyProbe::observe('pdo', ['event' => 'commit']);

        return $committed;
    }
}

if (realpath($_SERVER['SCRIPT_FILENAME']) !== __FILE__) {
    return;
}

$app = require getcwd().'/bootstrap/app.php';
$app->make(Kernel::class)->bootstrap();
DB::table('nodes')->insert([
    ['id' => 1, 'name' => 'fixture-gateway', 'status' => 'active', 'platform' => 'linux', 'user' => 'orbit',
        'wireguard_ip' => '10.45.0.1', 'public_ssh_host' => '10.45.0.1'],
    ['id' => 2, 'name' => 'fixture-caller', 'status' => 'active', 'platform' => 'linux', 'user' => 'orbit',
        'wireguard_ip' => '10.45.0.2', 'public_ssh_host' => '10.45.0.2'],
]);
DB::table('node_roles')->insert(['node_id' => 1, 'role' => RoleName::Gateway->value, 'status' => 'active']);
Node::query()->findOrFail(2)->accessibleNodes()->attach(1);
app(GitHubAppStore::class)->put(new GitHubAppCredentials(42, 'fixture-app', 'Fixture App', 'fixture owner', 'organization', 'https://github.com/apps/fixture-app', 'synthetic-only'));
$settings = app(SettingRepository::class);
$scope = new SettingScope(SettingScopeType::Gateway);
$settings->put($scope, 'github.app.registration', 'synthetic-pending', SettingValueProtection::Secret);
$settings->put($scope, 'github.app.installations', '{"app_id":42,"installations":[]}');
$settings->put($scope, 'github.app.sentinel', 'unrelated');
