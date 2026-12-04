<?php

declare(strict_types=1);

namespace App\Console\Commands;

use App\Domain\Engine\EngineTargetFence;
use App\Domain\InstanceMigration\InstanceMigration;
use App\Domain\Instances\InstanceContainer;
use App\Domain\Operations\DirectOperation;
use App\Domain\Operations\OperationRunBudgets;
use App\Domain\Operations\OperationStatus;
use App\Domain\Operations\OperationVersions;
use App\Domain\Schedules\RustContainerSchedule;
use App\Domain\Schedules\RustScheduleCron;
use App\Domain\Schedules\RustScheduleRun;
use App\Domain\Schedules\ScheduleErrorCode;
use App\Domain\Schedules\ScheduleOperationAdmission;
use App\Domain\Schedules\ScheduleOperationException;
use App\Domain\Schedules\ScheduleTargetResolver;
use App\Domain\Schedules\ScheduleTrigger;
use App\Domain\Shared\LifecycleStatus;
use App\Domain\Shared\ResourceOperationException;
use App\Http\Responses\ApiErrorResponse;
use App\Infrastructure\Engine\RustReceiptPlan;
use App\Models\Instance;
use App\Models\Node;
use App\Models\Operation;
use App\Models\Schedule;
use App\Support\ValidatedData;
use Illuminate\Console\Command;
use Illuminate\Http\Request;
use Illuminate\Support\Facades\DB;

/** Private read-only target qualifier for public Rust Schedule run admission. */
final class EngineScheduleRunTargetCommand extends Command
{
    protected $signature = 'orbit:engine-schedule-run-target {schedule} {caller?}';

    protected $hidden = true;

    public function handle(
        ScheduleTargetResolver $targets,
        RustContainerSchedule $containers,
        ScheduleOperationAdmission $admission,
        RustScheduleRun $rustRun,
        RustReceiptPlan $worker,
        DirectOperation $direct,
    ): int {
        $id = $this->argument('schedule');
        if (preg_match('/\A[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}\z/D', $id) !== 1) {
            return self::INVALID;
        }
        $callerArg = $this->argument('caller');
        $caller = is_string($callerArg) && ctype_digit($callerArg) ? Node::query()->find((int) $callerArg) : null;

        $request = Request::create('/api/v1/schedules/'.$id.'/run', 'POST');
        $schedule = Schedule::query()->find($id);
        try {
            if ($schedule instanceof Schedule) {
                $target = $this->qualify($schedule, $caller, $targets, $containers, $admission, $rustRun, $worker, $direct);
                $this->line(json_encode(['status' => 200, 'body' => $target], JSON_THROW_ON_ERROR | JSON_UNESCAPED_SLASHES));

                return self::SUCCESS;
            }
            $response = ApiErrorResponse::make($request, 'http.404', 'Resource not found.', [], 404);
        } catch (ResourceOperationException $exception) {
            $response = $exception->render($request);
        }

        $this->line(json_encode(['status' => $response->getStatusCode(), 'body' => $response->getData()], JSON_THROW_ON_ERROR | JSON_UNESCAPED_SLASHES));

        return self::SUCCESS;
    }

    /** @return array<string, mixed> */
    private function qualify(
        Schedule $schedule,
        ?Node $caller,
        ScheduleTargetResolver $targets,
        RustContainerSchedule $containers,
        ScheduleOperationAdmission $admission,
        RustScheduleRun $rustRun,
        RustReceiptPlan $worker,
        DirectOperation $direct,
    ): array {
        if ($schedule->status !== LifecycleStatus::Active) {
            throw new ResourceOperationException(
                ScheduleErrorCode::StateInvalid->value,
                'The Schedule cannot run in its current state.',
                409,
            );
        }

        if (Instance::isMorphType($schedule->target_type)) {
            $instance = Instance::query()->find($schedule->target_id);
            if ($instance === null) {
                throw new ResourceOperationException('http.404', 'Resource not found.', 404);
            }
            if ($schedule->trigger === ScheduleTrigger::Container) {
                $runtime = $containers->qualify($schedule, $instance, 'run');

                return [
                    'mode' => 'container',
                    'project' => $runtime->incus_project,
                    'name' => $runtime->container_name,
                    'directory' => InstanceContainer::application($instance),
                    'environment' => InstanceContainer::environmentFile($instance),
                    'path' => InstanceContainer::path($instance->project),
                    'budget_seconds' => OperationRunBudgets::historySeconds('schedule.run'),
                ];
            }
            if ($schedule->trigger === ScheduleTrigger::Node) {
                $migration = Operation::query()
                    ->where('kind', InstanceMigration::Kind)
                    ->where('target_type', 'instance')
                    ->where('target_id', $schedule->target_id)
                    ->whereNotIn('status', OperationStatus::terminalValues())
                    ->first();
                if ($migration !== null) {
                    return [
                        'mode' => 'deferred_migration',
                        'migration_id' => $migration->id,
                        'node_id' => $schedule->host_node_id,
                        'target_id' => $schedule->target_id,
                    ];
                }
            }
        }

        $input = $admission->inputFor($schedule, 'run', false, $caller);
        $owner = Instance::isMorphType($schedule->target_type) ? 'instance_schedules' : 'node_schedules';
        EngineTargetFence::free(EngineTargetFence::scheduleKey($schedule->id));
        $nodeId = ValidatedData::integer($input['node_id']);

        $transient = $this->qualifyTransient($schedule, $input, $owner, $targets, $rustRun, $worker);
        if ($transient !== null) {
            return $transient;
        }
        if (RustScheduleCron::owns($schedule)) {
            throw RustScheduleCron::unavailable();
        }

        $version = OperationVersions::admit('schedule.run');
        $definition = $direct->definition('schedule.run', $version);
        if ($definition === null) {
            throw new ResourceOperationException('operation.version_unavailable', 'This Gateway does not have the pinned Operation handler.', 503);
        }

        return [
            'mode' => 'swamp_run',
            'owner' => $owner,
            'node_id' => $nodeId,
            'target_id' => $schedule->target_id,
            'workflow' => $definition['workflow'],
            'operation_input' => $input,
            'fence_key' => EngineTargetFence::scheduleKey($schedule->id),
        ];
    }

