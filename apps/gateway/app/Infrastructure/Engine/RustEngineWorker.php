<?php

declare(strict_types=1);

namespace App\Infrastructure\Engine;

use App\Domain\Engine\RustLocalOperation;
use App\Models\Operation;
use Illuminate\Http\Client\ConnectionException;
use Illuminate\Http\Client\PendingRequest;
use Illuminate\Http\Client\Response;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\Facades\Http;
use Illuminate\Support\Facades\Schema;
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

    public function supportsLocalPlan(string $plan): bool
    {
        $reply = $this->matchingWorker();

        return is_array($plans = $reply?->json('plans')) && in_array($plan, $plans, true);
    }

    public function supportsReceiptPlan(string $plan, string $signerSha256): bool
    {
        $reply = $this->matchingWorker();
        if ($reply === null || ! is_array($plans = $reply->json('receipt_plans'))
            || ! in_array($plan, $plans, true) || $reply->json('signer_sha256') !== $signerSha256) {
            return false;
        }

        foreach (config()->array('orbit.executor.public_keys') as $key) {
            $bytes = is_string($key) ? base64_decode($key, strict: true) : false;
            if ($bytes !== false && strlen($bytes) === 32 && hash('sha256', $bytes) === $signerSha256) {
                return true;
            }
        }

        return false;
    }

    private function matchingWorker(): ?Response
    {
        $socket = config()->string('orbit.rust_engine_socket');
        $connection = DB::connection();
        $path = $connection->getDatabaseName();
        if ($socket === '' || $connection->getDriverName() !== 'sqlite' || ! is_file($path)
            || ! Schema::hasTable('rust_firewall_notices')) {
            return null;
        }
        clearstatcache(true, $path);
        $store = stat($path);
        if ($store === false) {
            return null;
        }
        try {
            $reply = $this->client($socket)->timeout(1)->get('http://127.0.0.1/engine/local-plans');
        } catch (ConnectionException) {
            return null;
        }

        return $reply->ok() && $reply->json('store.device') === $store['dev'] && $reply->json('store.inode') === $store['ino'] ? $reply : null;
    }

    /** @param array<string, mixed> $payload */
    public function deliverIfOwned(int $operationId, string $endpoint, array $payload): bool
    {
        $operation = Operation::query()->whereKey($operationId)->where('state->engine->owner', self::Owner)->first();
        if ($operation === null) {
            return false;
        }
        if ($endpoint === 'receipt' && RustLocalOperation::owns($operation)) {
            return true;
        }

        // Ownership was fixed at admission. Route rollback or an absent worker must leave this delivery on JetStream.
        $socket = config()->string('orbit.rust_engine_socket');
        if ($socket === '') {
            throw new RuntimeException('engine.rust_worker_unavailable');
        }
        try {
            $reply = $this->client($socket)->timeout(10)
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

        return true;
    }

    private function client(string $socket): PendingRequest
    {
        return Http::withoutRedirecting()->connectTimeout(1)
            ->withOptions(['proxy' => '', 'curl' => [CURLOPT_UNIX_SOCKET_PATH => $socket]]);
    }
}
