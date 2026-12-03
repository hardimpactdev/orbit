<?php

declare(strict_types=1);

namespace Tests\Support;

use App\Domain\Engine\Engine;
use App\Domain\Engine\MachineBus;
use App\Infrastructure\Engine\EngineBus;
use App\Models\Operation;
use Basis\Nats\Client;
use Basis\Nats\Configuration;
use Illuminate\Foundation\Testing\RefreshDatabaseState;
use Illuminate\Support\Facades\DB;

final readonly class ProjectWorkerProof
{
    private function __construct(private EngineBus $bus, private int $messagesBefore) {}

    public static function useMigratedDatabase(): void
    {
        // The worker is already attached to the disposable database migrated by the runner.
        RefreshDatabaseState::$migrated = true;
    }

    public static function publicSocket(): string
    {
        $socket = getenv('PROJECT_PROOF_PUBLIC_SOCKET');

        return $socket === false ? '' : $socket;
    }

    public static function connect(string $socket, string $kind): self
    {
        config([
            'orbit.rust_families' => 'project', 'orbit.rust_socket' => self::publicSocket(),
            'orbit.rust_engine_socket' => $socket,
            'orbit.engine.kinds' => [$kind],
        ]);
        $port = (int) getenv('PROJECT_PROOF_NATS_PORT');
        $seedFile = getenv('PROJECT_PROOF_NATS_SEED_FILE');
        $seed = trim(file_get_contents($seedFile));
        $bus = new EngineBus(static fn (): Client => new Client(new Configuration(
            host: '127.0.0.1', port: $port, nkey: $seed, reconnect: false, timeout: 2,
        )));
        app()->instance(MachineBus::class, $bus);

        $messages = $bus->client()->api('STREAM.INFO.ENGINE')->state->messages;
        // Truncation resets SQLite's sequence between cases. Each start still needs a distinct JetStream dedupe ID.
        DB::table('sqlite_sequence')->where('name', 'operations')->update(['seq' => 100 + $messages]);

        return new self($bus, $messages);
    }

    public function assertNoStart(): void
    {
        expect($this->bus->client()->api('STREAM.INFO.ENGINE')->state->messages)->toBe($this->messagesBefore);
    }

    /** Read the committed start from JetStream and deliver it through the production Gateway handler. */
    public function deliverStart(Operation $operation): void
    {
        expect($this->bus->client()->api('STREAM.INFO.ENGINE')->state->messages)->toBe($this->messagesBefore + 1);
        $message = $this->bus->client()->api('STREAM.MSG.GET.ENGINE', ['last_by_subj' => 'orbit.engine.start'])->message;
        $event = json_decode(base64_decode($message->data, true), true, flags: JSON_THROW_ON_ERROR);
        expect($message->subject)->toBe('orbit.engine.start')->and($event)->toBe(['operation' => $operation->id]);
        app(Engine::class)->onEvent($message->subject, $event);
    }
}
