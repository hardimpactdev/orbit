<?php

declare(strict_types=1);

namespace App\Domain\ConnServer;

use App\Domain\Engine\EngineRun;
use App\Domain\Operations\DirectOperation;
use App\Domain\Operations\DirectOperationProjection;
use App\Domain\Operations\DirectOperationReceiptProjection;
use App\Models\Operation;
use App\Models\OperationEngineStep;
use App\Models\Tool;
use App\Support\ValidatedData;
use Illuminate\Support\Facades\DB;
use RuntimeException;

/**
 * Records the rollout's one report: the version, whether it was a dry run, and each Node's outcome (`updated`, `checked`, `held`,
 * `failed` or `not_reached`). A failed run keeps its `conn_server.*` code. Nothing is retried.
 */
final readonly class ConnServerRolloutProjection implements DirectOperationProjection, DirectOperationReceiptProjection
{
    public function __construct(private DirectOperation $direct) {}

    public function input(Operation $operation): array
    {
        return ['intent' => ValidatedData::object($operation->input['intent']), 'execution_secrets' => []];
    }

    public function applyReceipt(Operation $operation): void
    {
        $engine = ValidatedData::object($operation->state['engine'] ?? []);
        $outcome = ValidatedData::object($engine['receipt_outcome'] ?? []);
        $intent = ValidatedData::object($operation->input['intent'] ?? []);
        $status = $outcome['status'] ?? null;
        $members = $intent['nodes'] ?? null;
        if ($operation->kind !== ConnServerRollout::Kind || ($intent['dry_run'] ?? null) !== true
            || ! is_array($members) || ! array_is_list($members)
            || ! in_array($status, ['succeeded', 'failed', 'cancelled'], true)
            || ! is_int($engine['started_ms'] ?? null) || ! is_int($engine['finished_ms'] ?? null)) {
            throw new RuntimeException('engine.conn_rollout_outcome_invalid');
        }

        $steps = OperationEngineStep::query()->where('operation_id', $operation->id)->orderBy('id')->get()->groupBy('node_id');
        $nodes = [];
        foreach ($members as $member) {
            $id = ValidatedData::integer(ValidatedData::object($member)['node_id'] ?? null);
            $local = $steps->get($id, collect())->keyBy('name');
            $failed = $local->firstWhere('status', 'failed');
            $health = $local->get($id.'-health');
            if ($failed === null && $local->get($id.'-verify-absence')?->status === 'done'
                && $health?->status === 'done' && is_string($health->output)) {
                $nodes[] = ['node_id' => $id, 'outcome' => 'checked', 'observed_version' => $health->output];

                continue;
            }

            if ($local->get($id.'-current')?->sends === 0) {
                $nodes[] = ['node_id' => $id, 'outcome' => 'not_reached'];

                continue;
            }

            $reason = in_array($failed?->error_code, ['conn_server.hash_mismatch', 'file.download_digest_mismatch'], true) ? 'conn_server.hash_mismatch' : match ($failed?->name) {
                $id.'-current' => 'conn_server.not_installed',
                $id.'-unit', $id.'-archive' => 'conn_server.layout_mismatch',
                $id.'-health' => 'conn_server.health_unreachable',
                default => 'conn_server.step_failed',
            };
            $nodes[] = ['node_id' => $id, 'outcome' => 'failed', 'reason' => $reason, 'rolled_back' => false];
        }

        if ($status === 'succeeded' && array_column($nodes, 'outcome') !== array_fill(0, count($nodes), 'checked')) {
            throw new RuntimeException('engine.conn_rollout_outcome_invalid');
        }

        $code = match ($status) {
            'succeeded' => null,
            'failed' => ($outcome['timed_out'] ?? false) ? 'conn_server.rollout_failed' : 'conn_server.node_failed',
            default => 'conn_server.rollout_failed',
        };
        $this->apply($operation, [
            ...(new EngineRun($operation->id, [], $engine['started_ms'], $engine['finished_ms']))->times(),
            'status' => $status,
            'result' => ['version' => $intent['version'], 'dry_run' => true, 'nodes' => $nodes, 'error_code' => $code],
        ]);
    }

    public function apply(Operation $operation, array $data): Operation
    {
        $raw = is_array($data['result'] ?? null) ? $data['result'] : [];
        $code = $raw['error_code'] ?? null;
        if (ValidatedData::string($data['status']) !== 'succeeded') {
            $data['error_code'] = is_string($code) && preg_match('/\Aconn_server\.[a-z_]{1,80}\z/D', $code) === 1 ? $code : 'conn_server.rollout_failed';
        }
        $result = array_intersect_key($raw, array_flip(['version', 'dry_run', 'nodes', 'error_code']));

        return DB::transaction(function () use ($operation, $data, $result): Operation {
            $operation = Operation::query()->lockForUpdate()->findOrFail($operation->id);
            $terminal = $operation->status->terminal();
            $operation = $this->direct->project($operation, $data, $result);
            $intent = ValidatedData::object($operation->input['intent']);
            if ($terminal || ! $operation->status->terminal() || ($intent['withdraw'] ?? false) === true
                || ($result['dry_run'] ?? null) !== ($intent['dry_run'] ?? null)
                || ($result['version'] ?? null) !== ($intent['version'] ?? null) || ! is_string($intent['version'] ?? null)) {
                return $operation;
            }
            $admitted = [];
            foreach (is_array($intent['nodes'] ?? null) ? $intent['nodes'] : [] as $node) {
                if (is_array($node) && is_int($node['tool_id'] ?? null) && is_int($node['node_id'] ?? null)) {
                    $admitted[$node['node_id']] = $node['tool_id'];
                }
            }
            foreach (is_array($result['nodes'] ?? null) ? $result['nodes'] : [] as $observation) {
                if (! is_array($observation) || ! is_int($observation['node_id'] ?? null) || ! isset($admitted[$observation['node_id']])) {
                    continue;
                }
                $observed = $observation['observed_version'] ?? null;
                $verified = match ($observation['outcome'] ?? null) {
                    'updated' => $intent['dry_run'] === false && $observed === $intent['version'],
                    'checked' => $intent['dry_run'] === true,
                    'held' => true,
                    'failed' => $intent['dry_run'] === false && ($observation['rolled_back'] ?? null) === true,
                    default => false,
                };
                if ($verified && is_string($observed) && preg_match('/\A[0-9][0-9A-Za-z.+-]{0,254}\z/D', $observed) === 1) {
                    Tool::query()->whereKey($admitted[$observation['node_id']])->where('node_id', $observation['node_id'])->update(['installed_version' => $observed]);
                }
            }

            return $operation;
        });
    }
}
