<?php

declare(strict_types=1);

use App\Infrastructure\Engine\RustEngineWorker;

it('waits for the worker longer than the slowest local step and less than the consumer ack wait', function (): void {
    // probe_tls (apps/gateway-rust/src/route_engine.rs): three 5 s attempts with a 1 s pause between them.
    $slowestLocalStep = 3 * 5 + 2 * 1;
    // EngineBus's gateway-engine consumer: ack_wait 30 s (app/Infrastructure/Engine/EngineBus.php).
    $consumerAckWait = 30;

    expect(RustEngineWorker::DeliverySeconds)->toBeGreaterThan($slowestLocalStep)
        ->and(RustEngineWorker::DeliverySeconds)->toBeLessThan($consumerAckWait);
});