    /**
     * @param  array<string, mixed>  $input
     * @return array<string, mixed>|null
     */
    private function qualifyTransient(
        Schedule $schedule,
        array $input,
        string $owner,
        ScheduleTargetResolver $targets,
        RustScheduleRun $rustRun,
        RustReceiptPlan $worker,
    ): ?array {
        if (isset($input['container']) || isset($input['production_control'])) {
            return null;
        }
        if ($owner === 'instance_schedules') {
            $instance = Instance::query()->with('node')->find($schedule->target_id);
            if ($schedule->trigger !== ScheduleTrigger::Node || $instance === null || ! $instance->placedOnAppDev()) {
                return null;
            }
        }
        $nativeCron = RustScheduleCron::owns($schedule);
        $runtime = $rustRun->certified($schedule->host_node_id, $nativeCron);
        if ($runtime === null) {
            return null;
        }
        try {
            $target = $targets->forSchedule($schedule);
        } catch (ScheduleOperationException) {
            return null;
        }
        if ($schedule->status !== LifecycleStatus::Active || $target->node->id !== $schedule->host_node_id) {
            throw new ResourceOperationException('schedule.target_unavailable', 'The Schedule placement changed before admission.', 409);
        }
        if ($nativeCron) {
            $placement = DB::table('schedule_native_definitions')->where('schedule_id', $schedule->id)->value('placement_hash');
            if ($placement !== RustScheduleCron::placementHash($target)) {
                return null;
            }
        }
        $reads = $worker->read($target->node->id, [
            'boot' => ['machine.boot.read', []],
            'account' => ['account.read', ['user' => $target->user]],
        ]);
        $account = $reads['account'] ?? [];
        $boot = $reads['boot']['boot_id'] ?? null;
        if (! is_string($boot) || preg_match('/\A[0-9a-f]{8}-(?:[0-9a-f]{4}-){3}[0-9a-f]{12}\z/D', $boot) !== 1
            || ($account['state'] ?? null) !== 'present' || ($account['user'] ?? null) !== $target->user
            || ! is_int($uid = $account['uid'] ?? null) || $uid <= 0
            || ! is_int($gid = $account['gid'] ?? null) || $gid < 0
            || $target->shell === null || $target->workingDirectory === null
            || $target->group !== ($account['group'] ?? null)
            || $target->home !== ($account['home'] ?? null)) {
            return null;
        }

        return [
            'mode' => 'rust_transient',
            'owner' => $owner,
            'node_id' => $target->node->id,
            'target_id' => $schedule->target_id,
            'operation_input' => $input,
            'boot_id' => str_replace('-', '', $boot),
            'user' => $target->user,
            'uid' => $uid,
            'gid' => $gid,
            'shell' => $target->shell,
            'working_directory' => $target->workingDirectory,
            'login_shell' => $target->loginShell,
            'profile_sha256' => $runtime['catalogue'],
            'recipient_digest' => $runtime['digest'],
            'recipient_public_b64' => base64_encode($runtime['public']),
            'budget_seconds' => ValidatedData::integer($input['run_budget_seconds']),
            'native_cron' => $nativeCron,
        ];
    }
}
