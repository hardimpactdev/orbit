<?php

declare(strict_types=1);

namespace App\Domain\Instances\Deployment;

use App\Domain\Engine\EngineRun;
use App\Domain\Instances\ContainerProcesses;
use App\Domain\Instances\InstanceRuntimePowerState;
use App\Domain\Instances\InstanceSeedFact;
use App\Domain\Instances\NestedFleetClubKey;
use App\Domain\Instances\Power\ExecutorPowerIntent;
use App\Domain\Instances\VpEnvironment\InstanceVpEnvironmentMaterial;
use App\Domain\Logs\LogRedactor;
use App\Domain\Operations\DirectOperation;
use App\Domain\Operations\DirectOperationProjection;
use App\Domain\Operations\DirectOperationReceiptProjection;
use App\Domain\Operations\DirectOperationStartRefusal;
use App\Domain\Operations\DirectOperationTimeout;
use App\Domain\Operations\DirectOperationWorkflowChoice;
use App\Domain\Operations\DirectOperationWorkflowInput;
use App\Domain\Operations\NativeOperationProjection;
use App\Domain\Schedules\ContainerSchedulePower;
use App\Domain\Tools\VpEnvironment;
use App\Infrastructure\Engine\RustReceiptPlan;
use App\Infrastructure\Swamp\SwampLockTimeout;
use App\Jobs\Instances\RefreshDefaultAgentInstructions;
use App\Models\Instance;
use App\Models\InstanceDeployment;
use App\Models\Operation;
use App\Support\ValidatedData;
use Illuminate\Support\Facades\DB;

