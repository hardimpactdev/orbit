<?php

declare(strict_types=1);

namespace App\Console\Commands;

use App\Domain\Engine\EngineTargetFence;
use App\Domain\Operations\DirectOperation;
use App\Domain\Operations\OperationRunBudgets;
use App\Domain\Operations\OperationStore;
use App\Domain\Operations\OperationVersions;
use App\Domain\Processes\ContainerProcessChange;
use App\Domain\Processes\ProcessOperationAdmission;
use App\Domain\Processes\RustProcessLifecycle;
use App\Domain\Shared\ResourceOperationException;
use App\Http\Responses\ApiErrorResponse;
use App\Models\Node;
use App\Models\Process;
use App\Models\RouteCustomProxy;
use App\Support\ValidatedData;
use Illuminate\Console\Command;
use Illuminate\Http\Request;
use JsonException;

/** Private read-only target qualifier for public Rust Process destroy. */
final class EngineProcessDestroyTargetCommand extends Command
{
    protected $signature = 'orbit:engine-process-destroy-target';

    protected $hidden = true;

    public function handle(
        ProcessOperationAdmission $admission,
        RustProcessLifecycle $lifecycle,
        ContainerProcessChange $containerChange,
        DirectOperation $direct,
    ): int {
        $raw = stream_get_contents(STDIN);
        if (! is_string($raw) || trim($raw) === '') {
            return self::INVALID;
        }
        try {
            $envelope = ValidatedData::object(json_decode($raw, true, flags: JSON_THROW_ON_ERROR));
            $processId = ValidatedData::integer($envelope['process_id'] ?? null);
            $namedInstanceId = is_int($envelope['named_instance_id'] ?? null) ? $envelope['named_instance_id'] : null;
            $callerId = is_int($envelope['caller_node_id'] ?? null) ? $envelope['caller_node_id'] : null;
        } catch (JsonException|\UnexpectedValueException) {
            return self::INVALID;
        }

        $request = Request::create("/api/v1/processes/{$processId}", 'DELETE', server: [
            'HTTP_ACCEPT' => 'application/json',
        ]);
        $process = Process::query()->find($processId);
        if (! $process instanceof Process) {
            $response = ApiErrorResponse::make($request, 'http.404', 'Resource not found.', [], 404);
            $this->line(json_encode(['status' => 404, 'body' => $response->getData()], JSON_THROW_ON_ERROR | JSON_UNESCAPED_SLASHES));

            return self::SUCCESS;
        }
        $caller = $callerId !== null ? Node::query()->find($callerId) : null;

        try {
            $result = $this->qualify($process, $namedInstanceId, $caller, $admission, $lifecycle, $containerChange, $direct);
            $this->line(json_encode(['status' => 200, 'body' => $result], JSON_THROW_ON_ERROR | JSON_UNESCAPED_SLASHES));

            return self::SUCCESS;
        } catch (ResourceOperationException $exception) {
            $response = $exception->render($request);
            $this->line(json_encode(['status' => $response->getStatusCode(), 'body' => $response->getData()], JSON_THROW_ON_ERROR | JSON_UNESCAPED_SLASHES));

            return self::SUCCESS;
        }
    }

    /** @return array<string, mixed> */
    private function qualify(
        Process $process,
        ?int $namedInstanceId,
        ?Node $caller,
        ProcessOperationAdmission $admission,
        RustProcessLifecycle $lifecycle,
        ContainerProcessChange $containerChange,
        DirectOperation $direct,
    ): array {
        if (RouteCustomProxy::query()->where('process_id', $process->id)->exists()) {
            throw new ResourceOperationException(
                errorCode: 'process.has_routes',
                message: "Process [{$process->name}] is still targeted by a custom proxy Route.",
                status: 409,
            );
        }

        ProcessOperationAdmission::assertNotUpgrading($process);
        EngineTargetFence::free(OperationStore::lockKey('process', $process->id));

        $input = $admission->inputFor($process, 'destroy', false, false, $caller);
        if (is_array($input['container'] ?? null) && isset($input['container']['instance_id']) && ! isset($input['container']['release'])) {
            $containerChange->assertAdmissible($process, 'destroy', $namedInstanceId);
        }
        $nodeId = ValidatedData::integer($input['node_id']);

        $version = OperationVersions::admit('process.destroy');
        $definition = $direct->definition('process.destroy', $version);
        if ($definition === null) {
            throw new ResourceOperationException('operation.version_unavailable', 'This Gateway does not have the pinned Operation handler.', 503);
        }

        $steps = $lifecycle->steps('process.destroy', $process, $input, false);

        return [
            'node_id' => $nodeId,
            'owner_type' => $process->owner_type,
            'owner_id' => $process->owner_id,
            'name' => $process->name,
            'workflow' => $definition['workflow'],
            'budget_seconds' => OperationRunBudgets::historySeconds('process.destroy'),
            'operation_input' => $input,
            'steps' => $steps === [] ? null : array_map(
                static fn (string $name, array $spec): array => ['name' => $name, 'spec' => $spec],
                array_keys($steps),
                array_values($steps),
            ),
        ];
    }
}
