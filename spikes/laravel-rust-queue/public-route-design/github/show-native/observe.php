<?php

declare(strict_types=1);

use App\Domain\Engine\MachineBus;
use App\Domain\Executor\ExecutorOrderPublisher;
use App\Domain\GitHub\GitHubAppCredentials;
use App\Domain\GitHub\GitHubAppStore;
use App\Domain\Settings\SettingRepository;
use App\Domain\Settings\SettingScope;
use App\Domain\Settings\SettingScopeType;
use App\Infrastructure\Engine\RustEngineWorker;
use App\Infrastructure\Swamp\StartSwampRun;
use App\Infrastructure\Swamp\SwampCommandStep;
use App\Models\Node;
use Carbon\CarbonImmutable;
use Illuminate\Contracts\Console\Kernel;
use Illuminate\Database\Events\QueryExecuted;
use Illuminate\Encryption\Encrypter;
use Illuminate\Http\Client\Events\RequestSending;
use Illuminate\Http\Client\Events\ResponseReceived;
use Illuminate\Queue\Events\JobQueueing;
use Illuminate\Support\Facades\Crypt;
use Illuminate\Support\Facades\Date;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\ServiceProvider;

require_once getenv('GITHUB_SHOW_FIXTURE_GATEWAY').'/vendor/autoload.php';

const SHOW_CLOCK = '2026-12-02T12:05:00.123000Z';
const SHOW_OBSERVED = '2026-12-02T12:00:00.123Z';
const SHOW_KEY = 'synthetic-app-show-r3-key';
const SHOW_KEYS = ['github.app', 'github.app.private_key', 'github.app.registration', 'github.app.installations'];
const SHOW_PRIVATE = 'http://127.0.0.1/api/v1/github/app/show';

function showEvidence(string $name, array $row): void
{
    file_put_contents(getenv('GITHUB_SHOW_FIXTURE_LOGS')."/{$name}.jsonl", json_encode($row, JSON_THROW_ON_ERROR)."\n", FILE_APPEND | LOCK_EX);
}

final class GitHubShowEvidenceEncrypter extends Encrypter
{
    public function decryptString($payload)
    {
        $answer = parent::decryptString($payload);
        showEvidence('decryptions', ['synthetic_app_key' => $answer === SHOW_KEY]);

        return $answer;
    }
}

