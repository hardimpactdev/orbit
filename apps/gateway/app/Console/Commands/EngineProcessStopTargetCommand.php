<?php

declare(strict_types=1);

namespace App\Console\Commands;

use App\Domain\Engine\EngineKinds;
use App\Domain\Engine\EngineTargetFence;
use App\Domain\Operations\DirectOperation;
use App\Domain\Operations\OperationStore;
use App\Domain\Operations\OperationVersions;
use App\Domain\Processes\ProcessOperationAdmission;
use App\Domain\Processes\ProcessTargetResolver;
use App\Domain\Shared\LifecycleStatus;
use App\Domain\Shared\ResourceOperationException;
use App\Http\Responses\ApiErrorResponse;
use App\Infrastructure\Engine\RustEngineWorker;
use App\Models\Node;
use App\Models\Operation;
use App\Models\Process;
use App\Support\ValidatedData;
use Illuminate\Console\Command;
use Illuminate\Http\Request;
use JsonException;

/** Private read-only target qualifier for public Rust Process stop. */
final class EngineProcessStopTargetCommand extends Command
{
    protected $signature = 'orbit:engine-process-stop-target';

    protected $hidden = true;

    public function handle(
        ProcessTargetResolver $targets,
        ProcessOperationAdmission $admission,
        DirectOperation $direct,
        RustEngineWorker $worker,
        EngineKinds $engineKinds,
    ): int {
        $raw = stream_get_contents(STDIN);
        if (! is_string($raw) || trim($raw) === '') {
            return self::INVALID;
        }
        try {
            $envelope = ValidatedData::object(json_decode($raw, true, flags: JSON_THROW_ON_ERROR));
            $processId = ValidatedData::integer($envelope['process_id'] ?? null);
            $callerId = is_int($envelope['caller_node_id'] ?? null) ? $envelope['caller_node_id'] : null;
        } catch (JsonException|\UnexpectedValueException) {
            return self::INVALID;
        }

        $request = Request::create("/api/v1/processes/{$processId}/stop", 'POST', server: [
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
            $result = $this->qualify($process, $caller, $targets, $admission, $direct, $worker, $engineKinds);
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
        ?Node $caller,
        ProcessTargetResolver $targets,
        ProcessOperationAdmission $admission,
        DirectOperation $direct,
        RustEngineWorker $worker,
        EngineKinds $engineKinds,
    ): array {
        ProcessOperationAdmission::assertNotUpgrading($process);
        EngineTargetFence::free(OperationStore::lockKey('process', $process->id));
        if ($process->status === LifecycleStatus::Removing && $targets->forInspection($process)->container !== null) {
            throw new ResourceOperationException(
                'process.removing',
                "Process [{$process->name}] is being removed: the Project removed its definition.",
                409,
            );
        }

        $input = $admission->inputFor($process, 'stop', false, false, $caller);
        $nodeId = ValidatedData::integer($input['node_id']);

        $version = OperationVersions::admit('process.stop');
        $definition = $direct->definition('process.stop', $version);
        if ($definition === null) {
            throw new ResourceOperationException('operation.version_unavailable', 'This Gateway does not have the pinned Operation handler.', 503);
        }

        $hostControl = false;
        if (config()->boolean('orbit.rust_host_control')
            && ! isset($input['production_control'])
            && ! isset($input['container'])
            && ($input['variant'] ?? null) === 'systemd'
            && ($input['on_demand'] ?? null) === false
            && $process->owner_type === Node::class
            && $process->owner_id === $nodeId
            && $process->source_definition_id === null
            && ! $process->isDevServerPreset()) {
            $node = Node::query()->find($nodeId);
            if ($node instanceof Node
                && $node->status === LifecycleStatus::Active
                && $node->platform === 'linux'
                && $node->placementEnvironment() === 'development'
                && $worker->supportsLocalPlan('process.systemd-control')) {
                $probe = new Operation([
                    'kind' => 'process.stop',
                    'target_type' => 'process',
                    'target_id' => $process->id,
                    'node_id' => $nodeId,
                    'input' => $input,
                ]);
                if ($engineKinds->routes($probe)) {
                    $hostControl = true;
                }
            }
        }

        return [
            'mode' => $hostControl ? 'host_control' : 'swamp',
            'node_id' => $nodeId,
            'owner_type' => $process->owner_type,
            'owner_id' => $process->owner_id,
            'name' => $process->name,
            'workflow' => $definition['workflow'],
            'operation_input' => $input,
        ];
    }
}
