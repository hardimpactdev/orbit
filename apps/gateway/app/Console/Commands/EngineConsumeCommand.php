<?php

declare(strict_types=1);

namespace App\Console\Commands;

use App\Domain\Engine\Engine;
use App\Domain\Engine\NodeBusAccess;
use App\Domain\Schedules\RustScheduleDue;
use App\Domain\Schedules\SchedulePrivateMaterial;
use App\Infrastructure\Engine\EngineBus;
use App\Infrastructure\Engine\GatewayBus;
use App\Infrastructure\Engine\RustFirewallNotices;
use App\Infrastructure\Engine\RustFirewallStarts;
use App\Infrastructure\Engine\RustRouterUnsetNotices;
use App\Infrastructure\Tasks\RustTaskCancelEffects;
use Illuminate\Console\Command;
use Illuminate\Support\Facades\Process;
use Symfony\Component\Process\Exception\ProcessStartFailedException;
use Symfony\Component\Process\Process as Worker;
use Throwable;

/**
 * The state machine's one long-running process (ADR 0271): it applies receipts, start events and deadlines as JetStream
 * delivers them, and acknowledges each one only after its transition. It also answers the bus's auth callout for Node
 * connections. `orbit-gateway-engine.service` runs it.
 */
final class EngineConsumeCommand extends Command
{
    protected $signature = 'orbit:engine-consume {--nats-clients : Serve NATS client consumer requests}';

    protected $description = 'Apply executor receipts and state machine events from NATS JetStream';

    public function handle(EngineBus $bus, Engine $engine, RustFirewallNotices $notices, RustFirewallStarts $starts): never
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
        $rustEngine = config()->string('orbit.rust_engine_socket') !== '';
        // The cron dispatcher runs with the default material key path. The key is made here once when nothing was ever sealed; a
        // missing or refused key is reported, and each due fire then records the Schedule runtime as unavailable.
        $cron = $rustEngine ? app(RustScheduleDue::class) : null;
        if ($cron !== null && ($problem = app(SchedulePrivateMaterial::class)->ensure()) !== null) {
            $this->warn("orbit:engine-consume: the Schedule material key is {$problem}");
        }
        $relayTasks = config()->string('task_cancel.rust_socket') !== '';
        $nextRustTick = 0;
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
            static function () use ($maintainClientConsumers, $notices, $starts, $cron, $rustEngine, $relayTasks, &$nextRustTick): void {
                $maintainClientConsumers();
                if (hrtime(true) < $nextRustTick) {
                    return;
                }
                $nextRustTick = hrtime(true) + 250_000_000;
                try {
                    app(RustRouterUnsetNotices::class)->relay();
                    // Always: a notice released by a writer whose setting was removed since must still go out. On an empty
                    // table this is one query.
                    $notices->relay();
                    if ($relayTasks) {
                        app(RustTaskCancelEffects::class)->relay();
                    }
                    if ($rustEngine) {
                        $starts->dispatch();
                    }
                    $cron?->dispatch();
                } catch (Throwable $exception) {
                    report($exception);
                    $nextRustTick = hrtime(true) + 1_000_000_000;
                }
            },
        );
    }
}
