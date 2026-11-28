<?php

declare(strict_types=1);

namespace App\Domain\Processes;

use App\Domain\Engine\EngineDefinition;
use App\Domain\Engine\EngineEvidence;
use App\Domain\Engine\EngineRun;
use App\Domain\Engine\EngineUnsupported;
use App\Domain\Engine\StepSpec;
use App\Domain\Nodes\RoleName;
use App\Infrastructure\Gateway\GatewayHorizon;
use App\Models\Instance;
use App\Models\Node;
use App\Models\Operation;
use App\Models\Process;
use App\Support\ValidatedData;
use LogicException;

/**
 * `process:start`, `process:stop` and `process:restart` on the state machine (ADR 0271; docs/cli/process/engine/start.mmd, stop.mmd
 * and restart.mmd), for a host systemd unit or a host Docker container on the Process's Node, composed of catalogue primitives
 * (docs/reference/executor.md#the-catalogue). A start or stop is one desired-state step: `systemd.unit.ensure` in its strict form
 * (a loaded unit, exact states, a code per phase, and a stop's final plain stop) or `docker.container.ensure`. A restart is not a
 * desired state: a unit first gets its boot policy alone (`systemd.unit.ensure` without a state, as Swamp's `Set boot policy`),
 * then `systemd.unit.restart`; a container is one `docker.container.restart`. Each restart primitive binds its run to its order,
 * so a lost receipt or a resend never restarts twice. The Gateway sends every name and budget. The end records through the
 * Process's own projection, as a Swamp run's end did.
 *
 * A Node that does not report a step's primitive, or the strict unit input (`systemd.unit.strict`), keeps the whole Operation
 * on Swamp (EngineKinds::routes).
 *
 * Eligibility comes from the Process and its placement, for both verbs, so one Process never splits its lifecycle across
 * engines. These stay on Swamp (EngineUnsupported): a dev-server Process (`vp-dev`, `vite`: dev route, listener, awake marker),
 * a Process of an Instance outside app-dev (a production release layout), any Process in a container (an Instance container's
 * app-account move is a script; a Gateway release container drains), and a Node's host systemd Horizon Process, whose stop
 * waits for its drain.
 *
 * Production stays on Swamp too, whatever the Node's executor reports: the engine takes a Process only on a Node the Gateway's
 * own roles place in development (Node::placementEnvironment), so an app-prod Node, a Node with both app roles or neither,
 * and a missing Node keep the whole Operation on Swamp, as does an intent with a production release (`production_control`).
 * A Node's own Process also needs the app-dev role: a CI-only Node places its proof copies in development, not its host work.
 */
