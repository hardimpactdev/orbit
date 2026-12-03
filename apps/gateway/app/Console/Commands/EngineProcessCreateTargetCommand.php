<?php

declare(strict_types=1);

namespace App\Console\Commands;

use App\Actions\Processes\RecordProcessIntentAction;
use App\Data\Processes\AddProcessData;
use App\Domain\Engine\EngineTargetFence;
use App\Domain\Instances\Deployment\ProductionContainerUnits;
use App\Domain\Nodes\ManagedUserAccount;
use App\Domain\Operations\DirectOperation;
use App\Domain\Operations\OperationRunBudgets;
use App\Domain\Operations\OperationStore;
use App\Domain\Operations\OperationVersions;
use App\Domain\Processes\ContainerProcessChange;
use App\Domain\Processes\ProcessOperationAdmission;
use App\Domain\Processes\ProcessRuntime;
use App\Domain\Processes\ProcessRuntimeManager;
use App\Domain\Processes\ProcessSpecification;
use App\Domain\Processes\ProcessTarget;
use App\Domain\Processes\ProcessTargetResolver;
use App\Domain\Processes\ProcessTargetType;
use App\Domain\Processes\RustProcessLifecycle;
use App\Domain\Shared\LifecycleStatus;
use App\Domain\Shared\ResourceOperationException;
use App\Http\Requests\Processes\StoreProcessRequest;
use App\Http\Responses\ApiErrorResponse;
use App\Infrastructure\Engine\RustReceiptPlan;
use App\Infrastructure\Processes\SshProcessUserResolver;
use App\Infrastructure\Processes\SystemdProcessRenderer;
use App\Models\Instance;
use App\Models\Node;
use App\Models\Process;
use App\Support\ValidatedData;
use Illuminate\Console\Command;
use Illuminate\Foundation\Http\Middleware\ConvertEmptyStringsToNull;
use Illuminate\Foundation\Http\Middleware\TrimStrings;
use Illuminate\Http\Request;
use Illuminate\Support\Facades\Validator;
use Illuminate\Validation\ValidationException;
use JsonException;

/** Private read-only target qualifier for public Rust Process creation. */
final class EngineProcessCreateTargetCommand extends Command
{
    protected $signature = 'orbit:engine-process-create-target';

    protected $hidden = true;

