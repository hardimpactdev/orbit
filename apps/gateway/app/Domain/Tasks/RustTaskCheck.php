<?php

declare(strict_types=1);

namespace App\Domain\Tasks;

use App\Domain\Engine\EngineRun;
use App\Infrastructure\Engine\RustReceiptPlan;
use App\Models\Operation;
use App\Models\OperationEngineStep;
use RuntimeException;

/** Binds the clean local baseline to named guest service and Git observations. */
final readonly class RustTaskCheck
{
    private const array Actions = [
        'incus.instance.read', 'account.read', 'git.worktree.read',
        'systemd.guest_service.start', 'systemd.guest_service.read', 'systemd.guest_service.stop',
    ];

    public function __construct(private RustReceiptPlan $plans) {}

    /** @param array<string,mixed> $intent
     * @return array<string,array<string,mixed>>|null
     */
    public function plan(array $intent): ?array
    {
        if ($intent['phase'] !== TaskCheckKind::Baseline->value || ! in_array($intent['command'], ['true', '/usr/bin/true'], true)
            || $intent['setup'] !== [] || $intent['deliverables'] !== [] || $intent['check_name'] !== null) {
            return null;
        }
        $node = $intent['node_id'];
        $workspace = $intent['workspace'];
        if (! is_int($node) || ! is_array($workspace)
            || ! is_array($runtime = $workspace['runtime'] ?? null)
            || ! is_string($branch = $workspace['branch'] ?? null)
            || ! is_string($snapshotId = $workspace['snapshot_id'] ?? null)) {
            return null;
        }
        if (! $this->plans->available('tasks.check', $node, self::Actions, [
            'git.worktree.counts_only', 'git.worktree.head_tree', ...TaskSyncEngineFlow::GuestFeatures,
        ])) {
            return null;
        }
        $at = ['instance' => $runtime, 'user' => 'agent'];
        $git = ['worktree' => TaskInstanceWorkspace::Root, 'at' => $at, 'budget_ms' => 3000, 'counts_only' => true, 'head_tree' => true];
        $facts = $this->plans->read($node, [
            'runtime' => ['incus.instance.read', [...$runtime, 'timeout_seconds' => 2]],
            'account' => ['account.read', ['user' => 'agent', 'at' => ['instance' => $runtime]]],
            'snapshot' => ['git.worktree.read', $git],
        ]);
        if ($facts === null) {
            return null;
        }
        $config = $facts['runtime']['config'] ?? null;
        $generation = is_array($config) ? ($config['volatile.uuid'] ?? null) : null;
        $uid = $facts['account']['uid'] ?? null;
        $gid = $facts['account']['gid'] ?? null;
        $snapshot = $facts['snapshot'];
        if (($facts['runtime']['status'] ?? null) !== 'Running' || ! is_string($generation)
            || preg_match('/\A[0-9a-f]{8}-(?:[0-9a-f]{4}-){3}[0-9a-f]{12}\z/D', $generation) !== 1
            || ! is_int($uid) || $uid < 1000 || ! is_int($gid) || $gid < 1000
            || ! self::snapshot($snapshot, $branch)) {
            return null;
        }
        $token = str_replace('-', '', $snapshotId);
        $service = [...$runtime, 'generation' => $generation, 'token' => $token, 'unit' => 'task-check-'.$token.'.service'];
        $launch = ['service' => $service, 'uid' => $uid, 'gid' => $gid, 'directory' => TaskInstanceWorkspace::Root,
            'argv' => ['/usr/bin/true'], 'seconds' => 2];
        $invocation = static fn (string $step): array => ['step' => $step, 'field' => 'invocation', 'target' => 'invocation'];
        $read = static fn (string $action, array $input): array => ['action' => $action, 'input' => $input, 'receipt_expect' => (object) []];
        $pin = ['state' => 'present', 'branch' => $branch, 'head' => $snapshot['head'], 'head_tree' => $snapshot['head_tree'],
            'modified' => 0, 'untracked' => 0, 'toplevel' => TaskInstanceWorkspace::Root];
        $observe = ['action' => 'git.worktree.read', 'input' => $git, 'expect' => $pin, 'capture' => true];

        return [
            'snapshot-before' => $observe,
            'launch-check' => $read('systemd.guest_service.start', $launch),
            'observe-check' => [...$read('systemd.guest_service.read', ['service' => $service, 'wait_seconds' => 3]),
                'input_from' => $invocation('launch-check')],
            'remove-check' => [...$read('systemd.guest_service.stop', ['service' => $service]),
                'input_from' => $invocation('launch-check'), 'cleanup_after' => 'launch-check'],
            'snapshot-after' => $observe,
            'recover-check' => [...$read('systemd.guest_service.read', ['service' => $service]),
                'cleanup_after' => 'snapshot-before', 'only_before' => 'remove-check'],
            'remove-recovered-check' => [...$read('systemd.guest_service.stop', ['service' => $service]),
                'input_from' => $invocation('recover-check'), 'cleanup_after' => 'recover-check', 'only_before' => 'remove-check',
                'when' => ['step' => 'recover-check', 'expect' => (object) [],
                    'expect_one_of' => ['state' => ['finished', 'running', 'failed']]]],
        ];
    }

    /** @param array<array-key,mixed> $snapshot */
    private static function snapshot(array $snapshot, string $branch): bool
    {
        return ($snapshot['state'] ?? null) === 'present' && ($snapshot['branch'] ?? null) === $branch
            && ($snapshot['modified'] ?? null) === 0 && ($snapshot['untracked'] ?? null) === 0
            && ($snapshot['toplevel'] ?? null) === TaskInstanceWorkspace::Root
            && self::oid($snapshot['head'] ?? null) && self::oid($snapshot['head_tree'] ?? null);
    }

    private static function oid(mixed $value): bool
    {
        return is_string($value) && preg_match('/\A(?:[0-9a-f]{40}|[0-9a-f]{64})\z/D', $value) === 1;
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
        $before = $receipt('snapshot-before');
        $after = $receipt('snapshot-after');
        $launch = $receipt('launch-check');
        $observed = $receipt('observe-check');
        $removed = $receipt('remove-check');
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
        $branch = data_get($operation->input, 'workspace.branch');
        $valid = $status === 'succeeded' && is_string($branch) && $before !== null && $after !== null
            && self::snapshot($before, $branch) && self::snapshot($after, $branch)
            && $before['head'] === $after['head'] && $before['head_tree'] === $after['head_tree']
            && is_string($invocation = $launch['invocation'] ?? null)
            && ($observed['invocation'] ?? null) === $invocation && ($removed['invocation'] ?? null) === $invocation
            && ($removed['state'] ?? null) === 'removed'
            && ($observed['state'] ?? null) === 'finished' && ($observed['exit_code'] ?? null) === 0;
        if (! $valid) {
            return [...$times, 'status' => 'failed', 'result' => [...$base,
                'error_code' => data_get($state, 'timed_out') === true ? 'operation.timed_out' : 'tasks.repository_execution_unknown']];
        }

        return [...$times, 'status' => 'succeeded', 'result' => [...$base,
            'outcome' => 'passed', 'head_before' => $before['head'], 'tree_before' => $before['head_tree'],
            'head' => $after['head'], 'tree' => $after['head_tree'], 'commit' => null, 'ci' => null,
            'exit_code' => 0, 'changed_paths' => [], 'output' => 'Task check PASSED', 'failed_step' => null,
            'subtask_start_commit' => $operation->input['base'] ?: $before['head'], 'parts' => null,
            'handed_off_head' => $before['head'], 'handed_off_tree' => $before['head_tree'],
            'evidence' => null, 'deliverables' => [],
        ]];
    }
}
