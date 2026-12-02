<?php

declare(strict_types=1);

namespace App\Domain\Projects;

use App\Domain\GitHub\GitHubRepository;
use App\Models\Operation;

final readonly class ProjectRustObservation
{
    /**
     * @param  array<string, mixed>  $data
     * @param  array<string, mixed>  $result
     */
    public function handoff(Operation $operation, array $data, array $result): bool
    {
        if (($result['requests'] ?? null) !== [] || ($result['resume_group_ids'] ?? null) !== []
            || ! $this->withoutIndex($data['native_run']['jobs'] ?? [])) {
            return false;
        }
        $project = $operation->input['project'];
        $repository = GitHubRepository::fromOrigin($project['repository']);
        $readings = [];
        foreach ($result['observations'] ?? [] as $observation) {
            $url = $observation['url'] ?? null;
            $state = $observation['state'] ?? null;
            $head = $observation['head'] ?? null;
            $number = is_string($url) ? $repository?->pullRequestNumber($url) : null;
            if ($number === null || ! in_array($state, ['open', 'closed', 'merged'], true)
                || ! is_string($head) || preg_match('/\A[0-9a-f]{40,64}\z/D', $head) !== 1) {
                return false;
            }
            $reading = ['number' => $number, 'url' => $url, 'state' => strtoupper($state), 'headRefOid' => $head];
            if (isset($readings[$url]) && $readings[$url] !== $reading) {
                return false;
            }
            $readings[$url] = $reading;
        }
        if (array_keys($readings) !== $operation->input['pr_urls']) {
            return false;
        }

        return app(ProjectRustSettlement::class)->completed($operation, $data, 'project_observe', [
            'project' => $project, 'readings' => array_values($readings), 'findings' => ['status' => 'no_index'],
        ]);
    }

    /** @param list<array<string, mixed>> $jobs */
    private function withoutIndex(array $jobs): bool
    {
        foreach ($jobs as $job) {
            if (($job['name'] ?? null) !== 'observe') {
                continue;
            }
            foreach ($job['steps'] ?? [] as $step) {
                if (($step['name'] ?? null) !== 'Read the watched PRs' || ($step['status'] ?? null) !== 'succeeded') {
                    continue;
                }
                $evidence = $step['outputs']['evidence'] ?? null;

                return is_array($evidence) && array_key_exists('previous_index', $evidence) && $evidence['previous_index'] === null;
            }
        }

        return false;
    }
}
