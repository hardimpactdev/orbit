<?php

declare(strict_types=1);

namespace App\Console\Commands;

use App\Domain\Engine\Engine;
use App\Domain\Engine\NodeBusAccess;
use App\Infrastructure\Engine\EngineBus;
use App\Infrastructure\Engine\GatewayBus;
use Illuminate\Console\Command;
use Illuminate\Support\Facades\Process;
use Symfony\Component\Process\Exception\ProcessStartFailedException;
use Symfony\Component\Process\Process as Worker;

/**
 * The state machine's one long-running process (ADR 0271): it applies receipts, start events and deadlines as JetStream
 * delivers them, and acknowledges each one only after its transition. It also answers the bus's auth callout for Node
 * connections. `orbit-gateway-engine.service` runs it.
 */
final class EngineConsumeCommand extends Command
{
    protected $signature = 'orbit:engine-consume {--nats-clients : Serve NATS client consumer requests}';

    protected $description = 'Apply executor receipts and state machine events from NATS JetStream';

    public function handle(EngineBus $bus, Engine $engine): never
    {
        if ($this->option('nats-clients')) {
            $bus->serveClientConsumers();
        }
        $bus->setup();
        $worker = GatewayBus::wsPort() === null ? null : new Worker([PHP_BINARY, base_path('artisan'), 'orbit:engine-consume', '--nats-clients'], base_path(), timeout: null);
        $nextStart = 0.0;
        $maintainClientConsumers = static function () use ($worker, &$nextStart): void {
            if ($worker === null || $worker->isRunning() || hrtime(true) / 1e9 < $nextStart) {
                return;
            }
            $nextStart = hrtime(true) / 1e9 + 5;
            try {
                $worker->disableOutput()->start();
            } catch (ProcessStartFailedException $exception) {
                report($exception);
            }
        };
        $maintainClientConsumers();
        $this->line('orbit:engine-consume: consuming receipts and engine events');
        $bus->consume(
            static fn (array $receipt) => $engine->onReceipt($receipt),
            static fn (string $subject, array $event) => $engine->onEvent($subject, $event),
            NodeBusAccess::authorize(...),
            // In a release container systemd waits for this before a start succeeds; the release handover relies on it.
            static function (): void {
                if (is_string(getenv('NOTIFY_SOCKET'))) {
                    Process::run(['systemd-notify', '--ready', '--pid='.getmypid()]);
                }
            },
            $maintainClientConsumers,
        );
    }
}
