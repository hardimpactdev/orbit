<?php

declare(strict_types=1);

namespace App\Infrastructure\GatewayReleases;

use App\Domain\GatewayReleases\GatewayReleaseAgent;
use App\Domain\GatewayReleases\GatewayReleaseCommit;
use App\Infrastructure\GitHub\GitHubActionsReader;
use App\Models\Node;
use InvalidArgumentException;

/** Credentialed reads for Rust admission. Returns no GitHub credentials or Operation input. */
final readonly class RustReleaseFacts
{
    public function __construct(
        private GatewayReleaseSource $source,
        private GitHubActionsReader $actions,
        private GatewayReleaseAgent $agent,
    ) {}

    /** @return array<array-key, mixed> */
    public function listing(string $commit): array
    {
        if (! GatewayReleaseCommit::isSha($commit)) {
            throw new InvalidArgumentException('Invalid release revision.');
        }
        $repository = $this->source->repository();
        $path = GitHubActionsReader::repositoryPath($repository);
        $query = http_build_query(['name' => GitHubArtifactWebBuild::artifactName($commit), 'per_page' => 100]);

        return [
            'repository' => $repository->owner.'/'.$repository->name,
            'listing' => $this->actions->json($path.'/actions/artifacts?'.$query, $this->actions->token($repository)),
        ];
    }

    /** @return array<array-key, mixed> */
    public function run(int $id): array
    {
        if ($id < 1) {
            throw new InvalidArgumentException('Invalid workflow run.');
        }
        $repository = $this->source->repository();
        $path = GitHubActionsReader::repositoryPath($repository);

        return $this->actions->json($path.'/actions/runs/'.$id, $this->actions->token($repository));
    }

    /** @return array{manifest: string} */
    public function delivery(string $commit, int $gateway): array
    {
        if (! GatewayReleaseCommit::isSha($commit)) {
            throw new InvalidArgumentException('Invalid release revision.');
        }

        return ['manifest' => $this->agent->fetch($commit, Node::query()->findOrFail($gateway))['manifest']];
    }
}
