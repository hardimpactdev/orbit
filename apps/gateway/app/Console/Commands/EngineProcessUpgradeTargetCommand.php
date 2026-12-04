<?php

declare(strict_types=1);

namespace App\Console\Commands;

use App\Domain\Operations\DirectOperation;
use App\Domain\Operations\OperationRunBudgets;
use App\Domain\Operations\OperationVersions;
use App\Domain\Processes\Artifacts\GithubReleases;
use App\Domain\Processes\Artifacts\ProcessArtifactFolder;
use App\Domain\Processes\DesiredProcessState;
use App\Domain\Processes\ProcessOperationAdmission;
use App\Domain\Processes\ProcessRuntime;
use App\Domain\Processes\ProcessRuntimeManager;
use App\Domain\Processes\RustProcessUpgrade;
use App\Domain\Shared\ResourceOperationException;
use App\Http\Responses\ApiErrorResponse;
use App\Models\Node;
use App\Models\Process;
use App\Models\ProcessArtifact;
use App\Support\ValidatedData;
use Illuminate\Console\Command;
use Illuminate\Http\Request;
use Illuminate\Support\Arr;
use JsonException;

/** Private read-only target qualifier for public Rust Process upgrade. */
final class EngineProcessUpgradeTargetCommand extends Command
{
    protected $signature = 'orbit:engine-process-upgrade-target';

    protected $hidden = true;

    public function handle(
        GithubReleases $releases,
        ProcessRuntimeManager $runtime,
        ProcessOperationAdmission $admission,
        RustProcessUpgrade $rustUpgrade,
        DirectOperation $direct,
    ): int {
        $raw = stream_get_contents(STDIN);
        if (! is_string($raw) || trim($raw) === '') {
            return self::INVALID;
        }
        try {
            $envelope = ValidatedData::object(json_decode($raw, true, flags: JSON_THROW_ON_ERROR));
            $processId = ValidatedData::integer($envelope['process_id'] ?? null);
            $requested = ValidatedData::string($envelope['version'] ?? null);
            $callerId = is_int($envelope['caller_node_id'] ?? null) ? $envelope['caller_node_id'] : null;
        } catch (JsonException|\UnexpectedValueException) {
            return self::INVALID;
        }

        $request = Request::create("/api/v1/processes/{$processId}/upgrade", 'POST', server: [
            'HTTP_ACCEPT' => 'application/json',
        ]);
        $process = Process::query()->with('artifact')->find($processId);
        if (! $process instanceof Process) {
            $response = ApiErrorResponse::make($request, 'http.404', 'Resource not found.', [], 404);
            $this->line(json_encode(['status' => 404, 'body' => $response->getData()], JSON_THROW_ON_ERROR | JSON_UNESCAPED_SLASHES));

            return self::SUCCESS;
        }
        $caller = $callerId !== null ? Node::query()->find($callerId) : null;

        try {
            $result = $this->qualify($process, $requested, $caller, $releases, $runtime, $admission, $rustUpgrade, $direct);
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
        string $requested,
        ?Node $caller,
        GithubReleases $releases,
        ProcessRuntimeManager $runtime,
        ProcessOperationAdmission $admission,
        RustProcessUpgrade $rustUpgrade,
        DirectOperation $direct,
    ): array {
        $artifact = $process->artifact;
        if ($process->runtime !== ProcessRuntime::Systemd || ! $artifact instanceof ProcessArtifact) {
            throw new ResourceOperationException('process.artifact_missing', "Process [{$process->name}] has no release artifact. Record one with process:artifact:set.", 409);
        }
        $version = GithubReleases::normalize($requested)
            ?? throw new ResourceOperationException('process.version_unknown', "[{$requested}] is not a release version.", 422, details: ['repository' => $artifact->repository, 'version' => $requested]);
        if ($process->desired_state !== DesiredProcessState::Running) {
            throw new ResourceOperationException('process.not_running', "Process [{$process->name}] is not running. Start it before you upgrade it.", 409);
        }
        $folder = ProcessArtifactFolder::fromProcess($process, $artifact->binary);
        $expectedArtifact = [
            'id' => $artifact->id,
            'repository' => $artifact->repository,
            'asset' => $artifact->asset,
            'binary' => $artifact->binary,
            'checksums' => $artifact->checksums,
            'version_args' => $artifact->version_args,
            'version' => $artifact->version,
        ];

        $versionDef = OperationVersions::admit('process.upgrade');
        $definition = $direct->definition('process.upgrade', $versionDef);
        if ($definition === null) {
            throw new ResourceOperationException('operation.version_unavailable', 'This Gateway does not have the pinned Operation handler.', 503);
        }

        $placement = $this->placement($process, $caller, $admission);
        $nodeId = ValidatedData::integer($placement['node_id']);

        if ($artifact->version === $version) {
            $input = [...$placement, 'folder' => $folder, 'binary' => $artifact->binary, 'version' => $version];

            return [
                'mode' => 'unchanged',
                'node_id' => $nodeId,
                'owner_type' => $process->owner_type,
                'owner_id' => $process->owner_id,
                'name' => $process->name,
                'workflow' => $definition['workflow'],
                'budget_seconds' => OperationRunBudgets::historySeconds('process.upgrade'),
                'expected_command' => $process->runtime_config['command'] ?? null,
                'expected_artifact' => $expectedArtifact,
                'operation_input' => $input,
                'result' => ['before' => $version, 'after' => $version, 'outcome' => 'unchanged', 'pruned' => []],
                'steps' => null,
            ];
        }

        $runtime->assertCanStart($process);
        $release = $releases->resolve($artifact, $version);
        $input = [
            ...$placement,
            'artifact_id' => $artifact->id,
            'repository' => $artifact->repository,
            'asset_pattern' => $artifact->asset,
            'recorded_version' => $artifact->version,
            'folder' => $folder,
            'binary' => $artifact->binary,
            'version' => $release->version,
            'asset' => $release->asset,
            'url' => $release->url,
            'sha256' => $release->sha256,
            'version_args' => $artifact->version_args ?? [],
            'previous_version' => $artifact->previous_version,
        ];

        $candidate = $rustUpgrade->select($process, $input);
        if ($candidate !== null) {
            $input = [...$input, 'rust_before' => $candidate['before'], 'rust_prune' => $candidate['prune']];
        }
        $steps = $candidate !== null ? $candidate['steps'] : [];

        return [
            'mode' => $candidate !== null ? 'receipt_plan' : 'swamp',
            'node_id' => $nodeId,
            'owner_type' => $process->owner_type,
            'owner_id' => $process->owner_id,
            'name' => $process->name,
            'workflow' => $definition['workflow'],
            'budget_seconds' => OperationRunBudgets::historySeconds('process.upgrade'),
            'expected_command' => $process->runtime_config['command'] ?? null,
            'expected_artifact' => $expectedArtifact,
            'operation_input' => $input,
            'result' => null,
            'steps' => $steps === [] ? null : array_map(
                static fn (string $name, array $spec): array => ['name' => $name, 'spec' => $spec],
                array_keys($steps),
                array_values($steps),
            ),
        ];
    }

    /** @return array<string, mixed> */
    private function placement(Process $process, ?Node $caller, ProcessOperationAdmission $admission): array
    {
        $input = $admission->inputFor($process, 'restart', caller: $caller);
        if (isset($input['container'])) {
            throw new ResourceOperationException('process.target_unsupported', "Process [{$process->name}] runs in a container; process:upgrade upgrades a host systemd Process.", 409);
        }

        return Arr::only($input, ['process_id', 'node_id', 'name', 'runtime', 'caller_node_id']);
    }
}
