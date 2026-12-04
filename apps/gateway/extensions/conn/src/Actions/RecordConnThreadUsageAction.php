<?php

declare(strict_types=1);

namespace Orbit\Extensions\Conn\Actions;

use App\Domain\Shared\ResourceOperationException;
use App\Domain\Tasks\ModelCostEstimators;
use App\Domain\Tasks\ThreadUsage;
use App\Models\AgentThread;
use Illuminate\Support\Facades\Cache;
use Illuminate\Support\Facades\DB;
use Orbit\Extensions\Conn\Models\ConnEnvironment;
use Orbit\Extensions\Conn\Models\ConnThreadUsage;

/**
 * Stores a Conn thread's usage snapshot and rolls its family up onto the task agent threads (docs/reference/conn.md#thread-usage).
 *
 * A thread's row takes a higher revision; a lower one, or the same body again, changes nothing, and the same revision with another body
 * is a conflict. Every push then recomputes the family total from the stored rows, one recompute per root at a time, so children that
 * arrive before their root, and an agent thread that links to a Conn thread later, still get it. The family revision is the sum of the
 * members' revisions. On the environment's Node, the agent thread of the root takes the family total and the agent thread of a child
 * only its own row.
 *
 * @phpstan-import-type Snapshot from ThreadUsage
 *
 * @phpstan-type Body array{thread_id: string, parent_thread_id: string|null, root_thread_id: string, revision: int, driver: string|null,
 *     provider_instance_id: string|null, model: string|null, usage: array<string, mixed>}
 */
