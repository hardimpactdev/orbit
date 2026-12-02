<?php

declare(strict_types=1);

namespace App\Infrastructure\Engine;

use App\Domain\Instances\RustInstanceSettlement;
use App\Models\Operation;
use Illuminate\Http\Client\ConnectionException;
use Illuminate\Support\Facades\Http;
use RuntimeException;

/** The PHP durable consumer acknowledges a Rust-owned delivery only after the worker commits it. */
final readonly class RustEngineWorker
{
    private const string Owner = 'rust';

    public static function owns(Operation $operation): bool
    {
        $engine = $operation->state['engine'] ?? null;

        return is_array($engine) && ($engine['owner'] ?? null) === self::Owner;
    }

    /** @param array<string, mixed> $payload */
    public function deliverIfOwned(int $operationId, string $endpoint, array $payload, ?string $kind = null): bool
    {
        $operation = Operation::query()->whereKey($operationId)->where('state->engine->owner', self::Owner)
            ->when($kind !== null, static fn ($query) => $query->where('kind', $kind))->first(['id', 'kind']);
        if ($operation === null) {
            return false;
        }

        // Ownership was fixed at admission. Route rollback or an absent worker must leave this delivery on JetStream.
        $socket = config()->string('orbit.rust_engine_socket');
        if ($socket === '') {
            throw new RuntimeException('engine.rust_worker_unavailable');
        }
        if ($endpoint === 'event' && ($payload['subject'] ?? null) === 'orbit.engine.deadline') {
            app(RustInstanceSettlement::class)->observePowerJournal($operationId, $operation->kind);
        }
        try {
            $reply = Http::withoutRedirecting()->connectTimeout(1)->timeout(10)
                ->withOptions(['proxy' => '', 'curl' => [CURLOPT_UNIX_SOCKET_PATH => $socket]])
                ->post('http://127.0.0.1/engine/'.$endpoint, $payload);
        } catch (ConnectionException) {
            throw new RuntimeException('engine.rust_worker_unavailable');
        }
        if ($endpoint === 'receipt' && $reply->status() === 422 && $reply->json('error.code') === 'engine.receipt_invalid') {
            throw new MalformedMessage('engine.receipt_invalid');
        }
        if ($reply->status() !== 204) {
            throw new RuntimeException('engine.rust_delivery_unconfirmed');
        }

        app(RustInstanceSettlement::class)->apply($operationId, $operation->kind);

        return true;
    }
}
