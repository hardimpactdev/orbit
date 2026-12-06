<?php

declare(strict_types=1);

namespace App\Domain\Tasks;

use App\Domain\Engine\EngineRun;
use App\Infrastructure\Engine\RustReceiptPlan;
use App\Models\Operation;
use App\Models\OperationEngineStep;
use RuntimeException;

/**
 * The baseline check of a task copy on the Node's executor (docs/reference/tasks.md#task-checks). It runs the Project check
 * command as the copy's `agent` in its own transient unit, with the check environment and its output in the check's private
 * scratch, and reads the work tree before and after through a private index. Only the redacted output tail and the receipt's
 * validated part table reach the Gateway. Any other check shape returns null and runs as before.
 */
final readonly class RustTaskCheck
{
    /** The longest a Project command runs, as the guest phase bounded it. */
    private const int ProjectSeconds = 3600;

    /** The longest stored output, as `check.ts` bounded it. */
    private const int OutputBytes = 16384;

    private const array Actions = [
        'incus.instance.read', 'account.read', 'git.worktree.snapshot', 'task.check.path.clear', 'task.check.receipt.read',
        'task.check.output.read', 'systemd.guest_service.start', 'systemd.guest_service.observe', 'systemd.guest_service.read',
        'systemd.guest_service.stop',
    ];

    private const array Features = ['systemd.guest_service.environment'];

    public function __construct(private RustReceiptPlan $plans) {}

    /** @param array<string,mixed> $intent
     * @return array<string,array<string,mixed>>|null
     */
    public function plan(array $intent): ?array
    {
        $command = $intent['command'];
        if ($intent['phase'] !== TaskCheckKind::Baseline->value || $intent['setup'] !== [] || $intent['deliverables'] !== []
            || $intent['check_name'] !== null || ! is_int($intent['check_id'])
            // A longer or multi-line command goes through a script file: not yet on this path.
            || ($command !== null && (! is_string($command) || $command === '' || strlen($command) > 1024 || preg_match('/[\r\n\0]/', $command) === 1))) {
            return null;
        }
        $node = $intent['node_id'];
        $workspace = $intent['workspace'];
        if (! is_int($node) || ! is_array($workspace) || ! is_array($runtime = $workspace['runtime'] ?? null)) {
            return null;
        }
        if (! $this->plans->available('tasks.check', $node, self::Actions, [...self::Features, ...TaskSyncEngineFlow::GuestFeatures], owned: true)) {
            return null;
        }
        $facts = $this->plans->read($node, [
            'runtime' => ['incus.instance.read', [...$runtime, 'timeout_seconds' => 2]],
            'account' => ['account.read', ['user' => 'agent', 'at' => ['instance' => $runtime]]],
        ]);
        if ($facts === null) {
            return null;
        }
        $config = $facts['runtime']['config'] ?? null;
        $generation = is_array($config) ? ($config['volatile.uuid'] ?? null) : null;
        $uid = $facts['account']['uid'] ?? null;
        $gid = $facts['account']['gid'] ?? null;
        if (($facts['runtime']['status'] ?? null) !== 'Running' || ! is_string($generation)
            || preg_match('/\A[0-9a-f]{8}-(?:[0-9a-f]{4}-){3}[0-9a-f]{12}\z/D', $generation) !== 1
            || ! is_int($uid) || $uid < 1000 || ! is_int($gid) || $gid < 1000) {
            return null;
        }
        $token = self::token($intent['check_id']);
        $scratch = self::scratch($token);
        $at = ['instance' => $runtime];
        $agent = ['at' => $at, 'uid' => $uid, 'gid' => $gid];
        $git = ['worktree' => TaskInstanceWorkspace::Root, 'at' => [...$at, 'user' => 'agent']];
        $clear = static fn (string $path, array $more = []): array => ['action' => 'task.check.path.clear', 'input' => [...$agent, 'path' => $path, ...$more], 'receipt_expect' => (object) []];
        $observe = static fn (string $action, array $input): array => ['action' => $action, 'input' => $input, 'observe' => true];
        $receipt = self::receipt();
        $steps = [
            // A resumed check starts again: this folder holds only this admitted check's scratch.
            'scratch-reset' => $clear($scratch, ['then' => 'directory']),
            // The work as the implementer handed it off, before any command runs.
            'handed' => $observe('git.worktree.snapshot', $git),
            // Only this run's receipt counts.
            'receipt-before' => $clear($receipt),
        ];
        $service = [...$runtime, 'generation' => $generation, 'token' => $token, 'unit' => 'tc-p-'.$token.'.service'];
        $invocation = static fn (string $step): array => ['step' => $step, 'field' => 'invocation', 'target' => 'invocation'];
        if ($command !== null) {
            $steps += [
                'launch-project' => ['action' => 'systemd.guest_service.start', 'receipt_expect' => (object) [], 'input' => [
                    'service' => $service, 'uid' => $uid, 'gid' => $gid, 'directory' => TaskInstanceWorkspace::Root,
                    // The agent's own shell opens the output file, never systemd as root; stdin is empty.
                    'argv' => ['/bin/bash', '-c', 'exec >"$0" 2>&1 </dev/null; exec /bin/bash -lc "$1"', $scratch.'/project.out', $command],
                    'seconds' => self::ProjectSeconds, 'environment' => self::environment($intent['ssr_port'] ?? null),
                ]],
                'observe-project' => [...$observe('systemd.guest_service.observe', ['service' => $service, 'wait_seconds' => 3]),
                    'input_from' => $invocation('launch-project'),
                    'poll_while' => ['expect' => (object) [], 'expect_one_of' => ['state' => ['running']]],
                    'budget_ms' => (self::ProjectSeconds + 120) * 1000],
                'remove-project' => ['action' => 'systemd.guest_service.stop', 'input' => ['service' => $service], 'receipt_expect' => (object) [],
                    'input_from' => $invocation('launch-project'), 'cleanup_after' => 'launch-project'],
            ];
        }
        $steps += [
            'receipt' => $observe('task.check.receipt.read', [...$agent, 'path' => $receipt]),
            'receipt-after' => $clear($receipt),
            'before' => $observe('git.worktree.snapshot', $git),
            'after' => [...$observe('git.worktree.snapshot', $git), 'input_from' => ['step' => 'before', 'field' => 'tree', 'target' => 'diff_from']],
        ];
        if ($command !== null) {
            $steps['output'] = $observe('task.check.output.read', [...$agent, 'path' => $scratch.'/project.out']);
            // A cancel or failure after an ambiguous start: find the unit by its name and stop it.
            $steps['recover-project'] = ['action' => 'systemd.guest_service.read', 'input' => ['service' => $service], 'receipt_expect' => (object) [],
                'cleanup_after' => 'scratch-reset', 'only_before' => 'remove-project'];
            $steps['remove-recovered-project'] = ['action' => 'systemd.guest_service.stop', 'input' => ['service' => $service], 'receipt_expect' => (object) [],
                'input_from' => $invocation('recover-project'), 'cleanup_after' => 'recover-project', 'only_before' => 'remove-project',
                'when' => ['step' => 'recover-project', 'expect' => (object) [], 'expect_one_of' => ['state' => ['finished', 'running', 'failed']]]];
        }
        $steps['scratch-clear'] = [...$clear($scratch), 'cleanup_after' => 'scratch-reset'];

        return $steps;
    }

    /** The 32 hex characters that name this check's unit and scratch, from its check row. */
    public static function token(int $check): string
    {
        return substr(hash('sha256', 'tasks.check:'.$check), 0, 32);
    }

    public static function scratch(string $token): string
    {
        return '/tmp/orbit-task-check-'.$token;
    }

    /** The delivery receipt the Project check writes, in the copy's Git folder. */
    public static function receipt(): string
    {
        return TaskInstanceWorkspace::Root.'/.git/orbit-handoff/delivery.json';
    }

    /**
     * Exactly the check environment of every Project command: the agent's own home and login, the fixed path, and the copy's
     * SSR port when it has one.
     *
     * @return array<string,string>
     */
    public static function environment(mixed $ssrPort): array
    {
        $values = ['HOME' => '/home/agent', 'USER' => 'agent', 'LOGNAME' => 'agent', 'PATH' => '/usr/local/bin:/usr/bin:/bin',
            'COMPOSER_NO_INTERACTION' => '1', 'ORBIT_CHECK_PROCESSES' => '1', 'COMPOSER_CACHE_DIR' => '/home/agent/.cache/composer',
            'ORBIT_SEED_PATH' => '', 'ORBIT_SEED_COMMIT' => ''];
        if (is_int($ssrPort)) {
            $values += ['INERTIA_SSR_PORT' => (string) $ssrPort, 'INERTIA_SSR_URL' => 'http://127.0.0.1:'.$ssrPort];
        }

        return $values;
    }

    /** @return array<string,mixed> */
    public function outcome(Operation $operation): array
    {
        $state = data_get($operation->state, 'engine.receipt_outcome');
        $engine = $operation->state['engine'] ?? [];
        if (! is_array($engine) || ! is_int($engine['started_ms'] ?? null) || ! is_int($engine['finished_ms'] ?? null)) {
            throw new RuntimeException('engine.receipt_outcome_invalid');
        }
        $times = (new EngineRun($operation->id, [], $engine['started_ms'], $engine['finished_ms']))->times();
        $steps = OperationEngineStep::query()->where('operation_id', $operation->id)->get()->keyBy('name');
        $receipt = static function (string $name) use ($steps): ?array {
            $value = json_decode($steps->get($name)->output ?? 'null', true, flags: JSON_THROW_ON_ERROR);

            return is_array($value) ? $value : null;
        };
        $status = is_array($state) ? ($state['status'] ?? null) : null;
        if (! in_array($status, ['succeeded', 'failed', 'cancelled'], true)) {
            throw new RuntimeException('engine.receipt_outcome_invalid');
        }
        $base = [
            'group_id' => $operation->target_id, 'subtask' => $operation->input['subtask'],
            'check_id' => $operation->input['check_id'], 'phase' => TaskCheckKind::Baseline->value,
        ];
        if ($status === 'cancelled') {
            return [...$times, 'status' => 'cancelled', 'result' => $base];
        }
        $parts = $receipt('receipt')['parts'] ?? null;
        $failed = static fn (string $code): array => [...$times, 'status' => 'failed', 'result' => [...$base, 'error_code' => $code, 'parts' => $parts]];
        if ($status !== 'succeeded') {
            return $failed(data_get($state, 'timed_out') === true ? 'operation.timed_out' : 'tasks.repository_execution_unknown');
        }
        $handed = self::snapshot($receipt('handed'));
        $before = self::snapshot($receipt('before'));
        $after = self::snapshot($receipt('after'));
        $hasCommand = $operation->input['command'] !== null;
        $observed = $receipt('observe-project');
        $output = $receipt('output');
        if ($handed === null || $before === null || $after === null) {
            return $failed('tasks.repository_execution_unknown');
        }
        if ($hasCommand) {
            $launched = $receipt('launch-project')['invocation'] ?? null;
            if (! is_string($launched) || ($observed['invocation'] ?? null) !== $launched || ! in_array($observed['state'] ?? null, ['finished', 'failed'], true)
                || ($output['state'] ?? null) !== 'present' || ! is_string($output['output'] ?? null)) {
                return $failed('tasks.repository_execution_unknown');
            }
            // A timeout, signal or out-of-memory kill has no exit code: the phase failed, keeping the part table so far.
            if (! is_int($observed['exit_code'] ?? null)) {
                return $failed('tasks.workspace_phase_failed');
            }
        }
        $exit = $hasCommand ? $observed['exit_code'] : 0;
        $changed = $before['head'] !== $after['head'] || $before['tree'] !== $after['tree'];
        $outcome = $changed ? 'changed' : ($exit === 0 ? 'passed' : 'failed');
        $line = match ($outcome) {
            'passed' => 'Task check PASSED',
            'changed' => 'Task check CHANGED',
            default => 'Task check FAILED',
        };
        $project = $hasCommand ? $output['output'] : '';

        return [...$times, 'status' => 'succeeded', 'result' => [...$base,
            'outcome' => $outcome, 'exit_code' => $exit, 'output' => self::output($project, $line),
            'head_before' => $before['head'], 'tree_before' => $before['tree'], 'head' => $after['head'], 'tree' => $after['tree'],
            'changed_paths' => $after['changed'],
            'failed_step' => null, 'evidence' => null, 'commit' => null, 'ci' => null, 'deliverables' => [],
            'subtask_start_commit' => $operation->input['base'] ?: $handed['head'], 'parts' => $parts,
            'handed_off_head' => $handed['head'], 'handed_off_tree' => $handed['tree'],
        ]];
    }

    /** The stored output: the redacted Project tail, its older lines giving way, then the outcome line, within 16 KiB. */
    public static function output(string $project, string $line): string
    {
        $head = $project !== '' && ! str_ends_with($project, "\n") ? $project."\n" : $project;
        $room = self::OutputBytes - strlen($line);
        if (strlen($head) > $room) {
            $head = substr($head, -$room);
            // Cut at a character boundary, as `tailBytes` does.
            while ($head !== '' && (ord($head[0]) & 0xC0) === 0x80) {
                $head = substr($head, 1);
            }
        }

        return $head.$line;
    }

    /**
     * A snapshot of the copy's own work tree, with the paths it names as changed; null for anything else.
     *
     * @param  array<array-key,mixed>|null  $snapshot
     * @return array{head: string, tree: string, changed: list<string>}|null
     */
    private static function snapshot(?array $snapshot): ?array
    {
        $head = $snapshot['head'] ?? null;
        $tree = $snapshot['tree'] ?? null;
        if (! is_string($head) || ! is_string($tree) || ! self::oid($head) || ! self::oid($tree)
            || ($snapshot['git_dir'] ?? null) !== TaskInstanceWorkspace::Root.'/.git') {
            return null;
        }
        $changed = [];
        foreach (is_array($snapshot['changed'] ?? null) ? $snapshot['changed'] : [] as $row) {
            if (is_array($row) && is_string($row['path'] ?? null)) {
                $changed[] = $row['path'];
            }
        }

        return ['head' => $head, 'tree' => $tree, 'changed' => $changed];
    }

    private static function oid(mixed $value): bool
    {
        return is_string($value) && preg_match('/\A(?:[0-9a-f]{40}|[0-9a-f]{64})\z/D', $value) === 1;
    }
}
