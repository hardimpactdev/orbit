<?php

declare(strict_types=1);

namespace App\Domain\Instances;

use App\Domain\GitHub\GitHubAppStore;
use App\Domain\GitHub\GitHubRepository;
use App\Domain\GitHub\GitHubTokenGrant;
use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\GitHub\HttpGitHubApi;
use Illuminate\Contracts\Cache\Factory;
use Illuminate\Contracts\Encryption\StringEncrypter;
use Illuminate\Support\Facades\Config;

/**
 * The GitHub read token that development containers give Composer (docs/reference/development-containers.md#github-read-token), so
 * they stop spending their Node's shared unauthenticated api.github.com budget. It is an installation token of Orbit's GitHub App with
 * only `metadata: read`, scoped to one repository that GitHub confirms public (`orbit.github_public_read.repository`): it reads only
 * public data, which any GitHub token reads, at the App's rate limit. Every container shares one token for
 * {@see self::CacheSeconds} seconds, so each answer has at least 45 of its 60 minutes left.
 */
final readonly class PublicGitHubReadToken
{
    public const int CacheSeconds = 900;

    private const string CacheKey = 'instances:github-public-read-token';

    public function __construct(
        private GitHubAppStore $store,
        private HttpGitHubApi $github,
        private Factory $caches,
        private StringEncrypter $encrypter,
    ) {}

    /** @return array{token: string, expires_at: string} */
    public function issue(): array
    {
        $cache = $this->caches->store();
        $cached = $cache->get(self::CacheKey);
        if (is_array($cached) && is_string($cached['token'] ?? null) && is_string($cached['expires_at'] ?? null)) {
            try {
                return ['token' => $this->encrypter->decryptString($cached['token']), 'expires_at' => $cached['expires_at']];
            } catch (\Throwable) {
                $cache->forget(self::CacheKey);
            }
        }
        $issued = $this->mint();
        $cache->put(self::CacheKey, ['token' => $this->encrypter->encryptString($issued['token']), 'expires_at' => $issued['expires_at']], self::CacheSeconds);

        return $issued;
    }

    /** @return array{token: string, expires_at: string} */
    private function mint(): array
    {
        $repository = GitHubRepository::fromOrigin(Config::string('orbit.github_public_read.repository'));
        $credentials = $this->store->credentials();
        if ($repository === null || $credentials === null) {
            throw new ResourceOperationException('github_token.unconfigured', 'Orbit has no GitHub App or public repository for read tokens.', 503);
        }
        try {
            $public = $this->github->repositoryIsPublic($repository);
        } catch (\Throwable $exception) {
            throw new ResourceOperationException('github_token.unavailable', 'GitHub could not supply a read token.', 503, $exception);
        }
        // Never a token on a private repository: its metadata is not public.
        if (! $public) {
            throw new ResourceOperationException('github_token.unconfigured', 'The repository for read tokens is not public.', 503);
        }
        $token = $this->github->scopedRepositoryToken($credentials, GitHubTokenGrant::from([
            'repository' => $repository->owner.'/'.$repository->name, 'permissions' => ['metadata' => 'read']]));

        return ['token' => $token->reveal(), 'expires_at' => $token->expiresAt];
    }
}