    public function handle(
        ProcessSpecification $specifications,
        ProcessTargetResolver $targets,
        ProcessRuntimeManager $runtime,
        RecordProcessIntentAction $records,
        ProcessOperationAdmission $admission,
        RustProcessLifecycle $lifecycle,
        RustReceiptPlan $receipts,
        SystemdProcessRenderer $systemd,
        SshProcessUserResolver $sshUsers,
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
            $records,
            $admission,
            $lifecycle,
            $receipts,
            $systemd,
            $sshUsers,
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
        RecordProcessIntentAction $records,
        ProcessOperationAdmission $admission,
        RustProcessLifecycle $lifecycle,
        RustReceiptPlan $receipts,
        SystemdProcessRenderer $systemd,
        SshProcessUserResolver $sshUsers,
        ContainerProcessChange $containerChange,
        DirectOperation $direct,
    ): ?array {
        try {
            $envelope = ValidatedData::object(json_decode($raw, true, flags: JSON_THROW_ON_ERROR));
            $bodyRaw = ValidatedData::string($envelope['raw_body'] ?? '');
            $contentType = ValidatedData::nullableString($envelope['content_type'] ?? null) ?? 'application/json';
            $queryString = ValidatedData::nullableString($envelope['query_string'] ?? null) ?? '';
            $callerId = is_int($envelope['caller_node_id'] ?? null) ? $envelope['caller_node_id'] : null;
            $resolvedTargetId = is_int($envelope['resolved_target_id'] ?? null) ? $envelope['resolved_target_id'] : null;
        } catch (JsonException|\UnexpectedValueException) {
            return null;
        }

        $request = StoreProcessRequest::create('/api/v1/processes', 'POST', parameters: self::parseFormBody($contentType, $bodyRaw), server: [
            'CONTENT_TYPE' => $contentType,
            'HTTP_ACCEPT' => 'application/json',
        ], content: $bodyRaw);
        self::applyQueryString($request, '/api/v1/processes', $queryString);
        $request->setContainer(app());
        self::normalizeInput($request);
        if ($resolvedTargetId !== null) {
            $request->merge(['target_id' => $resolvedTargetId]);
        }
        $caller = $callerId !== null ? Node::query()->find($callerId) : null;

        try {
            $validator = Validator::make($request->validationData(), $request->rules());
            foreach ($request->after() as $callback) {
                $validator->after($callback);
            }
            if ($validator->fails()) {
                throw new ValidationException($validator);
            }
            $request->setValidator($validator);
            $data = $request->payload();

            $result = $this->qualify(
                $data,
                $caller,
                $specifications,
                $targets,
                $runtime,
                $records,
                $admission,
                $lifecycle,
                $receipts,
                $systemd,
                $sshUsers,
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
        AddProcessData $data,
        ?Node $caller,
        ProcessSpecification $specifications,
        ProcessTargetResolver $targets,
        ProcessRuntimeManager $runtime,
        RecordProcessIntentAction $records,
        ProcessOperationAdmission $admission,
        RustProcessLifecycle $lifecycle,
        RustReceiptPlan $receipts,
        SystemdProcessRenderer $systemd,
        SshProcessUserResolver $sshUsers,
        ContainerProcessChange $containerChange,
        DirectOperation $direct,
    ): array {
        $specifications->assertOptions($data);
        $targets->resolve($data->targetType, $data->targetId);

        $target = match ($data->targetType) {
            ProcessTargetType::Instance => $targets->forAdmission(
                Instance::query()->with('node')->findOrFail($data->targetId),
            ),
            ProcessTargetType::Node => $targets->forNodeAdmission(
                Node::query()->findOrFail($data->targetId),
            ),
        };
        if ($data->user !== null) {
            $target = new ProcessTarget(
                node: $target->node,
                user: $data->user,
                checkoutPath: $sshUsers->home($target->node, $data->user),
            );
        }
        $prepared = $records->prepare($data, $target);
        $process = $prepared['process'];
        $created = $prepared['created'];
        $runtime->assertCanStart($process);

        if (! $created) {
            ProcessOperationAdmission::assertNotUpgrading($process);
            EngineTargetFence::free(OperationStore::lockKey('process', $process->id));
        }

        $maxId = $created ? Process::query()->max('id') : null;
        $probeId = $created ? (is_numeric($maxId) ? (int) $maxId : 0) + 1_000_000 : $process->id;
        $probe = $created ? clone $process : $process;
        if ($created) {
            $probe->id = $probeId;
        }

        $input = $admission->inputFor($probe, 'create', $created, false, $caller);
        if (is_array($input['container'] ?? null) && isset($input['container']['instance_id']) && ! isset($input['container']['release'])) {
            $containerChange->assertAdmissible($probe, 'create', null);
        }
        if ($probe->runtime === ProcessRuntime::Systemd) {
            $input['activation_pending'] = $probe->systemd_activation_pending || $probe->systemd_activation_hash !== $input['content_hash'];
        }
        $nodeId = ValidatedData::integer($input['node_id']);

        $version = OperationVersions::admit('process.create');
        $definition = $direct->definition('process.create', $version);
        if ($definition === null) {
            throw new ResourceOperationException('operation.version_unavailable', 'This Gateway does not have the pinned Operation handler.', 503);
        }

        $unitTemplate = null;
        $rustLifecycle = false;
        $steps = [];

        if (! $created) {
            $steps = $lifecycle->steps('process.create', $process, $input, false);
        } else {
            if ($probe->runtime === ProcessRuntime::Systemd) {
                $installTarget = $targets->forInstallation($probe);
                $placed = isset($installTarget->container['release']) && $installTarget->instance !== null
                    ? ProductionContainerUnits::placed($probe, $installTarget->instance)
                    : $probe;
                $account = ! $placed->isVpDev() && $installTarget->certificateScope !== null
                    ? new ManagedUserAccount($installTarget->user, '__orbit_process_account_group__', ProcessOperationAdmission::AccountHomeToken)
                    : null;
                $rendered = $systemd->render($placed, $installTarget, $account);
                $envFull = $systemd->environmentContent($placed, $installTarget);
                $prefix = "# Orbit Process {$probeId}\n";
                $managedEnvBody = $envFull !== $prefix && str_starts_with($envFull, $prefix)
                    ? substr($envFull, strlen($prefix))
                    : null;
                $unitTemplate = $this->splitUnitTemplate($rendered, $managedEnvBody, $placed, $installTarget, $systemd, $probeId);

                // Check RustProcessLifecycle eligibility for a brand-new Node systemd stopped Process.
                $node = Node::query()->findOrFail($nodeId);
                if (in_array('process.create', config()->array('orbit.rust_receipt_plans'), true)
                    && $probe->owner_type === Node::class
                    && $probe->owner_id === $nodeId
                    && $probe->source_definition_id === null
                    && ! isset($probe->runtime_config['preset'])
                    && $input['runtime'] === 'systemd'
                    && $input['variant'] === 'systemd'
                    && $input['on_demand'] === false
                    && $input['preserve_record'] === false
                    && ! isset($input['container'])
                    && ! isset($input['retired_runtime'])
                    && $input['desired'] === 'stopped'
                    && $input['activation_pending'] === true
                    && $managedEnvBody === null
                    && $node->platform === 'linux'
                    && $node->status === LifecycleStatus::Active
                    && $node->placementEnvironment() === 'development'
                    && $receipts->available(
                        'process.create',
                        $node->id,
                        ['file.ensure', 'file.read', 'systemd.manager.ensure', 'systemd.unit.ensure', 'systemd.unit.read'],
                        ['systemd.unit.strict_parity', 'systemd.manager.ensure_files', 'systemd.manager.ensure_force', 'file.ensure.path_guard'],
                    )) {
                    $rustLifecycle = true;
                }
            }
        }

        return [
            'created' => $created,
            'existing_id' => $created ? null : $process->id,
            'node_id' => $nodeId,
            'workflow' => $definition['workflow'],
            'budget_seconds' => OperationRunBudgets::historySeconds('process.create'),
            'process_attributes' => [
                'owner_type' => $process->owner_type,
                'owner_id' => $process->owner_id,
                'name' => $process->name,
                'runtime' => $process->runtime->value,
                'working_directory' => $process->working_directory,
                'runtime_config' => $process->runtime_config,
                'restart_policy' => $process->restart_policy,
                'desired_state' => $process->desired_state->value,
                'keep_alive' => (bool) $process->keep_alive,
                'restart_on_deploy' => (bool) $process->restart_on_deploy,
            ],
            'operation_input' => $input,
            'unit_template' => $unitTemplate,
            'rust_lifecycle' => $rustLifecycle,
            'steps' => $steps === [] ? null : array_map(
                static fn (string $name, array $spec): array => ['name' => $name, 'spec' => $spec],
                array_keys($steps),
                array_values($steps),
            ),
        ];
    }

    /** @return array{before_id: string, between: string, after_env: ?string, managed_env_body: ?string} */
    private function splitUnitTemplate(
        string $rendered,
        ?string $managedEnvBody,
        Process $probe,
        ProcessTarget $target,
        SystemdProcessRenderer $systemd,
        int $probeId,
    ): array {
        $idMarker = "X-Orbit-Process-ID={$probeId}";
        $idPos = strpos($rendered, $idMarker);
        if ($idPos === false) {
            throw new ResourceOperationException('process.target_unavailable', 'Could not locate Process ID marker in unit template.', 503);
        }
        $beforeId = substr($rendered, 0, $idPos);
        $afterId = substr($rendered, $idPos + strlen($idMarker));
        if ($managedEnvBody === null) {
            return [
                'before_id' => $beforeId,
                'between' => $afterId,
                'after_env' => null,
                'managed_env_body' => null,
            ];
        }
        $envLine = 'EnvironmentFile='.$systemd->environmentPath($probe, $target);
        $envPos = strpos($afterId, $envLine);
        if ($envPos === false) {
            throw new ResourceOperationException('process.target_unavailable', 'Could not locate EnvironmentFile marker in unit template.', 503);
        }

        return [
            'before_id' => $beforeId,
            'between' => substr($afterId, 0, $envPos),
            'after_env' => substr($afterId, $envPos + strlen($envLine)),
            'managed_env_body' => $managedEnvBody,
        ];
    }
}
