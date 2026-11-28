<?php

declare(strict_types=1);

namespace App\Domain\Schedules;

use App\Domain\Engine\EngineDefinition;
use App\Domain\Engine\EngineEvidence;
use App\Domain\Engine\EngineRun;
use App\Domain\Engine\EngineUnsupported;
use App\Domain\Engine\StepSpec;
use App\Models\Operation;
use App\Models\Schedule;
use App\Support\ValidatedData;
use LogicException;

/**
 * `schedule:enable` of a retained host Node timer on the state machine (ADR 0271; docs/cli/schedule/engine/enable.mmd). One
 * step: the catalogue primitive `systemd.unit.ensure`, strict and reporting, on the Schedule's Node enables and starts the
 * Schedule's own timer, which the Gateway names, and reads back its enablement, state and next elapse, as Swamp's `Check the
 * timer` did. The end records through the Schedule's own projection. A Node that does not report the primitive with
 * `systemd.unit.strict` keeps the whole Operation on Swamp (EngineKinds::routes).
 *
 * A native cron Schedule never reaches here (NativeSchedules sets its Swamp trigger and records the Operation); a timer in a
 * production release (`production_control`) or one that requests a run inside an Instance container (`container`) stays on
 * Swamp (EngineUnsupported).
 */
final readonly class ScheduleEnableEngineFlow implements EngineDefinition, EngineEvidence
{
    public const string Kind = 'schedule.enable';

    public const string Action = 'systemd.unit.ensure';

    /** The strict input of systemd.unit.ensure, which carries `report`. */
    public const string StrictFeature = 'systemd.unit.strict';

    private const string Step = 'timer';

    public function __construct(private ScheduleControlProjection $projection) {}

    public function steps(Operation $operation): array
    {
        $node = self::admitted($operation);
        $id = ValidatedData::string($operation->input['id']);

        // The target is the Node's part for this Schedule.
        return [new StepSpec(self::Step, $node, self::Action, "{$node}:schedule-{$id}", budgetMs: 60_000, resendMs: 10_000,
            features: [self::StrictFeature], success: 'output')];
    }

    public function input(Operation $operation, string $step, EngineRun $run): array
    {
        if ($step !== self::Step) {
            throw new LogicException("Unknown Schedule step [{$step}].");
        }
        self::admitted($operation);
        $id = ValidatedData::string($operation->input['id']);

        // As Swamp's `enabled: true, ensure: running`, with the read-back the timer answers (`report`).
        return ['unit' => "orbit-schedule-{$id}.timer", 'enabled' => true, 'state' => 'running', 'budget_ms' => 30_000, 'strict' => true, 'report' => true];
    }

    /**
     * The timer step's evidence is its read-back: the Schedule's timer enabled and active, with the next elapse systemd
     * answered. Any other output settles nothing (`engine.receipt_invalid`).
     */
    public function evidence(Operation $operation, string $step, string $output): bool
    {
        $read = json_decode($output, true);

        return $step === self::Step && is_array($read) && ($read['unit_file_state'] ?? null) === 'enabled' && ($read['active_state'] ?? null) === 'active'
            && is_int($read['changes'] ?? null) && is_string($read['next_elapse'] ?? null);
    }

    public function local(Operation $operation, string $step, EngineRun $run): string
    {
        throw new LogicException('The Schedule flow has no Gateway step.');
    }

    /**
     * The public result is the one Swamp's timer steps give for the same input: a failed step is `operation.native_failed`,
     * named by the operation-schedule-control step its phase stands for (`timer`, `check_timer`, `Check the timer`), and a
     * cancel has no error code. The primitive's own code stays on the engine step and in the failure's detail.
     */
    public function finish(Operation $operation, EngineRun $run): void
    {
        $failed = $run->failed();
        $data = match (true) {
            $failed !== null => ['status' => 'failed', 'error_code' => 'operation.native_failed',
                'failure' => ['failed_step' => match ($failed->error_code) {
                    'unit.state_mismatch' => 'Check the timer',
                    'unit.read_failed' => 'check_timer',
                    default => 'timer',
                }, 'detail' => self::Action.' '.$failed->error_code, 'stderr_recorded' => false]],
            $run->succeeded() => ['status' => 'succeeded', 'error_code' => null],
            default => ['status' => 'cancelled', 'error_code' => null],
        };
        $this->projection->apply($operation, [...$data, ...$run->times()]);
    }

    private static function admitted(Operation $operation): int
    {
        $input = $operation->input;
        $node = $operation->node_id ?? 0;
        $id = $input['id'] ?? null;
        if ($operation->kind !== 'schedule.enable' || $node < 1 || ($input['node_id'] ?? null) !== $node
            || ! is_string($id) || preg_match('/\A[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}\z/D', $id) !== 1) {
            throw new EngineUnsupported('The Schedule intent is outside the signed timer contract.');
        }
        if (isset($input['production_control']) || isset($input['container'])) {
            throw new EngineUnsupported('A release or Instance container timer stays on Swamp.');
        }
        $schedule = Schedule::query()->find($id);
        if ($schedule === null || $schedule->trigger !== ScheduleTrigger::Node) {
            throw new EngineUnsupported('Only a retained host Node timer runs on the engine.');
        }

        return $node;
    }
}
