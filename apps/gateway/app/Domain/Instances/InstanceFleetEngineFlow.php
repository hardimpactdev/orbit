<?php

declare(strict_types=1);

namespace App\Domain\Instances;

use App\Domain\Engine\Engine;
use App\Domain\Engine\EngineDefinition;
use App\Domain\Engine\EngineRepeat;
use App\Domain\Engine\EngineRun;
use App\Domain\Engine\EngineSkip;
use App\Domain\Engine\EngineStepRefusal;
use App\Domain\Engine\MachineBus;
use App\Domain\Engine\StepSpec;
use App\Domain\Operations\OperationStatus;
use App\Models\Operation;
use App\Models\OperationEngineStep;
use App\Support\ValidatedData;
use LogicException;
use Throwable;

/**
 * `instance.fleet` on the engine ({@see InstanceFleetOperation}), composed of catalogue primitives on the Node's part for this
 * copy, so it locks no step of the copy (docs/reference/gateway-engine.md#instancefleet). It keeps the checks of the predating
 * `instance.fleet_ready` one for one, and a Node without the primitives still runs that action ({@see steps()}):
 *
 * 1. `ready-<guest>`: `incus.instance.read` through the copy's inner Incus socket inside its root, after Incus is ready.
 * 2. `start-<guest>`: `incus.instance.ensure` running, only for a guest that did not run.
 * 3. `link` and `unit`: `file.read` inside the copy, read again every second for up to 30 s, until the wants link and the unit's
 *    Orbit marker are there.
 * 4. `tunnel`: `systemd.unit.read` inside the copy every 250 ms, until the unit is `active` or `failed`; `restart`, one
 *    `systemd.unit.restart` with `reset_failed`, only for a unit that failed.
 * 5. `doctor`: `http.probe` POST from the copy's network every 250 ms, until Doctor answers healthy.
 * 6. `nodes`: `http.probe` GET of the Nodes, its body answered.
 * 7. `fleet`: the Gateway's verdict, `{"fleet": "ready"|"seed_without_tunnel", "started": [...]}`.
 *
 * One deadline, `ReadySeconds` from the run's start, bounds every order and every poll (EngineRepeat).
 */
