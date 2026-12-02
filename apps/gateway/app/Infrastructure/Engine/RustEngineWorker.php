<?php

declare(strict_types=1);

namespace App\Infrastructure\Engine;

use App\Domain\Engine\Engine;
use App\Domain\Engine\MachineBus;
use App\Domain\Engine\RustLocalOperation;
use App\Domain\Tasks\TaskSyncEngineFlow;
use App\Infrastructure\Swamp\NativeStepFailure;
use App\Support\ValidatedData;
use App\Models\Operation;
use Illuminate\Http\Client\ConnectionException;
use Illuminate\Http\Client\PendingRequest;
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
        $socket = config()->string('orbit.rust_engine_socket');
        $connection = DB::connection();
        $path = $connection->getDatabaseName();
        if ($socket === '' || $connection->getDriverName() !== 'sqlite' || ! is_file($path)
            || ! Schema::hasTable('rust_firewall_notices')) {
            return false;
        }
        clearstatcache(true, $path);
        $store = stat($path);
        if ($store === false) {
            return false;
        }
        try {
            $reply = $this->client($socket)->timeout(1)->get('http://127.0.0.1/engine/local-plans');
        } catch (ConnectionException) {
            return false;
        }

        return $reply->ok() && $reply->json('store.device') === $store['dev'] && $reply->json('store.inode') === $store['ino']
            && is_array($plans = $reply->json('plans')) && in_array($plan, $plans, true);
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
        if ($operation->kind === TaskSyncEngineFlow::Kind) {
            if ($endpoint === 'event') {
                app(TaskSyncEngineFlow::class)->refreshRustCredential($operation, app(MachineBus::class), Engine::nowMs());
            } elseif (is_array($payload['line'] ?? null)) {
                $line = &$payload['line'];
                if (is_array($line['first'] ?? null)) {
                    $this->redactSyncReceipt($operation, $line['first']);
                }
                $this->redactSyncReceipt($operation, $line);
            }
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

    /** @param array<string, mixed> $line */
    private function redactSyncReceipt(Operation $operation, array &$line): void
    {
        $detail = $line['detail'] ?? null;
        if (is_string($detail) && $detail !== '') {
            $step = explode(':', ValidatedData::string($line['operation'] ?? ''), 2)[1] ?? '';
            $line['detail'] = app(NativeStepFailure::class)->written($step, $detail, $operation)['detail'];
        }
    }

    private function client(string $socket): PendingRequest
    {
        return Http::withoutRedirecting()->connectTimeout(1)
            ->withOptions(['proxy' => '', 'curl' => [CURLOPT_UNIX_SOCKET_PATH => $socket]]);
    }
}
