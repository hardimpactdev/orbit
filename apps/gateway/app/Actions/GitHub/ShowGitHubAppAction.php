<?php

declare(strict_types=1);

namespace App\Actions\GitHub;

use App\Data\GitHub\GitHubAppData;
use App\Domain\GitHub\GitHubAppStore;
use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\GitHub\RustGitHubAppShow;
use Carbon\CarbonImmutable;
use Illuminate\Http\Request;

final readonly class ShowGitHubAppAction
{
    public function __construct(private GitHubAppStore $store, private RustGitHubAppShow $projector) {}

    /** @return array<string, mixed> */
    public function handle(Request $request): array
    {
        $app = $this->store->credentials();
        if ($app === null && $this->store->registration() === null) {
            throw new ResourceOperationException('github.app_missing', 'The Gateway has no GitHub App. Run github:app:install.', 404);
        }

        $socket = config()->string('orbit.rust_github_app_show_socket');
        if ($app === null || $socket === '' || ! $request->isMethod('GET') || ! $request->routeIs('github:app:show')) {
            return GitHubAppData::fromStore($this->store)->toArray();
        }

        $observation = $this->store->observationFor($app->appId);
        $literal = $observation['observed_at'] ?? null;
        $literal = is_string($literal) ? $literal : null;
        $observedAt = $literal === null ? null : CarbonImmutable::parse($literal);
        $cutoff = $literal === null ? null : now()->subMinutes(5);
        $rows = GitHubAppData::installationRows($observation);

        if (RustGitHubAppShow::canonical($rows)) {
            $time = $observedAt === null || $cutoff === null ? null : [
                'literal' => $literal,
                'observed' => RustGitHubAppShow::instant($observedAt),
                'cutoff' => RustGitHubAppShow::instant($cutoff),
            ];

            return $this->projector->project($request, $socket, GitHubAppData::appFields($app), $rows, $time);
        }

        $status = $observedAt === null || $cutoff === null ? 'unknown' : ($observedAt->gt($cutoff) ? 'current' : 'stale');

        return new GitHubAppData($app, $rows, $status, $literal)->toArray();
    }
}