/** Records bounded native facts. All sequencing, runtime checks and effects belong to Swamp. */
final readonly class InstanceDeployProjection implements DirectOperationProjection, DirectOperationReceiptProjection, DirectOperationStartRefusal, DirectOperationTimeout, DirectOperationWorkflowChoice, DirectOperationWorkflowInput, NativeOperationProjection
{
    public const string LockTimeoutCode = 'instance.deploy_lock_timeout';

    public function __construct(
        private DirectOperation $direct,
        private InstanceDeploymentDirectInput $intent,
        private InstanceDeploymentRecorder $history,
        private InstanceRuntimeDefinitions $members,
        private InstanceVpEnvironmentMaterial $vp,
    ) {}

    /** Both variants run natively; no step calls the Gateway back. */
    public function native(Operation $operation): bool
    {
        return true;
    }

    public function workflowInput(Operation $operation): array
    {
        if (isset($operation->input['production_release'])) {
            return app(ProductionContainerRelease::class)->workflowInput($operation);
        }
        if ($this->development($operation)) {
            $input = app(DevelopmentDeployInput::class)->workflowInput($operation);

            return ['intent' => [...ProductionDeployInput::placeholder(), ...$input['intent']], 'execution_secrets' => $input['execution_secrets']];
        }

        $input = app(ProductionDeployInput::class)->workflowInput($operation);

        // The container steps read `intent.container` even when they are skipped.
        return [...$input, 'intent' => ['container' => null, ...$input['intent']]];
    }

    public function workflow(Operation $operation): string
    {
        return isset($operation->input['production_release']) ? ProductionContainerRelease::Workflow : 'operation-instance-deploy-direct';
    }

    public function input(Operation $operation): array
    {
        if (isset($operation->input['production_release'])) {
            return ['intent' => $operation->input['production_release']];
        }

        return $this->intent->admitted($operation);
    }

    public function apply(Operation $operation, array $data): Operation
    {
        return $this->project($operation, $data);
    }

    public function applyReceipt(Operation $operation): void
    {
        if (isset($operation->state['container_schedule_rearm'])) {
            $this->applyScheduleRearmReceipt($operation);

            return;
        }

        $deployment = ValidatedData::object($operation->input['deployment'] ?? []);
        if ($operation->kind !== 'instance.deploy' || ! RustReceiptPlan::owns($operation)
            || ($deployment['variant'] ?? null) !== 'development') {
            throw new \RuntimeException('engine.receipt_outcome_invalid');
        }
        $engine = ValidatedData::object($operation->state['engine'] ?? []);
        $outcome = ValidatedData::object($engine['receipt_outcome'] ?? []);
        $status = ValidatedData::string($outcome['status'] ?? '');
        $result = ValidatedData::object($engine['receipt_result'] ?? []);
        $commit = $result['commit'] ?? null;
        if (! in_array($status, ['succeeded', 'failed', 'cancelled'], true)
            || ($status === 'succeeded' && (! is_string($commit) || preg_match('/\A[a-f0-9]{40}\z/D', $commit) !== 1))) {
            throw new \RuntimeException('engine.receipt_outcome_invalid');
        }
        $code = match (true) {
            ($outcome['timed_out'] ?? null) === true => 'operation.timed_out',
            $status === 'failed' => ValidatedData::nullableString($outcome['error_code'] ?? null) ?? 'deployment.source_failed',
            default => null,
        };
        $failed = match ($code) {
            'instance.lifecycle_busy' => 'Check the checkout lock',
            'deployment.checkout_dirty' => 'Check tracked changes',
            'deployment.branch_diverged' => 'Check the local branch',
            'deployment.branch_changed' => 'Check the checkout',
            'deployment.step_failed' => 'Run the deploy steps',
            'deployment.source_failed' => 'Check out the commit',
            default => null,
        };
        $this->project($operation, [
            ...(new EngineRun($operation->id, [], ValidatedData::integer($engine['started_ms']),
                ValidatedData::integer($engine['finished_ms'])))->times(),
            'status' => $status, 'error_code' => $code,
            ...($failed === null ? [] : ['failure' => ['failed_step' => $failed, 'stderr_recorded' => false]]),
            'result' => ['commit' => $status === 'succeeded' ? $commit : null, 'failed_step' => $failed],
        ], fromReceipt: true);
    }

    /** @param array<string,mixed> $data */
    private function project(Operation $operation, array $data, bool $fromReceipt = false): Operation
    {
        if (isset($operation->input['production_release'])) {
            return app(ProductionContainerRelease::class)->apply($operation, $data);
        }

        return DB::transaction(function () use ($operation, $data, $fromReceipt): Operation {
            $locked = Operation::query()->lockForUpdate()->findOrFail($operation->id);
            if (isset($locked->state['container_schedule_rearm'])) {
                app(ContainerSchedulePower::class)->assertNativeRun($locked, ValidatedData::string($data['run_id']));

                return $locked;
            }
            $this->direct->assertRun($locked, ValidatedData::string($data['run_id']));
            $instance = Instance::query()->with(['node', 'project'])->findOrFail($locked->target_id);
            $terminal = $locked->status->terminal();
            $status = ValidatedData::string($data['status']);
            $payload = ValidatedData::object($data['result'] ?? []);
            if ($status !== 'running' && ! $fromReceipt) {
                $native = $data;
                $variant = ValidatedData::string(ValidatedData::object($locked->input['deployment'])['variant']);
                $admittedSteps = ValidatedData::object($locked->input['deployment'])['steps'] ?? [];
                [$data, $payload] = match (true) {
                    $variant === 'container' => ContainerDeployOutcome::from($data, $this->secrets($instance), is_array($admittedSteps) ? $admittedSteps : []),
                    $this->development($locked) => DevelopmentDeployOutcome::from($data),
                    default => ProductionDeployOutcome::from($data, $locked),
                };
                // A container default's step that waited 60 s for a behavior lock that another run held changed nothing in that step; the native detail is
                // Swamp's one lock line, read before an outcome adds the run's own words (docs/cli/instance/deploy.mdx#errors).
                if ($status === 'failed' && $variant === 'container' && SwampLockTimeout::matches(ValidatedData::object($native['failure'] ?? [])['detail'] ?? null)) {
                    $data['error_code'] = self::LockTimeoutCode;
                }
            }
            $historyId = $locked->state['deployment_id'] ?? null;
            if (! is_int($historyId)) {
                $row = $this->history->start($instance, $locked->triggered_by ?? 'operation', callerNodeId: $locked->callerNodeId());
                $historyId = $row->id;
                $locked->update(['state' => [...($locked->state ?? []), 'deployment_id' => $historyId]]);
            }
            $text = static fn (mixed $value, int $limit): ?string => $value === null ? null : mb_strcut(ValidatedData::string($value), 0, $limit, 'UTF-8');
            $facts = ['deployment_id' => $historyId, 'release' => $text(ValidatedData::object($payload['release'] ?? [])['name'] ?? null, 128),
                'selected_release' => $text(ValidatedData::object($payload['selected_release'] ?? [])['name'] ?? null, 128),
                // A failed container deploy records the commit it was admitted for, so automatic policy counts its failures per commit.
                'commit' => $text($payload['commit'] ?? ($status !== 'succeeded' && $status !== 'running'
                    && ValidatedData::object($locked->input['deployment'])['variant'] === 'container' ? InstanceDeploymentIntent::commit($locked) : null), 64),
                'failed_step' => $text($payload['failed_step'] ?? null, 255)];
            if (isset($payload['warnings'])) {
                $facts['warnings'] = ValidatedData::integer($payload['warnings']);
            }
            if (isset($payload['fleet_drift'])) {
                $facts['fleet_drift'] = $payload['fleet_drift'];
            }
            if (isset($payload['fleet_refresh'])) {
                $facts['fleet_refresh'] = $payload['fleet_refresh'];
            }
            $alreadyNewer = $status === 'succeeded' && ($payload['already_newer'] ?? false) === true;
            if ($alreadyNewer) {
                $facts = [...$facts, 'already_newer' => true, 'outcome' => ContainerDeployOutcome::AlreadyNewer,
                    'kept_commit' => $payload['kept_commit'], 'target_commit' => $payload['target_commit'],
                    'message' => 'The Instance is already at a newer commit; the deployment kept it.'];
            }
            if (isset($payload['workspace_cleaned'])) {
                $facts['workspace_cleaned'] = $payload['workspace_cleaned'];
            }
            $receipt = ExecutorPowerIntent::lifecycleReceipt($locked, $payload['executor'] ?? null);
            if ($status !== 'running') {
                $ownError = is_string($data['error_code'] ?? null) ? $data['error_code'] : (is_string($payload['error_code'] ?? null) ? $payload['error_code'] : null);
                $failure = ExecutorPowerIntent::lifecycleError($locked, $receipt, $status === 'succeeded', $ownError, ($payload['wake'] ?? null) === 'started');
                if ($failure !== $ownError) {
                    $status = 'failed';
                    unset($payload['started']);
                    $data = [...$data, 'status' => $status, 'error_code' => $failure];
                }
            }
            if ($receipt !== null) {
                $facts['executor'] = $receipt;
            }
            // The exit code of each best-effort step that ran; a nonzero one does not fail the deployment.
            if (isset($payload['best_effort_steps'])) {
                $facts['best_effort_steps'] = $payload['best_effort_steps'];
            }
            $club = ValidatedData::object($locked->input['deployment'])['container'] ?? null;
            if ($status !== 'running' && is_array($club) && isset($club['club_key'])) {
                // What this nested-fleet start did with its Club key, from the run's own word.
                $facts['nested_fleet_club_key'] = NestedFleetClubKey::outcome($payload['club_key'] ?? null, $data['error_code'] ?? null);
            }
            if ($status === 'succeeded' && ! $alreadyNewer && ValidatedData::object($locked->input['deployment'])['variant'] === 'container') {
                // A replayed terminal result repeats the names the first one recorded, so it matches the stored result.
                if (! $terminal) {
                    $facts['processes_removed'] = app(ContainerProcesses::class)->removeRetired($instance);
                } elseif (array_key_exists('processes_removed', $locked->result ?? [])) {
                    $facts['processes_removed'] = $locked->result['processes_removed'];
                }
            }
            $rearming = $status === 'succeeded' && ($payload['started'] ?? false) === true
                && ValidatedData::object($locked->input['deployment'])['variant'] === 'container'
                && app(ContainerSchedulePower::class)->continueBoot($locked, $facts);
            $projected = $rearming ? $locked : $this->direct->project($locked, $data, $status === 'running' ? [] : $facts);
            if ($terminal || $status === 'running') {
                return $projected;
            }
            $admitted = ValidatedData::object($locked->input['deployment']);
            $variant = ValidatedData::string($admitted['variant']);
            if (is_array($payload['vp_environment'] ?? null)) {
                $runtime = $payload['vp_environment'];
                $path = ValidatedData::string($admitted['home']);
                if (! InstanceDeploymentIntent::development($variant) && $facts['release'] !== null) {
                    $path .= '/releases/'.$facts['release'];
                }
                $this->vp->recordReference($instance, $path, VpEnvironment::fromArray($runtime), ValidatedData::string($runtime['status']));
            }
            if ($variant === 'container') {
                // The agent digest of the seed this run promoted, as its manifest holds it. Checked against the previous
                // seed_taken_at before this run updates it, so the timestamp and digest describe the same promotion.
                // A failed deploy that promoted a seed does not advance seed_commit, so clear seed_agent_digest to fail closed
                // rather than pairing a new digest with an old seed_commit.
                $seedPayload = $status === 'succeeded' ? $payload : [...$payload, 'seed_agent_digest' => null];
                RefreshDefaultAgentInstructions::recordSeed($locked, $seedPayload, takenAt: true);
                // A deployment starts a stopped container; clones start at the snapshot a passed deployment took. A checkout already
                // past the commit took no snapshot and installed no Process, so the seed and the Processes stay as they are.
                $runtime = $instance->runtime()->firstOrFail();
                $runtime->update([...($payload['started'] ?? false) === true ? ['power_state' => InstanceRuntimePowerState::Running] : [],
                    ...$status === 'succeeded' && ! $alreadyNewer ? [
                        'seed_commit' => $facts['commit'],
                        ...($payload['seed_promoted'] ?? null) === true ? [] : ['seed_taken_at' => now()],
                        'seed_composable' => InstanceSeedFact::composable($payload),
                    ] : []]);
                if (! $alreadyNewer) {
                    app(ContainerProcesses::class)->complete($instance, ValidatedData::object($admitted['container'])['processes'] ?? [],
                        $status === 'succeeded', ValidatedData::nullableString($data['error_code'] ?? null),
                        inactiveUnits: ValidatedData::stringList($payload['units_inactive'] ?? []));
                }
            } elseif ($variant === 'development' && $status === 'succeeded') {
                $instance->update(['seed_path' => $admitted['home'], 'seed_repository' => $admitted['home'], 'seed_commit' => $facts['commit']]);
            } elseif (! InstanceDeploymentIntent::development($variant) && $facts['selected_release'] !== null && ($payload['selection_confirmed'] ?? false) === true) {
                $instance->update(['checkout_path' => ValidatedData::string($admitted['home']).'/releases/'.$facts['selected_release']]);
            }
            if (InstanceDeploymentIntent::development($variant) && $status === 'succeeded'
                && in_array($locked->triggered_by, AutomaticDeployHistory::Triggers, true)
                && ($instance->auto_deploy_state['head'] ?? null) === $facts['commit']) {
                $instance->auto_deploy_state = [...($instance->auto_deploy_state ?? []),
                    'result' => AutomaticDeployResult::UpToDate->value, 'commit' => $facts['commit'],
                    'since' => now()->toIso8601String(), 'error_code' => null, 'message' => null];
                $instance->save();
            }
            if (is_array($payload['php_identity'] ?? null)) {
                $instance->forceFill(ValidatedData::object($payload['php_identity']))->saveOrFail();
            }
            if (is_array($payload['environment'] ?? null)) {
                $keys = ValidatedData::stringList($payload['environment']['keys'] ?? []);
                sort($keys, SORT_STRING);
                $instance->forceFill(['environment_owned_keys' => array_values(array_unique($keys)),
                    'environment_runtime_pending_at' => null])->saveOrFail();
            }
            if (is_array($payload['runtime_definitions'] ?? null)) {
                $this->members->project($locked, ValidatedData::object($payload['runtime_definitions']));
            }
            $row = InstanceDeployment::query()->where('instance_id', $instance->id)->findOrFail($historyId);
            // A container deployment's row is written at the run's end: it takes the Operation's own start and end, and how each step ended.
            [$steps, $run] = $variant === 'container' && $projected->started_at !== null && $projected->finished_at !== null
                ? [ContainerDeployOutcome::stepEvents($data, is_array($admitted['steps'] ?? null) ? $admitted['steps'] : []), [$projected->started_at, $projected->finished_at]]
                : [[], null];
            if ($rearming) {
                $locked->update(['state' => [...($locked->state ?? []), 'container_schedule_deploy_steps' => ContainerDeployOutcome::stepEvents($data, is_array($admitted['steps'] ?? null) ? $admitted['steps'] : [])]]);
            } else {
                $this->history->recordNative($row, $status, ValidatedData::nullableString($data['error_code'] ?? null), $facts, $steps, $run);
            }

            return $projected;
        });
    }

    private function applyScheduleRearmReceipt(Operation $operation): void
    {
        DB::transaction(function () use ($operation): void {
            $ended = app(ContainerSchedulePower::class)->settleBoot($operation);
            if ($ended === null) {
                return;
            }
            $facts = ValidatedData::object($ended->result);
            $row = InstanceDeployment::query()->where('instance_id', $ended->target_id)->findOrFail(ValidatedData::integer($facts['deployment_id']));
            $steps = [];
            $events = $ended->state['container_schedule_deploy_steps'] ?? [];
            foreach (is_array($events) ? $events : [] as $event) {
                $event = ValidatedData::object($event);
                $steps[] = ['name' => ValidatedData::string($event['name']),
                    'phase' => DeploymentProgressPhase::from(ValidatedData::string($event['phase'])),
                    'status' => ValidatedData::string($event['status'])];
            }
            $this->history->recordNative($row, $ended->status->value, $ended->error_code, $facts, $steps);
        });
    }

    /** @return list<string> The Instance's environment values and the Swamp tokens, which a recorded failure detail never shows. */
    private function secrets(Instance $instance): array
    {
        $values = app(LogRedactor::class)->valuesFor($instance);
        foreach ([config('swamp.run_token'), config('swamp.read_token')] as $token) {
            if (is_string($token) && $token !== '') {
                $values[] = $token;
            }
        }

        return $values;
    }

    /** A definite refusal has no native effects and must not leave an admission history row running. */
    public function refused(Operation $operation): void
    {
        $id = $operation->state['deployment_id'] ?? null;
        if (! is_int($id)) {
            return;
        }
        $this->history->recordNative(InstanceDeployment::query()->where('instance_id', $operation->target_id)->findOrFail($id), 'failed', $operation->error_code,
            ['release' => null, 'selected_release' => null, 'commit' => null, 'failed_step' => 'admission']);
    }

    /** A production deployment recorded its running row at admission; the expired run leaves it failed. */
    public function timedOut(Operation $operation): void
    {
        $id = $operation->state['deployment_id'] ?? null;
        if (! is_int($id)) {
            return;
        }
        $this->history->recordNative(InstanceDeployment::query()->where('instance_id', $operation->target_id)->findOrFail($id), 'failed', ValidatedData::string($operation->error_code),
            ['release' => isset($operation->input['production_release']) || $this->development($operation) ? null : InstanceDeploymentIntent::releaseName($operation), 'selected_release' => null,
                'commit' => InstanceDeploymentIntent::commit($operation), 'failed_step' => null]);
    }

    private function development(Operation $operation): bool
    {
        return InstanceDeploymentIntent::development(ValidatedData::string(ValidatedData::object($operation->input['deployment'])['variant']));
    }
}