final readonly class ProcessControlEngineFlow implements EngineDefinition, EngineEvidence
{
    /** @var list<string> */
    public const array Kinds = ['process.start', 'process.stop', 'process.restart'];

    public const string UnitAction = 'systemd.unit.ensure';

    public const string UnitRestartAction = 'systemd.unit.restart';

    public const string ContainerAction = 'docker.container.ensure';

    public const string ContainerRestartAction = 'docker.container.restart';

    /** The strict input of systemd.unit.ensure: loaded unit, exact states, phase codes, final stop and boot policy alone. */
    public const string StrictFeature = 'systemd.unit.strict';

    /** How long a unit or container may take to settle, within its step's budget. */
    private const int SettleMs = 60_000;

    private const string Step = 'converge';

    private const string BootStep = 'boot';

    private const string RestartStep = 'restart';

    public function __construct(private ProcessControlProjection $projection) {}

    public function steps(Operation $operation): array
    {
        $node = self::admitted($operation);

        // The target is the Node's part for this Process: two orders for one Process run one after the other.
        $target = "{$node}:process-{$operation->target_id}";
        $docker = $operation->input['runtime'] === ProcessRuntime::Docker->value;
        $strict = [self::StrictFeature];
        if ($operation->kind === 'process.restart') {
            return $docker ? [new StepSpec(self::RestartStep, $node, self::ContainerRestartAction, $target, budgetMs: 120_000, resendMs: 15_000)]
                : [new StepSpec(self::BootStep, $node, self::UnitAction, $target, budgetMs: 120_000, resendMs: 15_000, features: $strict),
                    new StepSpec(self::RestartStep, $node, self::UnitRestartAction, $target, after: [self::BootStep], budgetMs: 120_000, resendMs: 15_000)];
        }

        return [$docker ? new StepSpec(self::Step, $node, self::ContainerAction, $target, budgetMs: 120_000, resendMs: 15_000)
            : new StepSpec(self::Step, $node, self::UnitAction, $target, budgetMs: 120_000, resendMs: 15_000, features: $strict)];
    }

    public function input(Operation $operation, string $step, EngineRun $run): array
    {
        $restart = $operation->kind === 'process.restart';
        $input = $operation->input;
        $docker = $input['runtime'] === ProcessRuntime::Docker->value;
        $steps = match (true) {
            ! $restart => [self::Step],
            $docker => [self::RestartStep],
            default => [self::BootStep, self::RestartStep],
        };
        if (! in_array($step, $steps, true)) {
            throw new LogicException("Unknown Process step [{$step}].");
        }
        self::admitted($operation);
        $name = ValidatedData::string($input['name']);
        $running = $operation->kind !== 'process.stop';
        if ($docker) {
            $image = ValidatedData::string($input['image']);

            return $restart ? ['name' => $name, 'image' => $image, 'budget_ms' => self::SettleMs]
                : ['name' => $name, 'state' => $running ? 'running' : 'exited', 'image' => $image];
        }
        if ($step === self::RestartStep) {
            return ['unit' => $name, 'budget_ms' => self::SettleMs];
        }
        // As Swamp's `Set boot policy`: enabled at boot only while running and not on demand. A restart's boot step sets the
        // policy alone; a stop ends with Swamp's plain `Stop the unit`.
        $unit = ['unit' => $name, 'enabled' => $running && $input['on_demand'] !== true, 'budget_ms' => self::SettleMs, 'strict' => true];

        return match (true) {
            $restart => $unit,
            $running => [...$unit, 'state' => 'running'],
            default => [...$unit, 'state' => 'stopped', 'final_stop' => true],
        };
    }

    /**
     * A restart answers the new run and how it restarted, never an empty run: a unit's InvocationID, a container's
     * `<ID>@<State.StartedAt>`. Member order is free. An ensure answers `applied` with its count, read back inside the primitive.
     */
    public function evidence(Operation $operation, string $step, string $output): bool
    {
        $answer = json_decode($output, true);
        $run = $operation->input['runtime'] === ProcessRuntime::Docker->value ? 'instance' : 'invocation';
        if ($step !== self::RestartStep || ! is_array($answer) || ! is_string($answer[$run] ?? null)) {
            return false;
        }
        $keys = array_keys($answer);
        sort($keys);

        return $keys === [$run, 'restarted'] && $answer[$run] !== '' && in_array($answer['restarted'], ['now', 'already', 'recovered'], true);
    }

    public function local(Operation $operation, string $step, EngineRun $run): string
    {
        throw new LogicException('The Process flow has no Gateway step.');
    }

    /**
     * The public result is the one Swamp's native checks give for the same input: a failed step is `operation.native_failed`,
     * named by the Swamp step it stands for. The primitive's own code stays on the engine step and in the failure's detail.
     */
    public function finish(Operation $operation, EngineRun $run): void
    {
        $failed = $run->failed();
        $data = match (true) {
            $failed !== null => ['status' => 'failed', 'error_code' => 'operation.native_failed',
                'failure' => ['failed_step' => self::swampStep($operation, $failed->name, (string) $failed->error_code),
                    'detail' => $failed->action.' '.$failed->error_code, 'stderr_recorded' => false]],
            $run->succeeded() => ['status' => 'succeeded', 'error_code' => null],
            default => ['status' => 'cancelled', 'error_code' => null],
        };
        $this->projection->apply($operation, [...$data, ...$run->times()]);
    }

    /**
     * The step of operation-process-start, -stop or -control whose failure the primitive's phase stands for: the change, a stop's
     * plain `Stop the unit`, the check that reads the state back, or the assert on what it read. A restart's boot step is
     * Swamp's `Set boot policy`.
     */
    private static function swampStep(Operation $operation, string $step, string $code): string
    {
        $docker = ($operation->input['runtime'] ?? null) === ProcessRuntime::Docker->value;
        $verb = match ($operation->kind) {
            'process.stop' => 'Stop',
            'process.restart' => 'Restart',
            default => 'Start',
        };

        return match (true) {
            $step === self::BootStep => 'Set boot policy',
            in_array($code, ['unit.state_mismatch', 'unit.restart_unverified', 'container.state_mismatch', 'container.restart_unverified'], true) => 'Verify the state',
            $code === 'unit.read_failed' => 'Check the unit',
            $code === 'container.read_failed' => 'Check the container',
            $code === 'unit.stop_failed' => 'Stop the unit',
            $docker => "{$verb} the container",
            default => "{$verb} the Process",
        };
    }

    /** The Process's Node, once the Process and its placement are a shape the primitive covers. */
    private static function admitted(Operation $operation): int
    {
        $input = $operation->input;
        $node = $operation->node_id ?? 0;
        if (! in_array($operation->kind, self::Kinds, true) || $operation->target_type !== 'process'
            || $operation->target_id < 1 || ($input['process_id'] ?? null) !== $operation->target_id || $node < 1 || ($input['node_id'] ?? null) !== $node
            || ! is_string($input['name'] ?? null) || ! is_bool($input['on_demand'] ?? null)) {
            throw new EngineUnsupported('The Process intent is outside the signed control contract.');
        }
        $runtime = $input['runtime'] ?? null;
        if (! in_array($runtime, [ProcessRuntime::Systemd->value, ProcessRuntime::Docker->value], true)
            || ($runtime === ProcessRuntime::Docker->value && ! is_string($input['image'] ?? null))) {
            throw new EngineUnsupported('The Process runtime is outside the signed control contract.');
        }
        if (isset($input['container']) || isset($input['vite_plan']) || ($input['vite'] ?? null) !== null || isset($input['directory'])
            || isset($input['production_control'])) {
            throw new EngineUnsupported('A container, Vite, release-layout or production-release plan stays on Swamp.');
        }
        $host = Node::query()->find($node);
        if ($host?->placementEnvironment() !== 'development') {
            throw new EngineUnsupported('A Process on a production or unclassified Node stays on Swamp.');
        }
        $process = Process::query()->find($operation->target_id);
        if ($process === null || $process->runtime->value !== $runtime || $process->isDevServerPreset()) {
            throw new EngineUnsupported('A dev-server Process stays on Swamp.');
        }
        if ($runtime === ProcessRuntime::Systemd->value && $process->owner_type === Node::class && GatewayHorizon::runs($process)) {
            // The renderer's own drain condition: a Node's host Horizon unit carries the long-drain stop directives, so its stop
            // waits for the drain; its start stays with it. A Gateway release container is a `container` intent, refused above.
            throw new EngineUnsupported('A drain-waiting Process stays on Swamp.');
        }
        $owned = match (true) {
            Instance::isMorphType($process->owner_type) => Instance::query()->find($process->owner_id)?->placedOnAppDev() === true,
            // A Node's own Process needs the app-dev role itself: the CI-place rule places only proof copies in development.
            default => $process->owner_type === Node::class && (int) $process->owner_id === $node
                && $host->roles->contains('role', RoleName::AppDev),
        };
        if (! $owned) {
            throw new EngineUnsupported('Only a Node Process or an app-dev Instance Process runs on the engine.');
        }

        return $node;
    }
}
