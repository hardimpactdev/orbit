<?php

declare(strict_types=1);

namespace App\Console\Commands;

use App\Data\Processes\AddProcessData;
use App\Data\Processes\UpdateProcessData;
use App\Domain\DatabaseServers\DatabaseServerProcessOwnership;
use App\Domain\Engine\EngineTargetFence;
use App\Domain\GatewayReleases\GatewayReleaseHost;
use App\Domain\Instances\InstanceNodeServiceTargets;
use App\Domain\Operations\DirectOperation;
use App\Domain\Operations\OperationRunBudgets;
use App\Domain\Operations\OperationStore;
use App\Domain\Operations\OperationVersions;
use App\Domain\Processes\ContainerProcessChange;
use App\Domain\Processes\DesiredProcessState;
use App\Domain\Processes\ProcessOperationAdmission;
use App\Domain\Processes\ProcessRuntime;
use App\Domain\Processes\ProcessRuntimeManager;
use App\Domain\Processes\ProcessSpecification;
use App\Domain\Processes\ProcessTargetResolver;
use App\Domain\Processes\RustProcessLifecycle;
use App\Domain\Routes\CustomProxyProcessListener;
use App\Domain\Shared\LifecycleStatus;
use App\Domain\Shared\ResourceOperationException;
use App\Http\Requests\Processes\UpdateProcessRequest;
use App\Http\Responses\ApiErrorResponse;
use App\Infrastructure\Processes\SshProcessUserResolver;
use App\Models\Node;
use App\Models\Process;
use App\Support\ValidatedData;
use Illuminate\Console\Command;
use Illuminate\Foundation\Http\Middleware\ConvertEmptyStringsToNull;
use Illuminate\Foundation\Http\Middleware\TrimStrings;
use Illuminate\Http\Request;
use Illuminate\Routing\Redirector;
use Illuminate\Routing\Route;
use Illuminate\Validation\ValidationException;
use JsonException;

/** Private read-only target qualifier for public Rust Process update. */
final class EngineProcessUpdateTargetCommand extends Command
{
    protected $signature = 'orbit:engine-process-update-target';

    protected $hidden = true;

    public function handle(
        ProcessSpecification $specifications,
        ProcessTargetResolver $targets,
        ProcessRuntimeManager $runtime,
        ProcessOperationAdmission $admission,
        RustProcessLifecycle $lifecycle,
        SshProcessUserResolver $sshUsers,
        DatabaseServerProcessOwnership $databaseServers,
        CustomProxyProcessListener $listeners,
        ContainerProcessChange $containerChange,
        DirectOperation $direct,
    ): int {
        $raw = stream_get_contents(STDIN);
        if (! is_string($raw) || trim($raw) === '') {
            return self::INVALID;
        }

        $outcome = $this->evaluate(
            $raw,
            $specifications,
            $targets,
            $runtime,
            $admission,
            $lifecycle,
            $sshUsers,
            $databaseServers,
            $listeners,
            $containerChange,
            $direct,
        );
        if ($outcome === null) {
            return self::INVALID;
        }

        $this->line(json_encode($outcome, JSON_THROW_ON_ERROR | JSON_UNESCAPED_SLASHES));

        return self::SUCCESS;
    }

