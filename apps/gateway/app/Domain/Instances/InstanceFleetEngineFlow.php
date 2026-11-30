<?php

declare(strict_types=1);

namespace App\Domain\Instances;

use App\Domain\Engine\Engine;
use App\Domain\Engine\EngineDefinition;
use App\Domain\Engine\EngineRepeat;
use App\Domain\Engine\EngineRun;
use App\Domain\Engine\EngineSkip;
use App\Domain\Engine\EngineStepRefusal;
use App\Domain\Engine\EngineWait;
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
final readonly class InstanceFleetEngineFlow implements EngineDefinition, EngineRepeat, EngineSkip, EngineWait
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

    /** The plans of a wait ({@see plan()}). */
    public const string Composed = 'composed';

    public const string PredatingPlan = 'predating';

    /** Each step's own engine budget, as main's one step had. */
    private const int BudgetMs = (self::ReadySeconds + 120) * 1000;

    /** A unit-file read's budget from its first send: its 30 s window and one read in flight. */
    private const int FileBudgetMs = 55_000;

    /** One range of the unit file. */
    private const int Range = 32_768;

    /** How long the unit's files are read again, and how often. */
    private const int UnitReadMs = 30_000;

    private const int UnitPollMs = 1_000;

    /** How often the unit's state and Doctor are read again. */
    private const int PollMs = 250;

    public function __construct(private InstanceFleetOperation $fleet, private MachineBus $bus) {}

    /**
     * The plan of a wait: `composed` on a Node that reports every primitive and feature of the composed steps, else `predating`,
     * main's one step on `instance.fleet_ready`, until the agent that holds the primitives reaches it. Admission stores it on the
     * Operation ({@see InstanceFleetOperation::admit()}), so the start binds the plan admission checked. A report it cannot read
     * is a Node without the primitives.
     */
    public function plan(Operation $operation): string
    {
        $stored = $operation->input['plan'] ?? null;
        if (in_array($stored, [self::Composed, self::PredatingPlan], true)) {
            return $stored;
        }
        $node = ValidatedData::integer($operation->node_id);
        $steps = $this->composed($node, ValidatedData::integer($operation->target_id));
        $actions = array_values(array_unique(array_map(static fn (StepSpec $step): string => $step->action, array_filter($steps, static fn (StepSpec $step): bool => $step->node > 0))));
        $features = array_values(array_unique(array_merge(...array_map(static fn (StepSpec $step): array => $step->features, $steps))));
        try {
            return array_diff($actions, $this->bus->nodeActions($node)) === [] && array_diff($features, $this->bus->nodeFeatures($node)) === []
                ? self::Composed : self::PredatingPlan;
        } catch (Throwable) {
            return self::PredatingPlan;
        }
    }

    public function steps(Operation $operation): array
    {
        $node = ValidatedData::integer($operation->node_id);
        $id = ValidatedData::integer($operation->target_id);

        return $this->plan($operation) === self::Composed ? $this->composed($node, $id)
            : [new StepSpec('fleet', $node, self::Predating, "{$node}:fleet-{$id}", budgetMs: self::BudgetMs, resendMs: 60_000)];
    }

    /** @return list<StepSpec> */
    private function composed(int $node, int $id): array
    {
        $target = "{$node}:fleet-{$id}";
        $budget = self::BudgetMs;
        $incus = ['incus.socket_root'];
        $reads = $starts = $steps = [];
        foreach (NestedFleetLayout::Guests as $guest) {
            $reads[] = "ready-{$guest}";
        }
        foreach (NestedFleetLayout::Guests as $guest) {
            // Every guest is read before any starts; each start has its own target, so the starts run side by side.
            $steps[] = new StepSpec("ready-{$guest}", $node, 'incus.instance.read', "{$target}-{$guest}", budgetMs: $budget, resendMs: 100_000,
                features: ['incus.instance.read_ready', ...$incus]);
            $starts[] = "start-{$guest}";
        }
        foreach (NestedFleetLayout::Guests as $guest) {
            $steps[] = new StepSpec("start-{$guest}", $node, 'incus.instance.ensure', "{$target}-{$guest}", $reads, $budget, 130_000, features: $incus);
        }
        $file = ['file.read_at', 'file.read_content'];
        $unit = ['systemd.unit.read_at'];

        return [...$steps,
            // A missing link or marker is no failure: the verdict answers `seed_without_tunnel`. A read is bounded by its window.
            new StepSpec('link', $node, 'file.read', $target, $starts, self::FileBudgetMs, 30_000, optional: true, features: $file),
            new StepSpec('unit', $node, 'file.read', $target, $starts, self::FileBudgetMs, 30_000, optional: true, features: $file),
            new StepSpec('tunnel', $node, 'systemd.unit.read', $target, ['link', 'unit'], $budget, 30_000, features: $unit),
            new StepSpec('restart', $node, 'systemd.unit.restart', $target, ['tunnel'], $budget, 320_000, optional: true,
                features: ['systemd.unit.restart_at', 'systemd.unit.restart_reset_failed']),
            // After a restart that failed, the unit's state is read again: only a second `failed` is `seed_without_tunnel`.
            new StepSpec('retunnel', $node, 'systemd.unit.read', $target, ['restart'], $budget, 30_000, features: $unit),
            new StepSpec('doctor', $node, 'http.probe', $target, ['tunnel', 'restart', 'retunnel'], $budget, 30_000,
                features: ['http.probe.at', 'http.probe.request', 'http.probe.prefix']),
            new StepSpec('nodes', $node, 'http.probe', $target, ['doctor'], $budget, 30_000,
                features: ['http.probe.at', 'http.probe.request', 'http.probe.body']),
            // A Gateway step a lost worker left sent runs again from the recorded receipts (EngineWait).
            new StepSpec('fleet', 0, 'instance.fleet_verdict', 'gateway', ['nodes'], $budget),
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
        // The one deadline holds before every send, a resend and a poll included: an order past it is never sent.
        $left = self::deadlineMs($run) - self::nowMs();
        if ($left < 1_000) {
            throw self::check(self::checkOf($step));
        }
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
            $step === 'unit' => ['path' => '/etc/systemd/system/'.self::TunnelUnit, 'content' => ['offset' => self::nextOffset(self::json($run, 'unit')), 'length' => self::Range], 'at' => $at],
            $step === 'tunnel', $step === 'retunnel' => ['unit' => self::TunnelUnit, 'budget_ms' => min(15_000, $left), 'at' => $at],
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
            $step === 'restart' => self::state($run, 'tunnel') === 'failed',
            $step === 'retunnel' => ($run->steps['restart'] ?? null)?->status === 'failed' && str_starts_with((string) $run->steps['restart']->error_code, 'unit.'),
            $step === 'doctor' => self::state($run, 'tunnel') === 'active' || self::ran($run, 'restart') || self::state($run, 'retunnel') === 'active',
            $step === 'nodes' => self::ran($run, 'doctor'),
            default => true,
        };
    }

    /** The verdict step may run again at once after a lost worker: it holds no wait of its own. */
    public function waitUntilMs(Operation $operation, string $step, EngineRun $run): ?int
    {
        return $step === 'fleet' ? 0 : null;
    }

    public function againAtMs(Operation $operation, string $step, array $line, EngineRun $run): ?int
    {
        $now = self::nowMs();
        $deadline = self::deadlineMs($run);
        $output = is_string($line['stdout'] ?? null) ? json_decode($line['stdout'], true) : null;
        $output = is_array($output) ? $output : [];
        $answered = ($line['status'] ?? null) === 'output';
        $code = is_string($line['code'] ?? null) ? $line['code'] : null;
        // Only an answer or the primitive's own miss is read again; a terminal refusal ends the poll with its own code.
        $miss = static fn (array $codes): bool => $answered || in_array($code, $codes, true);
        $first = isset($run->steps[$step]) ? $run->steps[$step]->first_sent_ms ?? $now : $now;

        return match (true) {
            // A unit larger than one range is read on from the next range at once, until the marker or the end of the file.
            $step === 'unit' && $answered && ! self::marked($output) && self::nextOffset($output) > 0 && $now < $deadline => $now,
            // Right after the start, the copy's `incus file` may not answer yet, and a file the copy is still writing has no marker.
            in_array($step, ['link', 'unit'], true) => ! $miss(['file.read_failed']) || ($step === 'link' ? self::linked($output) : self::marked($output))
                || $now + self::UnitPollMs >= min($first + self::UnitReadMs, $deadline) ? null : $now + self::UnitPollMs,
            // An activating or inactive unit, and a systemd that does not answer yet, are read again until the deadline.
            in_array($step, ['tunnel', 'retunnel'], true) => ! $miss(['unit.read_failed', 'unit.missing'])
                || $answered && in_array($output['active_state'] ?? null, ['active', 'failed'], true) || $now + self::PollMs >= $deadline ? null : $now + self::PollMs,
            $step === 'doctor' => $answered || $code !== 'http.probe_unmet' || $now + self::PollMs >= $deadline ? null : $now + self::PollMs,
            default => null,
        };
    }

    public function local(Operation $operation, string $step, EngineRun $run): string
    {
        if ($step !== 'fleet') {
            throw new LogicException("Step [{$step}] runs on a Node.");
        }
        // An optional step that the executor or the engine refused ends the wait with that code, as main's one step does.
        foreach (['link', 'unit', 'restart'] as $optional) {
            $row = $run->steps[$optional] ?? null;
            if ($row?->status === 'failed' && self::terminal($row->error_code)) {
                throw new EngineStepRefusal((string) $row->error_code, 'The executor refused a fleet order.');
            }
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
        // A unit that failed again after its one restart leaves the tunnel to the Gateway's fleet start.
        if (self::state($run, 'retunnel') === 'failed') {
            return $without;
        }
        if (! self::ran($run, 'nodes')) {
            throw self::check(self::ran($run, 'doctor') || self::ran($run, 'restart') || in_array('active', [self::state($run, 'tunnel'), self::state($run, 'retunnel')], true)
                ? 'doctor' : 'tunnel');
        }
        // No answer after the deadline makes the fleet ready.
        if (($run->steps['nodes']->done_ms ?? PHP_INT_MAX) > self::deadlineMs($run)) {
            throw self::check('agents');
        }
        $body = ValidatedData::string(self::json($run, 'nodes')['body'] ?? '');
        // `data` must be a JSON list, as main reads it: decoded with objects kept, so an object keyed "0", "1", ... is no list.
        $shape = json_decode($body);
        if (! $shape instanceof \stdClass || ! property_exists($shape, 'data') || ! is_array($shape->data)) {
            throw self::check('agents');
        }
        $nodes = json_decode($body, true);
        if (! is_array($nodes) || ! is_array($nodes['data'] ?? null)) {
            throw self::check('agents');
        }
        $rows = array_values(array_filter($nodes['data'], is_array(...)));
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

        return self::terminal($code) ? $code : self::Failed;
    }

    /** Whether a code is the engine's or the executor's own: a refusal, not a primitive's answer about the copy. */
    private static function terminal(?string $code): bool
    {
        return $code !== null && (preg_match('/\A(engine|executor|operation)\./', $code) === 1 || ! str_contains($code, '.'));
    }

    /** The check a step belongs to, as main named it. */
    private static function checkOf(string $step): string
    {
        return match (true) {
            str_starts_with($step, 'ready-') => 'incus',
            str_starts_with($step, 'start-') => 'running',
            in_array($step, ['link', 'unit', 'tunnel', 'restart', 'retunnel'], true) => 'tunnel',
            $step === 'doctor' => 'doctor',
            default => 'agents',
        };
    }

    /**
     * Where the next range of the unit file starts after `$read`: past it, overlapping by the marker's length less one so a marker
     * across two ranges is found, while the file goes on; else 0.
     *
     * @param  array<string, mixed>  $read
     */
    private static function nextOffset(array $read): int
    {
        $content = $read['content'] ?? null;
        if (($read['type'] ?? null) !== 'file' || ! is_array($content) || ! is_int($content['offset'] ?? null) || ! is_int($content['length'] ?? null)
            || ! is_int($read['size'] ?? null) || self::marked($read)) {
            return 0;
        }
        $end = $content['offset'] + $content['length'];

        return $content['length'] === self::Range && $read['size'] > $end ? $end - strlen(self::Marker) + 1 : 0;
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

    private static function state(EngineRun $run, string $step): ?string
    {
        $state = self::ran($run, $step) ? self::json($run, $step)['active_state'] ?? null : null;

        return is_string($state) ? $state : null;
    }
}