final readonly class InstanceFleetEngineFlow implements EngineDefinition, EngineRepeat, EngineSkip
{
    /** The kinds this flow runs, each bound to it (`EngineKinds::Definitions` gathers them). */
    public const array Binding = [
        'instance.fleet' => self::class,
    ];

    /** It runs only on the engine, as part of `instance.create`'s flow: it is on whenever that kind is (`EngineKinds::Follows`). */
    public const array Follows = ['instance.fleet' => 'instance.create'];

    /** The predating action that waits in one order, which a Node without every primitive and feature below still runs. */
    public const string Predating = 'instance.fleet_ready';

    /** The bound of the fleet's readiness wait, as the Swamp fleet start's (`fleet_ready_seconds`). */
    public const int ReadySeconds = 300;

    /** The code of a copy whose tunnel unit failed at boot: the fleet has no tunnel to wait over. */
    public const string TunnelFailed = 'instance.fleet_tunnel_failed';

    /** The code of a failed readiness check. */
    public const string Failed = 'instance.container_fleet_resume_failed';

    /** The operator tunnel's boot unit, which the default's seed holds and a clone keeps (instance.prepare). */
    public const string TunnelUnit = 'orbit-inner-fleet-tunnel.service';

    /** The first line that Orbit writes into the unit (tasks/instance-fleet-start.yml); a hand-made unit of the same name has none. */
    public const string Marker = '# Managed by Orbit: the operator tunnel';

    /** Where the copy's inner Incus answers, inside the copy's root. */
    public const string InnerSocket = '/var/lib/incus/unix.socket';

    /** The nested Gateway's own name, which it answers by over the tunnel (instance-fleet.yml `fleet_curl`). */
    public const string Host = 'gateway.orbit';

    /** What a healthy Doctor answer starts with. */
    public const string Healthy = '{"data":{"healthy":true';

    /** How long the unit's files are read again, and how often. */
    private const int UnitReadMs = 30_000;

    private const int UnitPollMs = 1_000;

    /** How often the unit's state and Doctor are read again. */
    private const int PollMs = 250;

    public function __construct(private InstanceFleetOperation $fleet, private MachineBus $bus) {}

    /**
     * The composed steps on a Node that reports every primitive and feature they send. Any other Node runs main's one step on
     * `instance.fleet_ready`, unchanged, until the agent that holds the primitives reaches it; admission then checks that action
     * as before. The choice is made once, when the wait is admitted and when it starts, so a run keeps the steps it started with.
     */
    public function steps(Operation $operation): array
    {
        $node = ValidatedData::integer($operation->node_id);
        $id = ValidatedData::integer($operation->target_id);
        $target = "{$node}:fleet-{$id}";
        $budget = (self::ReadySeconds + 120) * 1000;
        $composed = $this->composed($node, $target, $budget);

        return $this->reports($node, $composed) ? $composed : [new StepSpec('fleet', $node, self::Predating, $target, budgetMs: $budget, resendMs: 60_000)];
    }

    /**
     * Whether the Node's executor reports every action and feature of these steps. A report it cannot read is a Node without them.
     *
     * @param  list<StepSpec>  $steps
     */
    private function reports(int $node, array $steps): bool
    {
        $actions = array_values(array_unique(array_map(static fn (StepSpec $step): string => $step->action, array_filter($steps, static fn (StepSpec $step): bool => $step->node > 0))));
        $features = array_values(array_unique(array_merge(...array_map(static fn (StepSpec $step): array => $step->features, $steps))));
        try {
            return array_diff($actions, $this->bus->nodeActions($node)) === [] && array_diff($features, $this->bus->nodeFeatures($node)) === [];
        } catch (Throwable) {
            return false;
        }
    }

    /** @return list<StepSpec> */
    private function composed(int $node, string $target, int $budget): array
    {
        $incus = ['incus.socket_root'];
        $steps = $starts = [];
        foreach (NestedFleetLayout::Guests as $guest) {
            $steps[] = new StepSpec("ready-{$guest}", $node, 'incus.instance.read', $target, budgetMs: $budget, resendMs: 100_000,
                features: ['incus.instance.read_ready', ...$incus]);
            $steps[] = new StepSpec("start-{$guest}", $node, 'incus.instance.ensure', $target, ["ready-{$guest}"], $budget, 130_000, features: $incus);
            $starts[] = "start-{$guest}";
        }
        $file = ['file.read_at', 'file.read_content'];

        return [...$steps,
            // A missing link or marker is no failure: the verdict answers `seed_without_tunnel`.
            new StepSpec('link', $node, 'file.read', $target, $starts, $budget, 60_000, optional: true, features: $file),
            new StepSpec('unit', $node, 'file.read', $target, $starts, $budget, 60_000, optional: true, features: $file),
            new StepSpec('tunnel', $node, 'systemd.unit.read', $target, ['link', 'unit'], $budget, 30_000, features: ['systemd.unit.read_at']),
            // A restart that fails leaves the verdict to read its code: a run that failed again is `seed_without_tunnel`.
            new StepSpec('restart', $node, 'systemd.unit.restart', $target, ['tunnel'], $budget, 320_000, optional: true,
                features: ['systemd.unit.restart_at', 'systemd.unit.restart_reset_failed']),
            new StepSpec('doctor', $node, 'http.probe', $target, ['tunnel', 'restart'], $budget, 70_000,
                features: ['http.probe.at', 'http.probe.request', 'http.probe.prefix']),
            new StepSpec('nodes', $node, 'http.probe', $target, ['doctor'], $budget, 30_000,
                features: ['http.probe.at', 'http.probe.request', 'http.probe.body']),
            new StepSpec('fleet', 0, 'instance.fleet_verdict', 'gateway', ['nodes']),
        ];
    }

    public function input(Operation $operation, string $step, EngineRun $run): array
    {
        if ($step === 'fleet') {
            // The predating action's input, as on main. The nested Gateway answers over the operator tunnel by its own name.
            return ['project' => ValidatedData::string($operation->input['project'] ?? null), 'name' => ValidatedData::string($operation->input['name'] ?? null),
                'guests' => array_values(NestedFleetLayout::Guests), 'hub' => NestedFleetLayout::operator()['hub'], 'host' => self::Host,
                'nodes' => array_keys(NestedFleetLayout::Guests), 'seconds' => self::ReadySeconds];
        }
        $project = ValidatedData::string($operation->input['project'] ?? null);
        $name = ValidatedData::string($operation->input['name'] ?? null);
        $at = ['instance' => ['project' => $project, 'name' => $name]];
        $left = max(1_000, self::deadlineMs($run) - self::nowMs());
        // Incus's own layout of an instance's root: `<project>_<name>`, the project left out for `default`.
        $root = '/var/lib/incus/containers/'.($project === 'default' ? '' : "{$project}_")."{$name}/rootfs";
        $socket = ['project' => 'default', 'socket' => self::InnerSocket, 'socket_root' => $root];
        $seconds = static fn (int $most): int => max(1, intdiv(min($most * 1000, $left), 1000));
        $api = static fn (string $path): string => 'https://'.NestedFleetLayout::operator()['hub'].'/api/v1/'.$path;
        $headers = [['name' => 'Host', 'value' => self::Host], ['name' => 'Accept', 'value' => 'application/json']];

        return match (true) {
            str_starts_with($step, 'ready-') => [...$socket, 'name' => substr($step, 6), 'timeout_seconds' => $seconds(90), 'ready' => true],
            str_starts_with($step, 'start-') => [...$socket, 'name' => substr($step, 6), 'state' => 'running', 'timeout_seconds' => $seconds(120)],
            $step === 'link' => ['path' => '/etc/systemd/system/multi-user.target.wants/'.self::TunnelUnit, 'at' => $at],
            $step === 'unit' => ['path' => '/etc/systemd/system/'.self::TunnelUnit, 'content' => ['offset' => 0, 'length' => 32_768], 'at' => $at],
            $step === 'tunnel' => ['unit' => self::TunnelUnit, 'budget_ms' => min(15_000, $left), 'at' => $at],
            $step === 'restart' => ['unit' => self::TunnelUnit, 'budget_ms' => min(300_000, $left), 'reset_failed' => true, 'at' => $at],
            $step === 'doctor' => ['url' => $api('doctor'), 'budget_ms' => min(10_000, $left), 'at' => $at, 'method' => 'POST', 'body' => '{}',
                'headers' => [...$headers, ['name' => 'Content-Type', 'value' => 'application/json']], 'insecure' => true, 'prefix' => self::Healthy],
            $step === 'nodes' => ['url' => $api('nodes'), 'budget_ms' => min(10_000, $left), 'at' => $at, 'headers' => $headers, 'insecure' => true,
                'answer' => 'body'],
            default => throw new LogicException("Step [{$step}] is not a fleet step."),
        };
    }

    public function needed(Operation $operation, string $step, EngineRun $run): bool
    {
        return match (true) {
            // A guest that runs already is not started again; one that did not start by itself is.
            str_starts_with($step, 'start-') => (self::json($run, 'ready-'.substr($step, 6))['status'] ?? null) !== 'Running',
            $step === 'tunnel' => self::seeded($run),
            $step === 'restart' => self::state($run) === 'failed',
            $step === 'doctor' => self::state($run) === 'active' || self::restarted($run),
            $step === 'nodes' => self::ran($run, 'doctor'),
            default => true,
        };
    }

    public function againAtMs(Operation $operation, string $step, array $line, EngineRun $run): ?int
    {
        $now = self::nowMs();
        $deadline = self::deadlineMs($run);
        $output = is_string($line['stdout'] ?? null) ? json_decode($line['stdout'], true) : null;
        $output = is_array($output) ? $output : [];
        $failed = ($line['status'] ?? null) !== 'output';
        $first = isset($run->steps[$step]) ? $run->steps[$step]->first_sent_ms ?? $now : $now;

        return match ($step) {
            // Right after the start, the copy's `incus file` may not answer yet, and a file the copy is still writing has no marker.
            'link', 'unit' => ($step === 'link' ? self::linked($output) : self::marked($output)) || $now >= min($first + self::UnitReadMs, $deadline)
                ? null : $now + self::UnitPollMs,
            // An activating or inactive unit, and a systemd that does not answer yet, are read again until the deadline.
            'tunnel' => ! $failed && in_array($output['active_state'] ?? null, ['active', 'failed'], true) || $now >= $deadline ? null : $now + self::PollMs,
            'doctor' => ! $failed || ($line['code'] ?? null) !== 'http.probe_unmet' || $now >= $deadline ? null : $now + self::PollMs,
            default => null,
        };
    }

    public function local(Operation $operation, string $step, EngineRun $run): string
    {
        if ($step !== 'fleet') {
            throw new LogicException("Step [{$step}] runs on a Node.");
        }
        $started = [];
        foreach (NestedFleetLayout::Guests as $guest) {
            if (self::ran($run, "start-{$guest}")) {
                $started[] = $guest;
            }
        }
        $without = json_encode(['fleet' => 'seed_without_tunnel', 'started' => $started], JSON_THROW_ON_ERROR);
        if (! self::seeded($run)) {
            return $without;
        }
        $restart = $run->steps['restart'] ?? null;
        // A unit that failed again after its restart leaves the tunnel to the Gateway's fleet start.
        if ($restart?->status === 'failed') {
            return $restart->error_code === 'unit.restart_failed' ? $without : throw self::check('tunnel');
        }
        if (! self::ran($run, 'nodes')) {
            throw self::check(self::ran($run, 'doctor') || self::state($run) === 'active' || self::restarted($run) ? 'doctor' : 'tunnel');
        }
        $nodes = json_decode(ValidatedData::string(self::json($run, 'nodes')['body'] ?? ''), true);
        $rows = is_array($nodes) && is_array($nodes['data'] ?? null) ? array_values(array_filter($nodes['data'], is_array(...))) : [];
        $named = static fn (string $name): ?array => array_find($rows, static fn (array $row): bool => ($row['name'] ?? null) === $name);
        foreach (array_keys(NestedFleetLayout::Guests) as $node) {
            $agent = $named($node)['agent'] ?? null;
            if (! is_array($agent) || ($agent['state'] ?? null) !== 'online') {
                throw self::check('agents');
            }
        }
        if (($named('operator')['wireguard_public_key'] ?? null) === null) {
            throw self::check('operator');
        }

        return json_encode(['fleet' => 'ready', 'started' => $started], JSON_THROW_ON_ERROR);
    }

    public function finish(Operation $operation, EngineRun $run): void
    {
        $failed = $run->failed();
        $output = json_decode($run->output('fleet') ?? 'null', true);
        $answer = is_array($output) ? ($output['fleet'] ?? null) : null;
        // A seed whose tunnel unit is gone or failed again after its restart answers `seed_without_tunnel`: the fallback starts the fleet.
        [$status, $code] = match (true) {
            $failed !== null => [OperationStatus::Failed, self::code($failed)],
            $run->succeeded() && $answer === 'ready' => [OperationStatus::Succeeded, null],
            $run->succeeded() => [OperationStatus::Failed, self::TunnelFailed],
            default => [OperationStatus::Cancelled, 'operation.cancelled'],
        };
        $this->fleet->close($operation, $status, $code, $failed !== null ? 'fleet' : null);
    }

    /**
     * The wait's code for a failed step, as the one action answered it: a primitive's failure is a failed check, and the engine's
     * and the executor's own codes stay theirs.
     */
    private static function code(OperationEngineStep $step): string
    {
        $code = $step->error_code ?? self::Failed;
        if ($step->action === self::Predating) {
            return $code;
        }

        return preg_match('/\A(engine|executor|operation)\./', $code) === 1 || ! str_contains($code, '.') ? $code : self::Failed;
    }

    private static function check(string $check): EngineStepRefusal
    {
        return new EngineStepRefusal(self::Failed, "Readiness check '{$check}' failed.");
    }

    private static function deadlineMs(EngineRun $run): int
    {
        return $run->startedMs + self::ReadySeconds * 1000;
    }

    private static function nowMs(): int
    {
        return Engine::nowMs();
    }

    /** @return array<string, mixed> */
    private static function json(EngineRun $run, string $step): array
    {
        $output = json_decode($run->output($step) ?? 'null', true);

        return is_array($output) ? $output : [];
    }

    /** Whether the Node step ran: done with its order's answer, not skipped. */
    private static function ran(EngineRun $run, string $step): bool
    {
        $row = $run->steps[$step] ?? null;

        return $row?->status === 'done' && $row->output !== 'not needed';
    }

    /** Whether the copy's seed holds Orbit's tunnel unit and its wants link. */
    private static function seeded(EngineRun $run): bool
    {
        return ($run->steps['link'] ?? null)?->status === 'done' && self::linked(self::json($run, 'link'))
            && ($run->steps['unit'] ?? null)?->status === 'done' && self::marked(self::json($run, 'unit'));
    }

    /** @param  array<string, mixed>  $read */
    private static function linked(array $read): bool
    {
        return ($read['state'] ?? null) === 'present' && ($read['type'] ?? null) === 'symlink';
    }

    /** @param  array<string, mixed>  $read A plain file's first range, which holds the whole unit. */
    private static function marked(array $read): bool
    {
        $content = $read['content'] ?? null;
        $base64 = is_array($content) ? $content['base64'] ?? null : null;
        $bytes = ($read['type'] ?? null) === 'file' && is_string($base64) ? base64_decode($base64, true) : false;

        return is_string($bytes) && str_contains($bytes, self::Marker);
    }

    private static function state(EngineRun $run): ?string
    {
        $state = self::ran($run, 'tunnel') ? self::json($run, 'tunnel')['active_state'] ?? null : null;

        return is_string($state) ? $state : null;
    }

    private static function restarted(EngineRun $run): bool
    {
        return self::ran($run, 'restart');
    }
}