    /** @return array{status: int, body: mixed}|null */
    public function evaluate(
        string $raw,
        ProcessSpecification $specifications,
        ProcessTargetResolver $targets,
        ProcessRuntimeManager $runtime,
        ProcessOperationAdmission $admission,
        RustProcessLifecycle $lifecycle,
        SshProcessUserResolver $sshUsers,
        DatabaseServerProcessOwnership $databaseServers,
        CustomProxyProcessListener $listeners,
        ContainerProcessChange $containerChange,
        DirectOperation $direct,
    ): ?array {
        try {
            $envelope = ValidatedData::object(json_decode($raw, true, flags: JSON_THROW_ON_ERROR));
            $processId = ValidatedData::integer($envelope['process_id'] ?? null);
            $bodyRaw = ValidatedData::string($envelope['raw_body'] ?? '');
            $contentType = ValidatedData::nullableString($envelope['content_type'] ?? null) ?? 'application/json';
            $queryString = ValidatedData::nullableString($envelope['query_string'] ?? null) ?? '';
            $callerId = is_int($envelope['caller_node_id'] ?? null) ? $envelope['caller_node_id'] : null;
        } catch (JsonException|\UnexpectedValueException) {
            return null;
        }

        $path = "/api/v1/processes/{$processId}";
        $request = UpdateProcessRequest::create($path, 'PATCH', parameters: self::parseFormBody($contentType, $bodyRaw), server: [
            'CONTENT_TYPE' => $contentType,
            'HTTP_ACCEPT' => 'application/json',
        ], content: $bodyRaw);
        self::applyQueryString($request, $path, $queryString);
        $request->setContainer(app());
        $request->setRedirector(app(Redirector::class));
        self::normalizeInput($request);

        $process = Process::query()->find($processId);
        if (! $process instanceof Process) {
            $response = ApiErrorResponse::make($request, 'http.404', 'Resource not found.', [], 404);

            return ['status' => 404, 'body' => $response->getData()];
        }

        $route = new Route(['PATCH'], 'api/v1/processes/{process}', static fn (): null => null);
        $route->bind($request);
        $route->setParameter('process', $process);
        $request->setRouteResolver(static fn (): Route => $route);
        $caller = $callerId !== null ? Node::query()->find($callerId) : null;

        try {
            $request->validateResolved();
            $update = $request->updates();

            $result = $this->qualify(
                $process,
                $update,
                $caller,
                $specifications,
                $targets,
                $runtime,
                $admission,
                $lifecycle,
                $sshUsers,
                $databaseServers,
                $listeners,
                $containerChange,
                $direct,
            );

            return ['status' => 200, 'body' => $result];
        } catch (ValidationException $exception) {
            $response = ApiErrorResponse::make(
                $request,
                'validation.failed',
                'The request data is invalid.',
                $exception->errors(),
                422,
            );
        } catch (ResourceOperationException $exception) {
            $response = $exception->render($request);
        }

        return ['status' => $response->getStatusCode(), 'body' => $response->getData()];
    }

    /** @return array<int|string, mixed> */
    private static function parseFormBody(string $contentType, string $bodyRaw): array
    {
        $mediaType = strtolower(trim(explode(';', $contentType, 2)[0]));
        if ($mediaType !== 'application/x-www-form-urlencoded' || $bodyRaw === '') {
            return [];
        }

        $parameters = [];
        parse_str($bodyRaw, $parameters);

        return $parameters;
    }

    private static function applyQueryString(Request $request, string $path, string $queryString): void
    {
        $trimmed = ltrim($queryString, '?');
        if ($trimmed === '') {
            return;
        }

        $query = [];
        parse_str($trimmed, $query);
        $request->query->replace($query);
        $request->server->set('QUERY_STRING', $trimmed);
        $request->server->set('REQUEST_URI', $path.'?'.$trimmed);
    }

    private static function normalizeInput(Request $request): void
    {
        app(TrimStrings::class)->handle($request, static fn (Request $next): Request => $next);
        app(ConvertEmptyStringsToNull::class)->handle($request, static fn (Request $next): Request => $next);
    }