final class GitHubShowEvidenceObserver extends ServiceProvider
{
    public function boot(): void
    {
        if (PHP_SAPI !== 'fpm-fcgi' || parse_url($_SERVER['REQUEST_URI'], PHP_URL_PATH) !== '/api/v1/github/app') {
            return;
        }
        $front = realpath($_SERVER['SCRIPT_FILENAME']);
        if ($front !== base_path('public/index.php')) {
            throw new RuntimeException('Request did not use the pinned PHP front controller.');
        }
        Date::setTestNow(CarbonImmutable::parse(SHOW_CLOCK));
        showEvidence('ingress', ['method' => $_SERVER['REQUEST_METHOD'], 'peer' => $_SERVER['REMOTE_ADDR'],
            'front' => hash_file('sha256', $front), 'time' => now()->format('Y-m-d\TH:i:s.uP')]);
        $this->app->extend('encrypter', static fn (Encrypter $original) => (new GitHubShowEvidenceEncrypter($original->getKey(), config()->string('app.cipher')))
            ->previousKeys($original->getPreviousKeys()));
        Crypt::clearResolvedInstance('encrypter');

        $events = $this->app->make('events');
        $events->listen(QueryExecuted::class, static function (QueryExecuted $query): void {
            if (str_starts_with($query->sql, 'select ') && str_contains($query->sql, 'from "settings"')
                && ($query->bindings[0] ?? null) === 'gateway' && ($query->bindings[1] ?? null) === 0
                && in_array($key = $query->bindings[2] ?? null, SHOW_KEYS, true)) {
                showEvidence('app-settings', ['key' => $key]);

                return;
            }
            $kind = match (true) {
                str_contains($query->sql, '"activity_log"') => 'activity',
                str_contains($query->sql, '"nodes"'), str_contains($query->sql, '"node_roles"'), str_contains($query->sql, '"node_access"') => 'admission_or_activity_caller',
                default => 'other',
            };
            showEvidence('other-sql', ['kind' => $kind, 'verb' => strtok($query->sql, ' ')]);
        });
        foreach ([MachineBus::class, ExecutorOrderPublisher::class, RustEngineWorker::class, SwampCommandStep::class, StartSwampRun::class] as $service) {
            $this->app->resolving($service, static fn () => showEvidence('dispatch-services', ['service' => $service]));
        }
        $events->listen(JobQueueing::class, static fn () => showEvidence('dispatch-services', ['service' => 'queue']));
        $events->listen(RequestSending::class, static function (RequestSending $event): void {
            $request = $event->request;
            if ($request->url() !== SHOW_PRIVATE || $request->method() !== 'POST') {
                showEvidence('external-attempts', ['blocked' => true]);
                throw new RuntimeException('The proof permits only the private projection exchange.');
            }
            $payload = $request->data();
            $app = $payload['app'] ?? [];
            $time = $payload['time'] ?? [];
            if (array_keys($payload) !== ['app', 'installations', 'time']
                || $payload['installations'] !== []
                || $app !== ['name' => 'Synthetic Show', 'slug' => 'show-r3', 'app_id' => 741, 'owner' => 'example owner',
                    'url' => 'https://example.invalid/apps/show', 'settings_url' => 'https://github.com/organizations/example%20owner/settings/apps/show-r3']
                || $time !== ['literal' => SHOW_OBSERVED, 'observed' => ['seconds' => 1796212800, 'microseconds' => 123000],
                    'cutoff' => ['seconds' => 1796212800, 'microseconds' => 123000]]) {
                throw new RuntimeException('Private projection input differs from the approved synthetic fixture.');
            }
            showEvidence('outbound', ['method' => $request->method(), 'path' => parse_url($request->url(), PHP_URL_PATH),
                'peer' => $request->header('X-Orbit-Ingress-Peer'), 'request_id' => $request->header('X-Orbit-Request-Id'), 'payload' => $payload]);
        });
        $events->listen(ResponseReceived::class, static fn (ResponseReceived $event) => showEvidence('private-reply', ['status' => $event->response->status()]));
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
    DB::table('node_roles')->insert(['node_id' => 1, 'role' => 'gateway', 'status' => 'active']);
    Node::query()->findOrFail(2)->accessibleNodes()->attach(1);
    app(GitHubAppStore::class)->put(new GitHubAppCredentials(741, 'show-r3', 'Synthetic Show', 'example owner', 'organization', 'https://example.invalid/apps/show', SHOW_KEY));
    app(SettingRepository::class)->put(new SettingScope(SettingScopeType::Gateway), 'github.app.installations',
        json_encode(['app_id' => 741, 'observed_at' => SHOW_OBSERVED, 'installations' => []], JSON_THROW_ON_ERROR));
} elseif ($argv[1] === 'snapshot') {
    $settings = DB::table('settings')->orderBy('scope_type')->orderBy('scope_id')->orderBy('key')
        ->get(['scope_type', 'scope_id', 'key', 'value', 'is_secret', 'updated_at'])->all();
    echo json_encode(['settings_sha256' => hash('sha256', json_encode($settings, JSON_THROW_ON_ERROR)),
        'operations' => DB::table('operations')->count(), 'engine_steps' => DB::table('operation_engine_steps')->count(),
        'jobs' => DB::table('jobs')->count(), 'activity' => DB::table('activity_log')->where('command', 'github:app:show')
            ->get(['request_id', 'caller_node_id', 'command', 'status', 'error_code'])->all()], JSON_THROW_ON_ERROR)."\n";
} else {
    throw new RuntimeException('Unknown fixture observer command.');
}
