<?php

declare(strict_types=1);

namespace Orbit\Extensions\Conn\Actions;

use App\Domain\Shared\ResourceOperationException;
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

    /**
     * @param  Body  $body
     * @return array{usage: ConnThreadUsage, created: bool}
     */
    public function record(ConnEnvironment $environment, string $threadId, array $body): array
    {
        if ($body['thread_id'] !== $threadId) {
            throw new ResourceOperationException('conn.thread_usage_thread_mismatch', 'The body names another thread than the path.', 422);
        }
        $snapshot = ThreadUsage::snapshot($body['usage']);
        if ($snapshot === null) {
            throw new ResourceOperationException('conn.thread_usage_invalid', 'The usage is not a usage snapshot.', 422);
        }
        $hash = hash('sha256', json_encode(self::canonical($body), JSON_THROW_ON_ERROR));
        $root = $body['root_thread_id'];

        $lock = Cache::lock('conn:thread-usage:'.$environment->id.':'.hash('sha256', $root), 60);
        $lock->block(self::LockWaitSeconds);
        try {
            $result = DB::transaction(function () use ($environment, $threadId, $body, $hash): array {
                $stored = ConnThreadUsage::query()->where('conn_environment_id', $environment->id)->where('thread_id', $threadId)->lockForUpdate()->first();
                if ($stored instanceof ConnThreadUsage && $body['revision'] === $stored->revision && $hash !== $stored->body_hash) {
                    throw new ResourceOperationException('conn.thread_usage_conflict', 'This revision of the thread\'s usage was recorded with another body.', 409, details: [
                        'thread_id' => $threadId, 'revision' => $stored->revision,
                    ]);
                }
                if ($stored instanceof ConnThreadUsage && $body['revision'] <= $stored->revision) {
                    return ['usage' => $stored, 'created' => false];
                }
                $usage = ConnThreadUsage::query()->updateOrCreate(
                    ['conn_environment_id' => $environment->id, 'thread_id' => $threadId],
                    [...array_diff_key($body, ['thread_id' => true]), 'body_hash' => $hash],
                );

                return ['usage' => $usage, 'created' => ! $stored instanceof ConnThreadUsage];
            });
            $this->rollUp($environment, $root);

            return $result;
        } finally {
            $lock->release();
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
            $snapshot = ThreadUsage::snapshot($member->usage);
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
    private function rollUp(ConnEnvironment $environment, string $root): void
    {
        if ($environment->node_id === null) {
            return;
        }
        $members = ConnThreadUsage::query()->where('conn_environment_id', $environment->id)->where('root_thread_id', $root)->get()->keyBy('thread_id');
        $agents = AgentThread::query()->where('node_id', $environment->node_id)->whereIn('external_id', $members->keys()->push($root)->unique()->all())
            ->orderBy('id')->get(['id', 'external_id']);
        $family = null;
        foreach ($agents as $agent) {
            if ($agent->external_id === $root) {
                $family ??= $this->family($environment, $root);
                ThreadUsage::record($agent->id, $family['usage'], $family['revision'], null);

                continue;
            }
            $member = $members->get($agent->external_id);
            $snapshot = $member instanceof ConnThreadUsage ? ThreadUsage::snapshot($member->usage) : null;
            if ($member instanceof ConnThreadUsage && $snapshot !== null) {
                ThreadUsage::record($agent->id, $snapshot, $member->revision, $root);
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
