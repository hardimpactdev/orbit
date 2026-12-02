<?php

declare(strict_types=1);

use App\Domain\Broadcasting\RecordBroadcast;
use App\Infrastructure\AgentView\StreamWebSocketClient;
use App\Infrastructure\AgentView\WebSocketClient;
use App\Infrastructure\AgentView\WebSocketEndpoint;
use App\Infrastructure\Swamp\SwampRunSubscriber;
use Illuminate\Support\ServiceProvider;
use Psr\Log\LoggerInterface;

require_once getenv('MD3_GATEWAY').'/vendor/autoload.php';

function md3Observe(string $stream, array $row): void
{
    file_put_contents(getenv('MD3_OBSERVATIONS').'/'.$stream.'.jsonl',
        json_encode(['observed_ns' => hrtime(true), ...$row], JSON_THROW_ON_ERROR)."\n", FILE_APPEND | LOCK_EX);
}

/** Record outbound Swamp methods while sending every frame on the stock socket. */
final class DisableSwampObserver implements WebSocketClient
{
    public function __construct(private readonly WebSocketClient $socket) {}

    public function connect(WebSocketEndpoint $endpoint, float $timeoutSeconds): void
    {
        $this->socket->connect($endpoint, $timeoutSeconds);
    }

    public function send(array $message): void
    {
        $this->socket->send($message);
        $payload = $message['payload'] ?? [];
        md3Observe('swamp-wire', ['method' => $message['type'] ?? null, 'request' => $message['id'] ?? null,
            'workflow_or_id' => $payload['workflowIdOrName'] ?? $payload['runId'] ?? null,
            'operation_id' => $payload['inputs']['operation_id'] ?? null,
            'start_key' => $payload['runtimeTags']['orbit_start_key'] ?? null]);
    }

    public function receive(float $timeoutSeconds): array
    {
        return $this->socket->receive($timeoutSeconds);
    }

    public function close(): void
    {
        $this->socket->close();
    }

    public function isConnected(): bool
    {
        return $this->socket->isConnected();
    }
}

final class DisableProofObserver extends ServiceProvider
{
    public function register(): void
    {
        $this->app->extend(WebSocketClient::class, static fn (WebSocketClient $socket) => new DisableSwampObserver($socket));
        $this->app->singleton(SwampRunSubscriber::class, static fn ($app) => new SwampRunSubscriber(
            new DisableSwampObserver(StreamWebSocketClient::forSwamp()), $app->make(LoggerInterface::class)));
    }

    public function boot(): void
    {
        $this->app->make('events')->listen(RecordBroadcast::class, static function (RecordBroadcast $event): void {
            if (($event->data['kind'] ?? null) === 'metrics.exporter_disable') {
                md3Observe('notices', ['channel' => $event->broadcastOn()[0]->name, ...$event->broadcastWith()]);
            }
        });
    }
}
