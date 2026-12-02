<?php

declare(strict_types=1);

namespace App\Console\Commands;

use App\Domain\Engine\Engine;
use App\Domain\Engine\NodeBusAccess;
use App\Infrastructure\Engine\EngineBus;
use App\Infrastructure\Engine\RustFirewallNotices;
use App\Infrastructure\Engine\RustFirewallStarts;
use Illuminate\Console\Command;
use Illuminate\Support\Facades\Process;

/**
 * The state machine's one long-running process (ADR 0271): it applies receipts, start events and deadlines as JetStream
 * delivers them, and acknowledges each one only after its transition. It also answers the bus's auth callout for Node
 * connections. `orbit-gateway-engine.service` runs it.
 */
final class EngineConsumeCommand extends Command
{
    protected $signature = 'orbit:engine-consume';

    protected $description = 'Apply executor receipts and state machine events from NATS JetStream';

    public function handle(EngineBus $bus, Engine $engine, RustFirewallNotices $notices, RustFirewallStarts $starts): never
    {
        $rustEngine = config()->string('orbit.rust_engine_socket') !== '';
        $rustVault = config()->string('orbit.rust_family_sockets.vault') !== '';
        $bus->setup();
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
            $rustEngine || $rustVault ? static function () use ($notices, $starts, $rustEngine): void {
                $notices->relay();
                if ($rustEngine) {
                    $starts->dispatch();
                }
            } : null,
        );
    }
}
