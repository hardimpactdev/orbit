<?php

declare(strict_types=1);

namespace App\Domain\Schedules;

use App\Domain\Engine\EngineDefinition;
use App\Domain\Engine\EngineEvidence;
use App\Domain\Engine\EngineRun;
use App\Domain\Engine\EngineUnsupported;
use App\Domain\Engine\StepSpec;
use App\Domain\Nodes\RoleName;
use App\Models\Instance;
use App\Models\Node;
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
    /** The kinds this flow runs, each bound to it (`EngineKinds::Definitions` gathers them). */
    public const array Binding = [
        self::Kind => self::class,
    ];

    /** Its target stays fenced until each sent step's terminal receipt (`Engine::receiptBound`). */
    public const bool ReceiptBound = true;

    /** The success status of each fenced action this flow sends (`Engine::fencedSuccess`). */
    public const array FencedSuccess = [
        'systemd.unit.ensure' => 'applied',
    ];

    public const string Kind = 'schedule.enable';

    public const string Action = 'systemd.unit.ensure';

    /** The deleted process family's timer action, which the public detail of a failed step still reads as. */
    private const string DetailAction = 'schedule.ensure_timer';

    /**
     * The timer action, deleted with ADR 0271 row 5 (Engine::retire): a step an Operation bound to it before that release fails
     * with a code it gave, so its public failure reads as main's for the same phase.
     *
     * @var array<string, string>
     */
    public const array RetiredActions = [self::DetailAction => 'schedule.apply_failed'];

    /** The strict input of systemd.unit.ensure, which carries `report`. */
    public const string StrictFeature = 'systemd.unit.strict';

    /** Strict mode converging as the process family did (ORB-6436), each call bounded by `budget_ms`. */
    public const string ParityFeature = 'systemd.unit.strict_parity';

    /**
     * The inputs the Schedule's Node must report beside the action; an executor without them goes to Swamp.
     *
     * @var list<string>
     */
    public const array Features = [self::StrictFeature, self::ParityFeature];

    /** The process family's code each strict unit code stands for, which the public detail and failed step read. */
    private const array BaseCodes = ['host.input_invalid' => 'schedule.input_invalid', 'unit.missing' => 'schedule.timer_missing',
        'unit.apply_failed' => 'schedule.apply_failed', 'unit.stop_failed' => 'schedule.apply_failed', 'unit.read_failed' => 'schedule.read_failed',
        'unit.state_mismatch' => 'schedule.state_mismatch'];

    private const string Step = 'timer';

    public function __construct(private ScheduleControlProjection $projection) {}

    public function steps(Operation $operation): array
    {
        $node = self::admitted($operation);
        $id = ValidatedData::string($operation->input['id']);

        // The target is the Node's part for this Schedule.
        return [new StepSpec(self::Step, $node, self::Action, "{$node}:schedule-{$id}", budgetMs: 60_000, resendMs: 10_000,
            features: self::Features, success: 'output')];
    }

    public function input(Operation $operation, string $step, EngineRun $run): array
    {
        if ($step !== self::Step) {
            throw new LogicException("Unknown Schedule step [{$step}].");
        }
        self::admitted($operation);
        $id = ValidatedData::string($operation->input['id']);
        // A step bound to the deleted timer action fails at Engine::retire before any order is signed.
        $action = ($run->steps[$step] ?? throw new LogicException('The Schedule step is not bound.'))->action;
        if ($action !== self::Action) {
            throw new LogicException("The Schedule step is bound to [{$action}], which no primitive answers.");
        }

        // As Swamp's `enabled: true, ensure: running`, with the read-back the timer answers (`report`).
        return ['unit' => "orbit-schedule-{$id}.timer", 'enabled' => true, 'state' => 'running', 'budget_ms' => 20_000, 'strict' => true, 'report' => true];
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
        // A strict unit step reads as the `schedule.ensure_timer` step it replaces, with the process family's code; a retired
        // step carries that code already.
        $code = (string) $failed?->error_code;
        $code = $failed?->action === self::Action ? self::BaseCodes[$code] ?? $code : $code;
        $data = match (true) {
            $failed !== null => ['status' => 'failed', 'error_code' => 'operation.native_failed',
                'failure' => ['failed_step' => match ($code) {
                    'schedule.state_mismatch' => 'Check the timer',
                    'schedule.read_failed' => 'check_timer',
                    default => 'timer',
                }, 'detail' => self::DetailAction.' '.$code, 'stderr_recorded' => false]],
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
        // Production stays on Swamp by placement, as the process family's app-dev-only timer action kept it: the Schedule's
        // Node must be an app-dev Node the Gateway places in development, and an Instance's timer needs an app-dev Instance.
        $host = Node::query()->find($node);
        if ($host?->placementEnvironment() !== 'development' || ! $host->roles->contains('role', RoleName::AppDev)
            || (Instance::isMorphType($schedule->target_type) && Instance::query()->find($schedule->target_id)?->placedOnAppDev() !== true)) {
            throw new EngineUnsupported('A timer outside an app-dev development placement stays on Swamp.');
        }

        return $node;
    }
}
