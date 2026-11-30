<?php

declare(strict_types=1);

use App\Data\Projects\UpdateProjectData;

/** A slug and branch change, as an update in flight before engine_composed recorded it. */
function fingerprintedUpdate(?array $engineComposed = null): UpdateProjectData
{
    return new UpdateProjectData(typeProvided: false, type: null, slugProvided: true, slug: 'shop', repositoryUrlProvided: false, repositoryUrl: null,
        defaultBranchProvided: true, defaultBranch: 'stable', rootProvided: false, root: null, engineComposed: $engineComposed);
}

it('replays an update in flight from the revision before engine_composed: an omitted member keeps its fingerprint', function (): void {
    // The fingerprint the previous revision stored for this request (UpdateProjectData::fingerprint before engine_composed).
    $previous = hash('sha256', json_encode(['code' => null, 'name' => null, 'type' => null, 'slug' => 'shop', 'repository_url' => null,
        'default_branch' => 'stable', 'root' => null, 'task_check' => null, 'source_access' => null, 'task_workspace_routed' => null,
        'review_and_merge' => null, 'merge_check' => null, 'nested_fleet' => null, 'default_auto_deploy' => null, 'task_agents' => [],
        'container_server' => null, 'provided' => [false, true, false, true, false, false, false, false, false, false, false]], JSON_THROW_ON_ERROR));

    expect(fingerprintedUpdate()->fingerprint())->toBe($previous)
        // An explicit clear and a list are other requests than an omission, and than each other.
        ->and(fingerprintedUpdate([])->fingerprint())->not->toBe($previous)
        ->and(fingerprintedUpdate(['instance.create'])->fingerprint())->not->toBe(fingerprintedUpdate([])->fingerprint());
});
