<?php

declare(strict_types=1);

namespace App\Domain\Tasks;

use App\Models\AgentThread;
use DateTimeInterface;
use Illuminate\Support\Facades\DB;

/**
 * The one mapper from an agent thread's usage snapshot to its `agent_threads` columns, for Conn thread usage and for a copy turn's result
 * (docs/reference/conn.md#thread-usage, docs/cli/task/turn.mdx). A snapshot counts input with its cache: `input_tokens` includes
 * `cached_input_tokens`. The thread's `input_tokens` column excludes the cache, as task insights read it, so the mapper subtracts it.
 * A count that no snapshot reports stays null, never 0; an unsent cost stays null.
 *
 * @phpstan-type ModelUsage array<string, int|float|null>
 * @phpstan-type Snapshot array{tokens: int, input_tokens: int, cached_input_tokens: int, output_tokens: int, model_calls: int,
 *     cache_creation_tokens: ?int, reasoning_tokens: ?int, peak_context_tokens: ?int, tool_uses: ?int, turn_count: ?int, duration_ms: ?int,
 *     cost_usd: ?float, by_model: array<string, ModelUsage>|null}
 */
final readonly class ThreadUsage
{
    /** The counts every snapshot holds. */
    public const array Required = ['tokens', 'input_tokens', 'cached_input_tokens', 'output_tokens', 'model_calls'];

    /** The counts a snapshot may leave out or send as null when unknown. */
    public const array Optional = ['cache_creation_tokens', 'reasoning_tokens', 'peak_context_tokens', 'tool_uses', 'turn_count', 'duration_ms'];

    /** The counts of one model's entry in `by_model`, each optional. */
    public const array ModelCounts = [
        'tokens',
        'input_tokens',
        'cached_input_tokens',
        'cache_creation_tokens',
        'output_tokens',
        'reasoning_tokens',
        'peak_context_tokens',
        'model_calls',
        'tool_uses',
        'turn_count',
        'duration_ms',
    ];

    /**
     * The snapshot's known fields, or null when it is not a usage snapshot: a required count missing or not a non-negative integer, or a
     * cached input larger than the input that includes it.
     *
     * @return Snapshot|null
     */
    public static function snapshot(mixed $usage): ?array
    {
        if (! is_array($usage)) {
            return null;
        }
        $snapshot = [];
        foreach (self::Required as $key) {
            if (! self::isCount($usage[$key] ?? null)) {
                return null;
            }
            $snapshot[$key] = $usage[$key];
        }
        foreach (self::Optional as $key) {
            $count = $usage[$key] ?? null;
            if ($count !== null && ! self::isCount($count)) {
                return null;
            }
            $snapshot[$key] = $count;
        }
        $cost = self::cost($usage['cost_usd'] ?? null);
        $models = self::models($usage['by_model'] ?? null);
        if ($cost === false || $models === false || $snapshot['cached_input_tokens'] > $snapshot['input_tokens']) {
            return null;
        }

        /** @var Snapshot */
        return [...$snapshot, 'cost_usd' => $cost, 'by_model' => $models];
    }

    /**
     * The usage of a thread family: the sum of its members' snapshots. The peak context is the largest member's. A count no member reports
     * stays null; the cost is null when a member with tokens sent none.
     *
     * @param  list<Snapshot>  $members
     * @return Snapshot
     */
    public static function family(array $members): array
    {
        $family = [];
        foreach ([...self::Required, ...self::Optional] as $key) {
            $known = array_values(array_filter(array_column($members, $key), static fn (mixed $count): bool => $count !== null));
            $family[$key] = $known === [] ? (in_array($key, self::Required, true) ? 0 : null)
                : ($key === 'peak_context_tokens' ? max($known) : array_sum($known));
        }
        $cost = 0.0;
        $anyKnownCost = false;
        foreach ($members as $member) {
            if ($member['cost_usd'] !== null) {
                $anyKnownCost = true;
                if ($cost !== null) {
                    $cost += $member['cost_usd'];
                }
            } elseif (self::hasSnapshotUsage($member)) {
                $cost = null;
            }
        }
        if (! $anyKnownCost) {
            $cost = null;
        }
        $models = null;
        foreach ($members as $member) {
            if ($member['by_model'] !== null) {
                $models ??= [];
                foreach ($member['by_model'] as $model => $entry) {
                    $models[$model] = self::addModel($models[$model] ?? null, $entry);
                }
            }
        }

        /** @var Snapshot */
        return [...$family, 'cost_usd' => $cost, 'by_model' => $models];
    }

    /**
     * The `agent_threads` columns of a snapshot. Input, also each model's, becomes cache-exclusive.
     *
     * @param  Snapshot  $snapshot
     * @return array<string, mixed>
     */
    public static function columns(array $snapshot): array
    {
        return [
            'tokens' => $snapshot['tokens'],
            'input_tokens' => $snapshot['input_tokens'] - $snapshot['cached_input_tokens'],
            'cached_input_tokens' => $snapshot['cached_input_tokens'],
            'cache_creation_tokens' => $snapshot['cache_creation_tokens'],
            'output_tokens' => $snapshot['output_tokens'],
            'reasoning_tokens' => $snapshot['reasoning_tokens'],
            'model_calls' => $snapshot['model_calls'],
            'peak_context_tokens' => $snapshot['peak_context_tokens'],
            'tool_uses' => $snapshot['tool_uses'],
            'duration_ms' => $snapshot['duration_ms'],
            'cost_usd' => $snapshot['cost_usd'],
            'by_model' => $snapshot['by_model'] === null ? null : array_map(static fn (array $entry): array => is_int($entry['input_tokens'] ?? null) && is_int($entry['cached_input_tokens'] ?? null)
                ? [...$entry, 'input_tokens' => max(0, $entry['input_tokens'] - $entry['cached_input_tokens'])] : $entry, $snapshot['by_model']),
        ];
    }

    /**
     * Fills missing `cost_usd` on a snapshot (and its `by_model` entries) using the contributed {@see ModelCostEstimator}s at `$at`.
     * Keeps any provider-supplied cost, including 0. Returns null for `cost_usd` whenever any used model has no price in effect,
     * required splits are missing, or cache counts exceed input.
     *
     * @param  Snapshot  $snapshot
     * @return Snapshot
     */
    public static function estimate(array $snapshot, ?string $model, ModelCostEstimators $estimators, DateTimeInterface $at): array
    {
        if ($snapshot['cost_usd'] !== null) {
            return $snapshot;
        }
        if ($snapshot['by_model'] !== null && $snapshot['by_model'] !== []) {
            $byModel = $snapshot['by_model'];
            $total = 0.0;
            $anyKnown = false;
            $missingCost = false;
            foreach ($byModel as $modelName => $entry) {
                if ($entry['cost_usd'] !== null) {
                    $total += (float) $entry['cost_usd'];
                    $anyKnown = true;

                    continue;
                }
                if (! self::hasModelUsage($entry)) {
                    continue;
                }
                $estimated = $estimators->estimate(
                    (string) $modelName,
                    is_int($entry['input_tokens']) ? $entry['input_tokens'] : null,
                    is_int($entry['cached_input_tokens']) ? $entry['cached_input_tokens'] : null,
                    is_int($entry['cache_creation_tokens']) ? $entry['cache_creation_tokens'] : null,
                    is_int($entry['output_tokens']) ? $entry['output_tokens'] : null,
                    $at,
                );
                if ($estimated === null) {
                    $missingCost = true;
                } else {
                    $byModel[$modelName]['cost_usd'] = $estimated;
                    $total += $estimated;
                    $anyKnown = true;
                }
            }

            return [
                ...$snapshot,
                'cost_usd' => (! $missingCost && $anyKnown) ? $total : null,
                'by_model' => $byModel,
            ];
        }
        if ($model !== null && $model !== '' && self::hasSnapshotUsage($snapshot)) {
            $snapshot['cost_usd'] = $estimators->estimate(
                $model,
                $snapshot['input_tokens'],
                $snapshot['cached_input_tokens'],
                $snapshot['cache_creation_tokens'],
                $snapshot['output_tokens'],
                $at,
            );
        }

        return $snapshot;
    }

    /**
     * The columns a copy turn's `usage` sets on its thread. A family snapshot carries its family `revision` and applies only when that
     * revision is strictly higher than the thread's stored one (so an equal revision never reprices). A legacy usage of five
     * cache-exclusive counts, from an older worker, sets those five. Anything else sets nothing.
     *
     * @return array<string, mixed>
     */
    public static function turn(
        mixed $usage,
        ?int $storedRevision,
        ?string $storedRoot = null,
        ?string $model = null,
        ?ModelCostEstimators $estimators = null,
        ?DateTimeInterface $at = null,
    ): array {
        if ($storedRoot !== null) {
            return [];
        }
        if (is_array($usage) && array_key_exists('revision', $usage)) {
            $revision = $usage['revision'];
            $snapshot = self::snapshot($usage);

            if ($snapshot === null || ! self::isCount($revision) || ($storedRevision !== null && $revision <= $storedRevision)) {
                return [];
            }
            if ($estimators !== null && $at !== null) {
                $snapshot = self::estimate($snapshot, $model, $estimators, $at);
            }

            return [...self::columns($snapshot), 'usage_revision' => $revision];
        }
        if ($storedRevision !== null || ! is_array($usage) || array_diff_key($usage, array_flip(self::Required)) !== []) {
            return [];
        }
        $metrics = [];
        foreach (self::Required as $column) {
            $count = $usage[$column] ?? null;
            if (! self::isCount($count)) {
                return [];
            }
            $metrics[$column] = $count;
        }

        return $metrics;
    }

    /** A usage of a revision applies over a stored revision that is not higher; a thread without one takes any. */
    public static function applies(?int $storedRevision, int $revision): bool
    {
        return $storedRevision === null || $revision >= $storedRevision;
    }

    /**
     * Records a snapshot of a revision on an agent thread, under the thread's row lock, unless its stored revision is higher. `$root` names
     * the Conn root thread whose family total includes this one's usage, or null for a root's own family total. The save refreshes the
     * group's task insights.
     *
     * @param  Snapshot  $snapshot
     */
    public static function record(int $threadId, array $snapshot, int $revision, ?string $root, bool $force = false): void
    {
        DB::transaction(static function () use ($threadId, $snapshot, $revision, $root, $force): void {
            $thread = AgentThread::query()->lockForUpdate()->find($threadId);
            if (! $thread instanceof AgentThread) {
                return;
            }
            $scopeChanged = $root !== null && $thread->usage_root_thread_id !== $root;
            if ($force || $scopeChanged || self::applies($thread->usage_revision, $revision)) {
                $thread->update([...self::columns($snapshot), 'usage_revision' => $revision, 'usage_root_thread_id' => $root]);
            }
        });
    }

    /**
     * All projected usage columns on `agent_threads` cleared to null when a thread's identity changes or its Conn family empties.
     *
     * @return array<string, null>
     */
    public static function emptyColumns(): array
    {
        return [
            'tokens' => null,
            'input_tokens' => null,
            'cached_input_tokens' => null,
            'cache_creation_tokens' => null,
            'output_tokens' => null,
            'reasoning_tokens' => null,
            'model_calls' => null,
            'peak_context_tokens' => null,
            'tool_uses' => null,
            'duration_ms' => null,
            'cost_usd' => null,
            'by_model' => null,
            'usage_revision' => null,
            'usage_root_thread_id' => null,
        ];
    }

    /** Clears Conn-projected usage columns on an agent thread when its family becomes empty, leaving legacy rows untouched. */
    public static function clear(int $threadId): void
    {
        DB::transaction(static function () use ($threadId): void {
            $thread = AgentThread::query()->lockForUpdate()->find($threadId);
            if ($thread instanceof AgentThread && $thread->usage_revision !== null) {
                $thread->update(self::emptyColumns());
            }
        });
    }

    /**
     * Normalizes `by_model` for JSON serialization so empty objects `{}` and numeric model names stay JSON objects, never `[]`.
     *
     * @param  array<string, mixed>  $usage
     * @return array<string, mixed>
     */
    public static function forJson(array $usage): array
    {
        if (! array_key_exists('by_model', $usage) || ! is_array($usage['by_model'])) {
            return $usage;
        }
        $byModel = new \stdClass;
        foreach ($usage['by_model'] as $model => $entry) {
            $key = (string) $model;
            $byModel->{$key} = is_array($entry) && $entry === [] ? new \stdClass : (is_array($entry) ? (object) $entry : $entry);
        }
        $usage['by_model'] = $byModel;

        return $usage;
    }

    /**
     * Walks a JSON-decoded PHP array alongside its object-preserving decode (`json_decode(..., false)`) and restores `by_model` as its
     * raw JSON value (`stdClass` for objects, `array` for lists), leaving all other arrays untouched.
     */
    public static function preserveByModel(mixed $decoded, mixed $raw): mixed
    {
        if (! is_array($decoded)) {
            return $decoded;
        }
        if ($raw instanceof \stdClass) {
            foreach ($decoded as $key => $value) {
                $prop = (string) $key;
                if (! property_exists($raw, $prop)) {
                    continue;
                }
                if ($prop === 'by_model') {
                    $decoded[$key] = $raw->{$prop};
                } elseif (is_array($value)) {
                    $decoded[$key] = self::preserveByModel($value, $raw->{$prop});
                }
            }
        } elseif (is_array($raw)) {
            foreach ($decoded as $key => $value) {
                if (array_key_exists($key, $raw) && is_array($value)) {
                    $decoded[$key] = self::preserveByModel($value, $raw[$key]);
                }
            }
        }

        return $decoded;
    }

    /** @phpstan-assert-if-true int<0, max> $count */
    private static function isCount(mixed $count): bool
    {
        return is_int($count) && $count >= 0;
    }

    private static function cost(mixed $cost): float|false|null
    {
        if ($cost === null) {
            return null;
        }

        return (is_int($cost) || is_float($cost)) && $cost >= 0 ? (float) $cost : false;
    }

    /** @return array<string, ModelUsage>|false|null */
    private static function models(mixed $models): array|false|null
    {
        if ($models === null) {
            return null;
        }
        if ($models instanceof \stdClass) {
            $models = get_object_vars($models);
        } elseif (! is_array($models) || array_is_list($models)) {
            return false;
        }
        $allowed = array_flip([...self::ModelCounts, 'cost_usd']);
        $known = [];
        foreach ($models as $model => $entry) {
            if ($entry instanceof \stdClass) {
                $entry = get_object_vars($entry);
            } elseif (! is_array($entry) || array_is_list($entry)) {
                return false;
            }
            if ((string) $model === '' || array_diff_key($entry, $allowed) !== []) {
                return false;
            }
            $known[(string) $model] = [];
            foreach (self::ModelCounts as $key) {
                $count = $entry[$key] ?? null;
                if ($count !== null && ! self::isCount($count)) {
                    return false;
                }
                $known[(string) $model][$key] = $count;
            }
            $cost = self::cost($entry['cost_usd'] ?? null);
            if ($cost === false) {
                return false;
            }
            $known[(string) $model]['cost_usd'] = $cost;
        }

        return $known;
    }

    /**
     * @param  ModelUsage|null  $sum
     * @param  ModelUsage  $entry
     * @return ModelUsage
     */
    private static function addModel(?array $sum, array $entry): array
    {
        if ($sum === null) {
            return $entry;
        }
        $sumCostUnknown = $sum['cost_usd'] === null && self::hasModelUsage($sum);
        $entryCostUnknown = $entry['cost_usd'] === null && self::hasModelUsage($entry);
        if ($sumCostUnknown || $entryCostUnknown || ($sum['cost_usd'] === null && $entry['cost_usd'] === null)) {
            $cost = null;
        } else {
            $cost = ($sum['cost_usd'] ?? 0.0) + ($entry['cost_usd'] ?? 0.0);
        }
        foreach (self::ModelCounts as $key) {
            if ($key === 'peak_context_tokens') {
                $sum[$key] = $sum[$key] === null || $entry[$key] === null ? ($sum[$key] ?? $entry[$key]) : max($sum[$key], $entry[$key]);
            } else {
                $sum[$key] = $sum[$key] === null || $entry[$key] === null ? ($sum[$key] ?? $entry[$key]) : $sum[$key] + $entry[$key];
            }
        }
        $sum['cost_usd'] = $cost;

        return $sum;
    }

    /** @param  Snapshot  $snapshot */
    private static function hasSnapshotUsage(array $snapshot): bool
    {
        return $snapshot['tokens'] > 0
            || $snapshot['input_tokens'] > 0
            || $snapshot['cached_input_tokens'] > 0
            || ($snapshot['cache_creation_tokens'] ?? 0) > 0
            || $snapshot['output_tokens'] > 0
            || ($snapshot['reasoning_tokens'] ?? 0) > 0;
    }

    /** @param  ModelUsage  $entry */
    private static function hasModelUsage(array $entry): bool
    {
        foreach (['tokens', 'input_tokens', 'cached_input_tokens', 'cache_creation_tokens', 'output_tokens', 'reasoning_tokens'] as $key) {
            if (($entry[$key] ?? 0) > 0) {
                return true;
            }
        }

        return false;
    }
}
