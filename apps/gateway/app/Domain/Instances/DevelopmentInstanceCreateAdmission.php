<?php

declare(strict_types=1);

namespace App\Domain\Instances;

use App\Domain\Nodes\RoleName;
use App\Domain\Operations\OperationKinds;
use App\Domain\Operations\OperationStatus;
use App\Domain\Projects\ProjectSourceAccess;
use App\Domain\Proof\ProofCopyHosts;
use App\Domain\Routes\RouteDomain;
use App\Domain\Shared\LifecycleStatus;
use App\Domain\Shared\ResourceOperationException;
use App\Domain\SourceControl\GitBranchName;
use App\Domain\SourceControl\GitRepositoryOrigin;
use App\Domain\SourceControl\ProjectRoot;
use App\Jobs\Instances\RefreshDefaultAgentInstructions;
use App\Models\Instance;
use App\Models\Node;
use App\Models\NodeRole;
use App\Models\Operation;
use App\Models\Project;

/** Read-only create conditions. Host bridge and shared-folder readiness remain in InstanceContainer::reserve(). */
final readonly class DevelopmentInstanceCreateAdmission
{
    public function assertRouteDomain(string $domain): void
    {
        $domain = RouteDomain::validate($domain);
        // The live Node CSR still puts this domain in the common name.
        if (strlen($domain) > 64) {
            throw new ResourceOperationException('route.domain_invalid',
                'The Instance Route domain exceeds the live CSR common-name limit of 64 characters.', 422);
        }
    }

    public function assertSourceAccess(Project $project): void
    {
        if ($project->source_access === ProjectSourceAccess::GhCli) {
            throw new ResourceOperationException('operation.kind_unavailable', 'Native creation requires anonymous or scoped GitHub App repository access.', 503);
        }
    }

    public function assertProject(Project $project, Node $node, bool $taskCopy = false): void
    {
        InstancePlacement::assert($project, $node, $taskCopy);
        $this->assertDefaults($project);
        // A CI-only Node that InstancePlacement let through takes a proof copy without `app-dev`: its `ci-runner` role prepares it.
        ProofCopyHosts::ciOnly($node) ? $this->assertNodeActiveLinux($node) : $this->assertPlacement($node);
        $this->assertSourceProfile($project);
    }

    /** `$agentDigest`: the Project's agent instructions as they render now (RefreshDefaultAgentInstructions::wanted), or null for none to hold. */
    public function readyDefault(Project $project, ?Instance $default, ?string $agentDigest = null): Instance
    {
        $this->assertDefaultExists($project, $default);
        assert($default instanceof Instance);
        $this->assertContainer($project, $default);
        $this->assertActive($default);
        $this->assertSeed($default);
        $this->assertNoSeedInFlight($default);
        $this->assertAgentSeed($default, $agentDigest);

        return $default;
    }

    public function assertDefaultExists(Project $project, ?Instance $default): void
    {
        if ($default === null) {
            $this->missingDefault($project);
        }
    }

    public function assertContainer(Project $project, Instance $default): void
    {
        if ($default->runtime === null) {
            $this->missingDefault($project);
        }
    }

    private function missingDefault(Project $project): never
    {
        throw new ResourceOperationException('instance.default_missing',
            "Project [{$project->slug}] has no default Instance in a container that is active and has a seed snapshot.", 409);
    }

    public function assertActive(Instance $default): void
    {
        if ($default->status !== InstanceState::Active) {
            $this->missingSeed();
        }
    }

    public function assertSeed(Instance $default): void
    {
        if ($default->runtime?->seed_commit === null) {
            $this->missingSeed();
        }
    }

    /**
     * The seed of a default with an inner volume is two snapshots, which a deployment retakes one after the other, also under the same
     * name. A copy that read one half before the retake and the other after it would hold a fleet record over other fleet disks, so a
     * clone of such a default is not admitted while its deployment is open; the refresh waits for an open clone the same way
     * (instance.clone_in_flight). A default without an inner volume, Instance 2454 among them, has a one-snapshot seed and no such wait
     * (docs/reference/development-containers.md#the-seed-pair).
     */
    public function assertNoSeedInFlight(Instance $default): void
    {
        if ($default->runtime?->inner_volume === null) {
            return;
        }
        $open = Operation::query()->where('kind', OperationKinds::InstanceDeploy)->where('target_type', 'instance')
            ->where('target_id', $default->id)->whereNotIn('status', OperationStatus::terminalValues())->exists();
        if ($open) {
            throw new ResourceOperationException('instance.default_seed_in_flight',
                'The Project\'s default is retaking its seed in a deployment; create the clone when that deployment ends.', 409);
        }
    }

    /**
     * A clone copies only a seed whose recorded agent digest, read from that snapshot's own manifest, equals the Project's agent
     * instructions as they render now. Otherwise the refresh is queued at once and the create waits with the retryable seed code
     * (docs/reference/development-containers.md#agent-instructions).
     */
    public function assertAgentSeed(Instance $default, ?string $agentDigest): void
    {
        $recorded = $default->runtime?->seed_agent_digest;
        if ($recorded !== null && ($agentDigest === null || $recorded === $agentDigest)) {
            return;
        }
        // The refusal rolls the admission transaction back: the refresh is queued at once, not after a commit that never comes.
        if ($agentDigest !== null) {
            RefreshDefaultAgentInstructions::dispatch($default->project_id)->beforeCommit();
        }
        throw new ResourceOperationException('instance.default_seed_in_flight',
            'The Project\'s default is bringing its seed to the current agent instructions; create the clone when that refresh ends.', 409);
    }

    private function missingSeed(): never
    {
        throw new ResourceOperationException('instance.default_missing', 'The Project\'s default Instance has no seed snapshot yet: finish its create first.', 409);
    }

    public function assertRuntime(): void
    {
        $this->assertRuntimeContributions();
    }

    public function assertRuntimeContributions(): void
    {
        app(InstanceLifecycleContributions::class)->assertCreateAvailable();
    }

    public function assertModelRoute(): void
    {
        if (! app()->bound(ContainerModelRoute::class)) {
            throw new ResourceOperationException('operation.kind_unavailable', 'A clone needs the model router.', 503);
        }
        app(ContainerModelRoute::class)->assertReady();
    }

    public function assertDefaults(Project $project): void
    {
        if (! is_string($project->default_branch) || ! GitBranchName::isValid($project->default_branch)
            || ! is_string($project->root) || ! ProjectRoot::isValid($project->root, $project->type)) {
            throw new ResourceOperationException('project.source_defaults_incomplete', "App [{$project->slug}] does not have complete source defaults.");
        }
        GitRepositoryOrigin::validate($project->repositoryUrl());
    }

    public function assertPlacement(Node $node): void
    {
        $this->assertProductionPlacement($node);
        $this->assertNodeActiveLinux($node);
        $this->assertAppDevRole($node);
    }

    public function assertProductionPlacement(Node $node): void
    {
        if ($node->roles->contains(static fn (NodeRole $role): bool => $role->role === RoleName::AppProd && $role->status === LifecycleStatus::Active)) {
            throw new ResourceOperationException('instance.candidate_required', 'Production Instances require instance:clone.', 409);
        }
    }

    public function assertNodeActiveLinux(Node $node): void
    {
        if ($node->status !== LifecycleStatus::Active || $node->platform !== 'linux') {
            throw new ResourceOperationException('instance.node_inactive', 'The selected app-dev Node is not active.');
        }
    }

    public function assertAppDevRole(Node $node): void
    {
        if (! $node->roles->contains(static fn (NodeRole $role): bool => $role->role === RoleName::AppDev && $role->status === LifecycleStatus::Active)) {
            throw new ResourceOperationException('instance.node_not_app_dev', 'The selected Node has no active app-dev role.');
        }
    }

    public function assertSourceProfile(Project $project): void
    {
        if ($project->source_profile_error !== null) {
            throw new ResourceOperationException($project->source_profile_error, 'The Project source metadata is invalid or unsupported for a development Instance.', 422);
        }
    }
}
