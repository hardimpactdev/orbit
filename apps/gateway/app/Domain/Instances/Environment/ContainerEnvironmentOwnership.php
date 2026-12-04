<?php

declare(strict_types=1);

namespace App\Domain\Instances\Environment;

use App\Domain\Operations\OperationStatus;
use App\Models\Operation;

/**
 * The keys Orbit provably wrote into a container Instance's `.env`, read from its Operation history: the keys a create wrote (as
 * DevelopmentInstanceCreateProjection records them), the keys a passed clone wrote, and the keys each passed container `env:sync`
 * wrote, added or found unchanged. A container sync removes only these (docs/cli/env/sync.mdx#on-a-container-instance).
 *
 * Before removal existed, a detach recorded every forgotten key as owned, also a line someone wrote by hand before an attach and a
 * detach with no sync between. Such a key is in `environment_owned_keys` but in no write here, so it stays in the file and leaves the
 * owned list at the next passed sync. Operations are never pruned, so the history holds every write.
 */
final readonly class ContainerEnvironmentOwnership
{
    /** The create's failed steps after which it wrote the file (DevelopmentInstanceCreateProjection). */
    private const array CreateWroteAfter = ['setup', 'processes', 'route', 'deploy', 'seed'];

    /** @return list<string> */
    public function proven(int $instanceId): array
    {
        $keys = [];
        $operations = Operation::query()->where('target_type', 'instance')->where('target_id', $instanceId)
            ->whereIn('kind', ['instance.create', 'instance.clone', ContainerConnectionEnvironment::Kind])
            ->whereIn('status', [OperationStatus::Succeeded->value, OperationStatus::Failed->value])
            ->orderBy('id')->get(['id', 'kind', 'status', 'input', 'result', 'failed_step']);
        foreach ($operations as $operation) {
            $result = is_array($operation->result) ? $operation->result : [];
            $succeeded = $operation->status === OperationStatus::Succeeded;
            $environment = is_array($result['environment'] ?? null) ? $result['environment'] : [];
            $found = match ($operation->kind) {
                'instance.create' => $succeeded || in_array($operation->failed_step ?? $result['failed_step'] ?? null, self::CreateWroteAfter, true)
                    ? ($operation->input['environment_keys'] ?? []) : [],
                'instance.clone' => $succeeded ? ($result['environment_keys'] ?? []) : [],
                default => $succeeded ? [...self::list($environment['written'] ?? []), ...self::list($environment['added'] ?? []),
                    ...self::list($environment['unchanged'] ?? [])] : [],
            };
            array_push($keys, ...self::list($found));
        }
        $keys = array_values(array_unique($keys));
        sort($keys, SORT_STRING);

        return $keys;
    }

    /** @return list<string> */
    private static function list(mixed $value): array
    {
        return is_array($value) ? array_values(array_filter($value, is_string(...))) : [];
    }
}
