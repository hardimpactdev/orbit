<?php

declare(strict_types=1);

use App\Domain\Broadcasting\RecordBroadcast;
use App\Domain\Metrics\ExporterPreference;
use App\Domain\Metrics\ExporterPreferenceRepository;
use App\Domain\Nodes\ManagedNodeEligibility;
use App\Infrastructure\AgentView\WebSocketClient;
use App\Infrastructure\AgentView\WebSocketEndpoint;
use App\Infrastructure\Swamp\SwampRunSubscriber;
use App\Models\Node;
use App\Models\Operation;
use Illuminate\Contracts\Console\Kernel;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\ServiceProvider;

require_once getenv('FIXTURE_GATEWAY').'/vendor/autoload.php';

function fixtureAppend(string $stream, array $row): void
{
    file_put_contents(getenv('FIXTURE_DIR').'/'.$stream.'.jsonl',
        json_encode(['observed_at_ms' => (int) (microtime(true) * 1000), ...$row], JSON_THROW_ON_ERROR)."\n", FILE_APPEND | LOCK_EX);
}

/** Records wire message metadata and delegates each unchanged call to the production client. */
final readonly class FixtureSocket implements WebSocketClient
{
    public function __construct(private WebSocketClient $client) {}

    public function connect(WebSocketEndpoint $endpoint, float $timeoutSeconds): void
    {
        fixtureAppend('swamp-wire', ['direction' => 'connect', 'address' => $endpoint->address, 'port' => $endpoint->port]);
        $this->client->connect($endpoint, $timeoutSeconds);
    }

    public function send(array $message): void
    {
        $payload = $message['payload'] ?? [];
        fixtureAppend('swamp-wire', ['direction' => 'send', 'type' => $message['type'] ?? null, 'id' => $message['id'] ?? null,
            'workflow' => $payload['workflowIdOrName'] ?? null, 'run_id' => $payload['runId'] ?? null,
            'start_key' => $payload['runtimeTags']['orbit_start_key'] ?? null]);
        $this->client->send($message);
    }

    public function receive(float $timeoutSeconds): array
    {
        $messages = $this->client->receive($timeoutSeconds);
        foreach ($messages as $message) {
            fixtureAppend('swamp-wire', ['direction' => 'receive', 'type' => $message['type'] ?? null,
                'id' => $message['id'] ?? null, 'event' => $message['event']['kind'] ?? null,
                'run_id' => $message['event']['run']['id'] ?? $message['payload']['runId'] ?? null,
                'code' => $message['error']['code'] ?? null]);
        }

        return $messages;
    }

    public function close(): void
    {
        $this->client->close();
    }

    public function isConnected(): bool
    {
        return $this->client->isConnected();
    }
}

final class FixtureObserver extends ServiceProvider
{
    public function boot(): void
    {
        $this->app->extend(WebSocketClient::class, static fn (WebSocketClient $client): FixtureSocket => new FixtureSocket($client));
        $this->app->make('events')->listen(RecordBroadcast::class, static function (RecordBroadcast $event): void {
            if (($event->data['kind'] ?? null) === 'metrics.exporter_enable') {
                fixtureAppend('notices', ['channel' => $event->broadcastOn()[0]->name, 'envelope' => $event->broadcastWith()]);
            }
        });
        \Illuminate\Support\Facades\Http::globalMiddleware(
            static fn (callable $handler): Closure => static function (
                \Psr\Http\Message\RequestInterface $request, array $options,
            ) use ($handler): \GuzzleHttp\Promise\PromiseInterface {
                $path = $request->getUri()->getPath();
                $sent = (int) (microtime(true) * 1000);

                return $handler($request, $options)->then(
                    static function (\Psr\Http\Message\ResponseInterface $response) use ($request, $path, $sent) {
                        $record = ['method' => $request->getMethod(), 'path' => $path,
                            'sent_at_ms' => $sent, 'http' => $response->getStatusCode()];
                        if ($path === '/engine/local-plans' && $response->getStatusCode() === 200) {
                            $body = $response->getBody();
                            $position = $body->tell();
                            $plans = json_decode((string) $body, true, flags: JSON_THROW_ON_ERROR);
                            $body->seek($position);
                            $database = stat(getenv('DB_DATABASE'));
                            $record['worker'] = $plans;
                            $record['gateway_store'] = ['device' => $database['dev'], 'inode' => $database['ino']];
                        }
                        fixtureAppend('gateway-outbound', $record);

                        return $response;
                    },
                );
            },
        );
        if (PHP_SAPI === 'cli-server') {
            $front = realpath($_SERVER['SCRIPT_FILENAME']);
            if ($front !== base_path('public/index.php')) {
                throw new RuntimeException('Request did not enter the pinned Gateway front controller.');
            }
            fixtureAppend('ingress', ['method' => $_SERVER['REQUEST_METHOD'], 'path' => $_SERVER['REQUEST_URI'],
                'remote_addr' => $_SERVER['REMOTE_ADDR'], 'front' => $front, 'sha256' => hash_file('sha256', $front)]);
        }
    }
}