    /** @return array<string, mixed> */
    private function qualify(
        Process $fresh,
        UpdateProcessData $update,
        ?Node $caller,
        ProcessSpecification $specifications,
        ProcessTargetResolver $targets,
        ProcessRuntimeManager $runtime,
        ProcessOperationAdmission $admission,
        RustProcessLifecycle $lifecycle,
        SshProcessUserResolver $sshUsers,
        DatabaseServerProcessOwnership $databaseServers,
        CustomProxyProcessListener $listeners,
        ContainerProcessChange $containerChange,
        DirectOperation $direct,
    ): array {
        $commandUpdate = $fresh->status === LifecycleStatus::Active && $update->providedFields === ['command'];
        $databaseServers->assertUpdatable($fresh, $update);
        if (isset($fresh->runtime_config['preset'])) {
            throw new ResourceOperationException('process.option_invalid', 'Preset Processes cannot be updated.', 422);
        }
        $data = $update->forProcess($fresh);
        $target = $targets->forInstallation($fresh);
        if ($data->runtime !== ProcessRuntime::Systemd && GatewayReleaseHost::hasProcess($fresh) && GatewayReleaseHost::target($target->node) !== null) {
            throw new ResourceOperationException('process.target_unsupported', 'The serving Gateway runs its scheduler and Horizon as systemd units.', 409);
        }
        if ($data->user !== null && $data->runtime === ProcessRuntime::Systemd) {
            $home = $sshUsers->home($target->node, $data->user);
            $data = new AddProcessData(
                $data->targetType,
                $data->targetId,
                $data->name,
                $data->runtime,
                $data->command,
                $data->image,
                $data->workingDirectory ?? $home,
                $data->environment,
                $data->ports,
                $data->volumes,
                $data->restartPolicy,
                false,
                $data->keepAlive,
                user: $data->user,
                restartOnDeploy: $data->restartOnDeploy,
                requiredMountPaths: $data->requiredMountPaths,
            );
        }
        $specifications->assertOptions($data);
        $attributes = $specifications->attributes($data, $target);
        $update->assertPreservesOmittedFields($fresh, $attributes['runtime_config']);

        $candidate = clone $fresh;
        $candidate->fill($attributes);
        InstanceNodeServiceTargets::assertEndpointPreserved($fresh, $candidate);
        $listeners->assertPreservesRoutes($candidate);
        $retiredRuntime = $fresh->runtime !== $attributes['runtime'] ? $fresh->runtime : $fresh->retired_runtime;
        if ($candidate->desired_state === DesiredProcessState::Running) {
            $runtime->assertCanStart($candidate);
        }
        $candidate->retired_runtime = $retiredRuntime;

        ProcessOperationAdmission::assertNotUpgrading($fresh);
        EngineTargetFence::free(OperationStore::lockKey('process', $fresh->id));

        $input = $admission->inputFor($candidate, 'update', false, false, $caller);
        if (is_array($input['container'] ?? null) && isset($input['container']['instance_id']) && ! isset($input['container']['release'])) {
            $containerChange->assertAdmissible($candidate, 'update', null);
        }
        if ($candidate->runtime === ProcessRuntime::Systemd) {
            $input['activation_pending'] = $candidate->systemd_activation_pending || $candidate->systemd_activation_hash !== $input['content_hash'];
        }
        $nodeId = ValidatedData::integer($input['node_id']);

        $version = OperationVersions::admit('process.update');
        $definition = $direct->definition('process.update', $version);
        if ($definition === null) {
            throw new ResourceOperationException('operation.version_unavailable', 'This Gateway does not have the pinned Operation handler.', 503);
        }
        $steps = $lifecycle->steps('process.update', $candidate, $input, $commandUpdate);

        return [
            'node_id' => $nodeId,
            'owner_type' => $fresh->owner_type,
            'owner_id' => $fresh->owner_id,
            'name' => $fresh->name,
            'workflow' => $definition['workflow'],
            'budget_seconds' => OperationRunBudgets::historySeconds('process.update'),
            'update_attributes' => [
                'runtime' => $candidate->runtime->value,
                'working_directory' => $candidate->working_directory,
                'runtime_config' => $candidate->runtime_config,
                'restart_policy' => $candidate->restart_policy,
                'keep_alive' => (bool) $candidate->keep_alive,
                'restart_on_deploy' => (bool) $candidate->restart_on_deploy,
                'retired_runtime' => $retiredRuntime?->value,
            ],
            'operation_input' => $input,
            'steps' => $steps === [] ? null : array_map(
                static fn (string $name, array $spec): array => ['name' => $name, 'spec' => $spec],
                array_keys($steps),
                array_values($steps),
            ),
        ];
    }
}
