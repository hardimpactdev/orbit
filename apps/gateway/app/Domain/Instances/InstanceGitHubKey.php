<?php

declare(strict_types=1);

namespace App\Domain\Instances;

use App\Models\InstanceRuntime;

/**
 * A development container's own key for the public GitHub read token (docs/reference/development-containers.md#github-read-token):
 * every clone, a task copy or a dev Instance, gets one in its model environment at its create, clone and migrate. A default runs no agent
 * and gets none. It opens only that one route; a task copy's copy key stays
 * apart. The Gateway keeps only its SHA-256 hash on the runtime, a new key replaces the hash, and the container's destroy deletes the
 * runtime and the key with it.
 */
final readonly class InstanceGitHubKey
{
    /** The path in the container under the forwarder's origin; the forwarder sends `/token` under it to `/api/v1/github/token`. */
    public const string Path = '/orbit/v1/github';

    public static function mint(InstanceRuntime $runtime): string
    {
        $key = bin2hex(random_bytes(32));
        $runtime->forceFill(['github_key_hash' => hash('sha256', $key)])->save();

        return $key;
    }

    /** The runtime whose container holds this key, or null. */
    public static function runtime(?string $key): ?InstanceRuntime
    {
        if ($key === null || preg_match('/\A[0-9a-f]{64}\z/', $key) !== 1) {
            return null;
        }

        return InstanceRuntime::query()->where('github_key_hash', hash('sha256', $key))->first();
    }
}
