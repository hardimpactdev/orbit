<?php

declare(strict_types=1);

namespace App\Domain\Instances;

use App\Domain\GitHub\GitHubAppStore;
use App\Domain\GitHub\GitHubRepository;
use App\Domain\GitHub\GitHubTokenGrant;
use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\GitHub\HttpGitHubApi;
use Illuminate\Support\Facades\Config;

/**
 * The GitHub read token that a development container gives `agent`'s Composer (docs/reference/development-containers.md#github-read-token),
 * so it stops spending its Node's shared unauthenticated api.github.com budget. It is an installation token of Orbit's GitHub App with
 * only `metadata: read`, scoped to one repository that GitHub confirms public (`orbit.github_public_read.repository`): it reads only
 * public data, which any GitHub token reads, at the App's rate limit. Each request mints its own token and no other container ever
 * holds it, so a container that revokes its token revokes only its own.
 */
final readonly class PublicGitHubReadToken
{
    public function __construct(
        private GitHubAppStore $store,
        private HttpGitHubApi $github,
    ) {}

    /** @return array{token: string, expires_at: string} */
    public function issue(): array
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