if (realpath($_SERVER['SCRIPT_FILENAME']) !== __FILE__) {
    return;
}

$app = require getcwd().'/bootstrap/app.php';
$app->make(Kernel::class)->bootstrap();
$repo = app(ExporterPreferenceRepository::class);
switch ($argv[1]) {
    case 'seed':
        $base = getenv('FIXTURE_DIR');
        [$type, $key] = explode(' ', trim(file_get_contents($base.'/target.pub')));
        DB::table('nodes')->insert([
            ['id' => 1, 'name' => 'fixture-gateway', 'status' => 'active', 'platform' => 'linux', 'user' => 'root',
                'public_ssh_host' => '127.0.0.1', 'wireguard_ip' => '127.0.0.1',
                'ssh_host_key_type' => null, 'ssh_host_key' => null, 'ssh_host_fingerprint' => null],
            ['id' => 2, 'name' => 'fixture-exporter', 'status' => 'active', 'platform' => 'linux', 'user' => 'root',
                'public_ssh_host' => '127.0.0.2', 'wireguard_ip' => '127.0.0.2',
                'ssh_host_key_type' => $type, 'ssh_host_key' => $key, 'ssh_host_fingerprint' => trim(file_get_contents($base.'/fingerprint'))],
        ]);
        DB::table('node_roles')->insert([
            ['id' => 1, 'node_id' => 1, 'role' => 'gateway', 'status' => 'active'],
            ['id' => 2, 'node_id' => 1, 'role' => 'swamp', 'status' => 'active'],
        ]);
        $repo->put(2, ExporterPreference::Disabled);
        break;
    case 'read':
        $node = Node::findOrFail(2);
        echo json_encode(['preference' => $repo->get(2)?->value,
            'managed' => app(ManagedNodeEligibility::class)->allows($node),
            'metrics_assignments' => DB::table('node_roles')->where('role', 'metrics')->count(),
            'roles' => DB::table('node_roles')->select('node_id', 'role', 'status')->get(),
            'kind_counts' => DB::table('operations')->selectRaw('kind, count(*) as count')->groupBy('kind')->get()], JSON_THROW_ON_ERROR)."\n";
        break;
    case 'restore':
        $repo->put(2, ExporterPreference::Disabled);
        if ($repo->get(2) !== ExporterPreference::Disabled) {
            throw new RuntimeException('Fixture preference did not restore.');
        }
        echo "preference_restored=disabled\n";
        break;
    case 'nats-config':
        echo App\Infrastructure\Engine\GatewayBus::config();
        break;
    case 'bus':
        $secret = Basis\Nats\NKeys\SecretKey::fromSeed(App\Infrastructure\Engine\GatewayBus::gatewaySeed());
        $bus = stream_socket_client('tcp://127.0.0.1:14222', $errno, $errstr, 3);
        if (! $bus) {
            throw new RuntimeException('Fixture bus is unavailable.');
        }
        $info = json_decode(substr((string) fgets($bus), 5), true, flags: JSON_THROW_ON_ERROR);
        $signature = sodium_crypto_sign_detached($info['nonce'], $secret->value);
        $connect = json_encode(['name' => 'metrics-enable-proof-observer', 'verbose' => false, 'headers' => true,
            'nkey' => $secret->getPublicKey(), 'sig' => rtrim(strtr(base64_encode($signature), '+/', '-_'), '=')], JSON_THROW_ON_ERROR);
        fwrite($bus, "CONNECT $connect\r\nSUB orbit.> 1\r\nPING\r\n");
        while (($line = fgets($bus)) !== false) {
            $parts = explode(' ', trim($line));
            switch ($parts[0]) {
                case 'PING':
                    fwrite($bus, "PONG\r\n");
                    break;
                case 'PONG':
                    echo "ready\n";
                    break;
                case '-ERR':
                    throw new RuntimeException('Fixture bus rejected the observer.');
                case 'MSG':
                case 'HMSG':
                    $bytes = (int) end($parts);
                    $header = $parts[0] === 'HMSG' ? (int) $parts[count($parts) - 2] : 0;
                    $frame = stream_get_contents($bus, $bytes + 2);
                    if (strlen($frame) !== $bytes + 2) {
                        throw new RuntimeException('Incomplete fixture bus frame.');
                    }
                    $body = substr($frame, $header, $bytes - $header);
                    fixtureAppend('bus', ['subject' => $parts[1], 'reply' => str_starts_with($parts[3], '$JS.ACK.') ? $parts[3] : null,
                        'header' => trim(substr($frame, 0, $header)), 'body' => json_decode($body, true)]);
                    break;
            }
        }
        break;
    case 'follow':
        $subscriber = app(SwampRunSubscriber::class);
        $until = microtime(true) + 60;
        try {
            do {
                $subscriber->recover();
                $subscriber->pass();
                if (Operation::query()->where('kind', 'metrics.exporter_enable')->whereNotNull('finished_at')->exists()) {
                    break 2;
                }
                usleep(100000);
            } while (microtime(true) < $until);
        } finally {
            $subscriber->close();
        }
        throw new RuntimeException('Stock Swamp subscriber timed out.');
    default:
        exit(2);
}
