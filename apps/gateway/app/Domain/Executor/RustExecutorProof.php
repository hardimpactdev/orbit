<?php

declare(strict_types=1);

namespace App\Domain\Executor;

use App\Infrastructure\Executor\ExecutorWaitResult;
use App\Infrastructure\Executor\ExecutorWaitStatus;
use App\Models\Operation;
use App\Support\ValidatedData;
use Illuminate\Http\Client\ConnectionException;
use Illuminate\Support\Facades\Http;
use RuntimeException;

/** Call the private Rust settlement for an admitted managed executor fixture. */
final readonly class RustExecutorProof
{
    public function __construct(private string $socket) {}

    /** Returns false if cancellation or settlement already won before the stock send. */
    public function start(Operation $operation): bool
    {
        $this->request($operation, 'start');
        $operation->refresh();

        return ! $operation->status->terminal();
    }

    public function finish(Operation $operation, ExecutorWaitResult $wait): ExecutorWaitResult
    {
        $response = $this->request($operation, 'finish', [
            'status' => $wait->status->value,
            'accepted_ms' => $wait->acceptedMs,
            'line_json' => $wait->line === null ? null : json_encode($wait->line, JSON_THROW_ON_ERROR),
        ]);
        if ($response === null || ! is_string($response['status'] ?? null)
            || ($status = ExecutorWaitStatus::tryFrom($response['status'])) === null
            || ! array_key_exists('line_json', $response)) {
            throw new RuntimeException('Invalid Rust executor proof verdict.');
        }
        $line = $response['line_json'] === null ? null : ValidatedData::object(
            json_decode(ValidatedData::string($response['line_json']), true, flags: JSON_THROW_ON_ERROR),
        );
        $operation->refresh();

        return new ExecutorWaitResult($status, $wait->acceptedMs, $wait->elapsedMs, $line);
    }

    public function abort(Operation $operation): void
    {
        $this->request($operation, 'finish');
        $operation->refresh();
    }

    /**
     * @param  array<string,mixed>|null  $wait
     * @return array<string,mixed>|null
     */
    private function request(Operation $operation, string $transition, ?array $wait = null): ?array
    {
        if (($operation->state['executor_proof_owner'] ?? null) !== 'rust' || ! str_starts_with($this->socket, '/')) {
            throw new RuntimeException('Invalid Rust executor proof binding.');
        }
        try {
            $reply = Http::withoutRedirecting()->connectTimeout(1)->timeout(5)
                ->withOptions(['proxy' => '', 'curl' => [CURLOPT_UNIX_SOCKET_PATH => $this->socket]])
                ->withHeader('X-Orbit-Ingress-Peer', '127.0.0.1')
                ->post('http://127.0.0.1/engine/executor-proof/'.$transition, [
                    'operation' => $operation->id, 'request_id' => $operation->request_id, 'wait' => $wait,
                ]);
        } catch (ConnectionException) {
            throw new RuntimeException('Rust executor proof listener unavailable.');
        }
        if ($reply->status() === 204) {
            return null;
        }
        if ($reply->status() !== 200) {
            throw new RuntimeException('Rust executor proof transition failed.', $reply->status());
        }

        return ValidatedData::object(json_decode($reply->body(), true, flags: JSON_THROW_ON_ERROR));
    }
}
