<?php

declare(strict_types=1);

namespace App\Domain\Projects;

use App\Domain\GitHub\GitHubRepository;
use App\Domain\Tasks\TaskRustMaintenance;
use App\Models\Operation;
use App\Support\ValidatedData;
use Illuminate\Support\Arr;
use Illuminate\Support\Str;

final readonly class ProjectRustObservation
{
    /**
     * @param  array<string, mixed>  $data
     * @param  array<string, mixed>  $result
     */
    public function handoff(Operation $operation, array $data, array $result): bool
    {
        $findings = $result['findings_refresh'] ?? null;
        if (($result['requests'] ?? null) !== [] || ($result['resume_group_ids'] ?? null) !== []
            || ! is_array($findings) || ! $this->qualified(ValidatedData::object($findings))) {
            return false;
        }
        $project = ValidatedData::object($operation->input['project']);
        $repository = GitHubRepository::fromOrigin(ValidatedData::string($project['repository']));
        $readings = [];
        $observations = array_map(ValidatedData::object(...), array_values(Arr::array($result, 'observations', [])));
        foreach ($observations as $observation) {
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

        $plans = TaskRustMaintenance::plans($operation, $observations);
        if ($plans === null) {
            return false;
        }

        return app(ProjectRustSettlement::class)->completed($operation, $data, 'project_observe', [
            'project' => $project, 'readings' => array_values($readings), 'findings' => $findings, 'maintenance_finishes' => $plans,
        ]);
    }

    /** @param array<string, mixed> $findings */
    private function qualified(array $findings): bool
    {
        return match ($findings['status'] ?? null) {
            'no_index' => count($findings) === 1,
            'refreshed' => count($findings) === 2 && is_string($findings['revision'] ?? null) && Str::isUuid($findings['revision']),
            default => false,
        };
    }
}