final readonly class RecordConnThreadUsageAction
{
    /** How long a push waits for another push of the same family to finish its recompute. */
    private const int LockWaitSeconds = 10;

    public function __construct(private ModelCostEstimators $estimators) {}

    /**
     * @param  Body  $body
     * @return array{usage: ConnThreadUsage, created: bool, family: array{root_thread_id: string, revision: int, threads: int, usage: Snapshot}}
     */
    public function record(ConnEnvironment $environment, string $threadId, array $body): array
    {
        if ($body['thread_id'] !== $threadId) {
            throw new ResourceOperationException('conn.thread_usage_thread_mismatch', 'The body names another thread than the path.', 422);
        }
        $snapshot = ThreadUsage::snapshot(ThreadUsage::forJson($body['usage']));
        if ($snapshot === null) {
            throw new ResourceOperationException('conn.thread_usage_invalid', 'The usage is not a usage snapshot.', 422);
        }
        $hash = hash('sha256', json_encode(self::canonical($body), JSON_THROW_ON_ERROR));
        $root = $body['root_thread_id'];

        $existingRoot = ConnThreadUsage::query()->where('conn_environment_id', $environment->id)->where('thread_id', $threadId)->value('root_thread_id');
        $rootsToLock = array_values(array_unique(array_filter([$root, is_string($existingRoot) ? $existingRoot : null])));
        sort($rootsToLock, SORT_STRING);

        $locks = [];
        try {
            foreach ($rootsToLock as $lockRoot) {
                $lock = Cache::lock('conn:thread-usage:'.$environment->id.':'.hash('sha256', $lockRoot), 60);
                $lock->block(self::LockWaitSeconds);
                $locks[] = $lock;
            }

            return DB::transaction(function () use ($environment, $threadId, $body, $hash, $root, $snapshot): array {
                $stored = ConnThreadUsage::query()->where('conn_environment_id', $environment->id)->where('thread_id', $threadId)->lockForUpdate()->first();
                if ($stored instanceof ConnThreadUsage && $body['revision'] === $stored->revision && $hash !== $stored->body_hash) {
                    throw new ResourceOperationException('conn.thread_usage_conflict', 'This revision of the thread\'s usage was recorded with another body.', 409, details: [
                        'thread_id' => $threadId, 'revision' => $stored->revision,
                    ]);
                }
                if ($stored instanceof ConnThreadUsage && $body['revision'] <= $stored->revision) {
                    return ['usage' => $stored, 'created' => false, 'family' => $this->family($environment, $stored->root_thread_id)];
                }
                $pricedAt = now()->utc()->startOfSecond();
                $estimated = ThreadUsage::estimate($snapshot, $body['model'], $this->estimators, $pricedAt);
                $storedUsage = ThreadUsage::forJson($body['usage']);
                if ($snapshot['cost_usd'] === null && $estimated['cost_usd'] !== null) {
                    $storedUsage['cost_usd'] = $estimated['cost_usd'];
                }
                if ($estimated['by_model'] !== null && array_key_exists('by_model', $storedUsage) && $storedUsage['by_model'] instanceof \stdClass) {
                    foreach ($estimated['by_model'] as $modelName => $entry) {
                        $prop = (string) $modelName;
                        if (property_exists($storedUsage['by_model'], $prop)
                            && $storedUsage['by_model']->{$prop} instanceof \stdClass
                            && $entry['cost_usd'] !== null) {
                            $storedUsage['by_model']->{$prop}->cost_usd = $entry['cost_usd'];
                        }
                    }
                }
                $previousRoot = $stored instanceof ConnThreadUsage && $stored->root_thread_id !== $root ? $stored->root_thread_id : null;
                $usage = $stored instanceof ConnThreadUsage
                    ? $stored
                    : new ConnThreadUsage(['conn_environment_id' => $environment->id, 'thread_id' => $threadId]);
                $usage->fill([...array_diff_key($body, ['thread_id' => true]), 'usage' => $storedUsage, 'body_hash' => $hash]);
                $usage->timestamps = false;
                if (! $usage->exists) {
                    $usage->created_at = $pricedAt;
                }
                $usage->updated_at = $pricedAt;
                $usage->save();
                $membershipChanged = $previousRoot !== null;
                $this->rollUp($environment, $root, $membershipChanged);
                if ($previousRoot !== null) {
                    $this->rollUp($environment, $previousRoot, true);
                }

                return ['usage' => $usage, 'created' => ! $stored instanceof ConnThreadUsage, 'family' => $this->family($environment, $usage->root_thread_id)];
            });
        } finally {
            foreach (array_reverse($locks) as $lock) {
                $lock->release();
            }
        }
    }

    /**
     * Applies any already-stored Conn usage on the thread's Node to a newly created or newly linked agent thread.
     */
    public function applyStoredToAgentThread(AgentThread $thread): void
    {
        if ($thread->node_id === null || $thread->external_id === '' || $thread->isPending()) {
            return;
        }
        $envIds = ConnEnvironment::query()->where('node_id', $thread->node_id)->pluck('id');
        if ($envIds->isEmpty()) {
            return;
        }
        // A thread's own stored row is authoritative for whether it is a child or a root.
        $ownRow = ConnThreadUsage::query()->whereIn('conn_environment_id', $envIds)->where('thread_id', $thread->external_id)->first();
        if ($ownRow instanceof ConnThreadUsage && $ownRow->root_thread_id !== $thread->external_id) {
            $snapshot = ThreadUsage::snapshot($ownRow->decodedUsage());
            if ($snapshot !== null) {
                ThreadUsage::record($thread->id, $snapshot, $ownRow->revision, $ownRow->root_thread_id);
            }

            return;
        }
        $rootRow = $ownRow ?? ConnThreadUsage::query()->whereIn('conn_environment_id', $envIds)->where('root_thread_id', $thread->external_id)->first();
        if ($rootRow instanceof ConnThreadUsage) {
            $environment = ConnEnvironment::query()->find($rootRow->conn_environment_id);
            if ($environment instanceof ConnEnvironment) {
                $family = $this->family($environment, $thread->external_id);
                ThreadUsage::record($thread->id, $family['usage'], $family['revision'], null);
            }
        }
    }

    /**
     * The family of a root on an environment: its stored rows, its revision, and its total.
     *
     * @return array{root_thread_id: string, revision: int, threads: int, usage: Snapshot}
     */
    public function family(ConnEnvironment $environment, string $root): array
    {
        $members = ConnThreadUsage::query()->where('conn_environment_id', $environment->id)->where('root_thread_id', $root)->orderBy('id')->get();
        $snapshots = [];
        $revision = 0;
        foreach ($members as $member) {
            $revision += $member->revision;
            $snapshot = ThreadUsage::snapshot($member->decodedUsage());
            if ($snapshot !== null) {
                $snapshots[] = $snapshot;
            }
        }

        return [
            'root_thread_id' => $root,
            'revision' => $revision,
            'threads' => $members->count(),
            'usage' => ThreadUsage::family($snapshots),
        ];
    }

    /** Puts the family total on the root's agent thread and each child's own row on its agent thread, on the environment's Node. */
    private function rollUp(ConnEnvironment $environment, string $root, bool $membershipChanged = false): void
    {
        if ($environment->node_id === null) {
            return;
        }
        $members = ConnThreadUsage::query()->where('conn_environment_id', $environment->id)->where('root_thread_id', $root)->get()->keyBy('thread_id');
        if ($members->isEmpty()) {
            if ($membershipChanged) {
                $rootOwnRow = ConnThreadUsage::query()->where('conn_environment_id', $environment->id)->where('thread_id', $root)->first();
                $emptiedAgents = AgentThread::query()->where('node_id', $environment->node_id)->where('external_id', $root)->orderBy('id')->get(['id']);
                foreach ($emptiedAgents as $agent) {
                    if ($rootOwnRow instanceof ConnThreadUsage && $rootOwnRow->root_thread_id !== $root) {
                        $snapshot = ThreadUsage::snapshot($rootOwnRow->decodedUsage());
                        if ($snapshot !== null) {
                            ThreadUsage::record($agent->id, $snapshot, $rootOwnRow->revision, $rootOwnRow->root_thread_id, force: true);
                        }
                    } else {
                        ThreadUsage::clear($agent->id);
                    }
                }
            }

            return;
        }
        // If `$root` itself now belongs to another family as a child, do not overwrite its agent thread with old descendants.
        $rootOwnRow = ConnThreadUsage::query()->where('conn_environment_id', $environment->id)->where('thread_id', $root)->first();
        $rootIsNowChild = $rootOwnRow instanceof ConnThreadUsage && $rootOwnRow->root_thread_id !== $root;

        $agents = AgentThread::query()->where('node_id', $environment->node_id)->whereIn('external_id', $members->keys()->push($root)->unique()->all())
            ->orderBy('id')->get(['id', 'external_id']);
        $family = null;
        foreach ($agents as $agent) {
            if ($agent->external_id === $root) {
                if ($rootIsNowChild) {
                    continue;
                }
                $family ??= $this->family($environment, $root);
                ThreadUsage::record($agent->id, $family['usage'], $family['revision'], null, force: $membershipChanged);

                continue;
            }
            $member = $members->get($agent->external_id);
            $snapshot = $member instanceof ConnThreadUsage ? ThreadUsage::snapshot($member->decodedUsage()) : null;
            if ($member instanceof ConnThreadUsage && $snapshot !== null) {
                ThreadUsage::record($agent->id, $snapshot, $member->revision, $root, force: $membershipChanged);
            }
        }
    }

    private static function canonical(mixed $value): mixed
    {
        if (! is_array($value)) {
            return $value;
        }
        if (! array_is_list($value)) {
            ksort($value);
        }

        return array_map(self::canonical(...), $value);
    }
}
