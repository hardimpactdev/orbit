<?php

declare(strict_types=1);

namespace App\Domain\Tools;

use App\Actions\Tools\StartToolOperationAction;
use App\Domain\ConnServer\ConnServerToolManager;
use App\Domain\Operations\OperationRunBudgets;
use App\Domain\Shared\LifecycleStatus;
use App\Domain\Shared\ResourceOperationException;
use App\Http\Requests\Tools\AptRepositoryRules;
use App\Infrastructure\Engine\RustReceiptPlan;
use App\Infrastructure\Logging\GatewayExceptionStatus;
use App\Infrastructure\Swamp\SwampSshExecutionInput;
use App\Infrastructure\Tools\ReleaseToolManager;
use App\Models\AptRepository;
use App\Models\ConnServerNode;
use App\Models\Node;
use App\Models\Operation;
use App\Models\Tool;
use App\Models\ToolManagerRecord;
use App\Support\ValidatedData;
use Illuminate\Database\Eloquent\Collection;
use Illuminate\Database\Eloquent\ModelNotFoundException;
use Illuminate\Support\Facades\DB;

/**
 * Private worker capture for Tool and APT repository admissions.
 * Never commits Operations, emits broadcasts or dispatches jobs.
 */
final readonly class RustToolCapture
{
    public const string OperationIdPlaceholder = '__ORBIT_OP_ID__';

    public function __construct(
        private StartToolOperationAction $tools,
        private ToolConvergeIntent $intent,
        private ToolNodeEligibility $eligibility,
        private SwampSshExecutionInput $ssh,
        private ToolPolicy $policy,
    ) {}

    /**
     * @param  array<string, mixed>  $request
     * @return array<string, mixed>
     */
    public function capture(array $request): array
    {
        $action = ValidatedData::string($request['action'] ?? '');

        DB::beginTransaction();
        try {
            return match ($action) {
                'apt_repository_add' => $this->captureAptRepositoryAdd($request),
                'install' => $this->captureInstall($request),
                'update' => $this->captureUpdate($request),
                'remove' => $this->captureRemove($request),
                'converge' => $this->captureConverge($request),
                default => $this->error(400, 'operation.admission_invalid', 'The worker admission request is invalid.', []),
            };
        } catch (ModelNotFoundException) {
            return $this->error(404, 'http.404', 'Resource not found.', []);
        } catch (ToolOperationException $exception) {
            $details = [
                'step' => $exception->step,
                'outcome' => $exception->outcome->value,
            ];
            if ($exception->toolId !== null) {
                $details['id'] = $exception->toolId;
            }
            if ($exception->adoptionBlock !== null) {
                $details['adoption_block'] = $exception->adoptionBlock;
            }
            if ($exception->agent !== null) {
                $details['agent'] = $exception->agent->toArray();
            }

            return $this->error(
                GatewayExceptionStatus::for($exception),
                $exception->errorCode,
                $exception->getMessage(),
                $details,
            );
        } catch (ResourceOperationException $exception) {
            return $this->error(
                GatewayExceptionStatus::for($exception),
                $exception->errorCode,
                $exception->getMessage(),
                $exception->details,
            );
        } finally {
            DB::rollBack();
        }
    }

    /**
     * @param  array<string, mixed>  $request
     * @return array<string, mixed>
     */
    private function captureAptRepositoryAdd(array $request): array
    {
        $nodeId = ValidatedData::integer($request['node_id'] ?? null);
        $name = ValidatedData::string($request['name'] ?? null);
        $definition = ['name' => $name, ...ValidatedData::object($request['definition'] ?? null)];

        $node = Node::query()->lockForUpdate()->findOrFail($nodeId);
        $this->tools->manager($node, ToolManagerName::Apt->value);
        new AptRepositoryRules()->validate($definition, ToolManagerName::Apt->value);
        $active = $this->policy->active();
        if ($active->mode === 'file') {
            $catalog = $active->repository($name)
                ?? throw new ResourceOperationException('tool.not_in_catalog', 'The apt repository is not in the active Tool catalog.', 409);
            if (! AptRepositories::same($catalog, $definition)) {
                throw new ResourceOperationException('tool.file_override', 'File mode takes the repository definition only from its catalog.', 409);
            }
        }
        $this->intent->assertIdle($node->id, [ToolManagerName::Apt->scope()->value]);
        AptRepositories::assertDistinct($node->id, $definition);
        $record = AptRepository::query()->where('node_id', $node->id)->where('name', $name)->lockForUpdate()->first();
        if ($record !== null && ! AptRepositories::same($record->definition, $definition)) {
            throw new ResourceOperationException('tool.repository_conflict', 'The Node has this repository with another definition: remove it, then add it again.', 409);
        }
        $previous = $record === null ? null : [
            'status' => $record->status->value,
            'error_code' => $record->error_code,
            'operation_id' => $record->operation_id,
        ];
        $plan = $record !== null ? null : app(RustAptRepositoryAdmission::class)->plan($node, $definition, false);
        $owned = $record === null
            ? []
            : Tool::query()->where('apt_repository_id', $record->id)->where('owned', true)->with('manager')->get()
                ->reject->withdrawn()->pluck('package')->sort()->values()->all();

        $repoId = $record?->id;
        $intent = [
            'node_id' => $node->id,
            'user' => $node->user,
            'tools' => [],
            'tools_seconds' => 500,
            'ssh' => $this->ssh->forNode($node),
            'repositories' => [[
                'id' => $repoId,
                'repository' => $definition,
                'repository_packages' => $owned,
            ]],
            'removed_repositories' => [],
        ];
        $input = [
            'manager' => ToolManagerName::Apt->value,
            'repository_id' => $repoId,
            'name' => $name,
            'previous' => $previous,
            'intent' => $intent,
        ];
        $kind = 'tool.apt_repository_add';

        return [
            'ok' => true,
            'kind' => $kind,
            'target_type' => 'node_tools',
            'target_id' => $node->id,
            'node_id' => $node->id,
            'lock_key' => ToolManagerName::Apt->scope()->operationLockKey($node->id),
            'triggered_by' => 'operator',
            'swamp_workflow' => 'operation-tool-converge',
            'input' => $input,
            'rust_plan' => $plan,
            'budget_seconds' => $this->budgetSeconds($kind, $input),
            'record_result' => null,
            'mutations' => [
                'upsert_apt_repo' => [
                    'id' => $repoId,
                    'node_id' => $node->id,
                    'name' => $name,
                    'definition' => $definition,
                    'status' => AptRepositoryStatus::Adding->value,
                    'error_code' => null,
                ],
                'claim_repo_ids' => $repoId !== null ? [$repoId] : [],
            ],
        ];
    }

    /**
     * @param  array<string, mixed>  $request
     * @return array<string, mixed>
     */
    private function captureInstall(array $request): array
    {
        return $this->captureDirect(
            verb: 'install',
            nodeId: ValidatedData::integer($request['node_id'] ?? null),
            managerName: ValidatedData::string($request['manager'] ?? null),
            package: ValidatedData::string($request['package'] ?? null),
            constraint: ValidatedData::nullableString($request['version_constraint'] ?? null),
            selected: null,
            repository: ValidatedData::nullableString($request['repository'] ?? null),
            version: ValidatedData::nullableString($request['desired_version'] ?? null),
        );
    }

    /**
     * @param  array<string, mixed>  $request
     * @return array<string, mixed>
     */
    private function captureUpdate(array $request): array
    {
        $tool = Tool::query()->with('manager')->findOrFail(ValidatedData::integer($request['tool_id'] ?? null));

        return $this->captureDirect(
            verb: 'update',
            nodeId: $tool->node_id,
            managerName: $tool->manager->name,
            package: $tool->package,
            constraint: null,
            selected: $tool,
            repository: ValidatedData::nullableString($request['repository'] ?? null),
            version: ValidatedData::nullableString($request['desired_version'] ?? null),
        );
    }

    /**
     * @param  array<string, mixed>  $request
     * @return array<string, mixed>
     */
    private function captureRemove(array $request): array
    {
        $tool = Tool::query()->with('manager')->findOrFail(ValidatedData::integer($request['tool_id'] ?? null));

        return $this->captureDirect(
            verb: 'remove',
            nodeId: $tool->node_id,
            managerName: $tool->manager->name,
            package: $tool->package,
            constraint: null,
            selected: $tool,
            repository: null,
            version: null,
        );
    }

    /**
     * @return array<string, mixed>
     */
    private function captureDirect(
        string $verb,
        int $nodeId,
        string $managerName,
        string $package,
        ?string $constraint,
        ?Tool $selected,
        ?string $repository,
        ?string $version,
    ): array {
        return $this->tools->withAdmitted(
            $verb,
            $nodeId,
            $managerName,
            $package,
            $constraint,
            $selected,
            $repository,
            $version,
            function (array $admitted) use ($verb, $nodeId, $managerName, $package, $version): array {
                [
                    'manager' => $manager,
                    'record' => $record,
                    'tool' => $tool,
                    'relinquish' => $relinquish,
                    'repository_record' => $repositoryRecord,
                    'definition' => $definition,
                ] = $admitted;

                if ($manager->name() === ToolManagerName::ConnServer) {
                    return $this->captureConnServerMembership($verb, $nodeId, $tool, $definition);
                }

                $input = $this->tools->buildInput($verb, $package, $admitted);
                $firstInstall = $verb === 'install' && $tool === null;
                $steps = $relinquish ? null : app(RustAptToolAdmission::class)->direct($nodeId, $verb, $input, $firstInstall, $version !== null);

                $mutations = [];
                if ($firstInstall) {
                    if ($record === null) {
                        $mutations['create_manager'] = [
                            'node_id' => $nodeId,
                            'name' => $managerName,
                            'status' => LifecycleStatus::Provisioning->value,
                        ];
                    }
                    $mutations['create_tool'] = [
                        'node_id' => $nodeId,
                        'manager_id' => $record?->id,
                        'package' => $package,
                        'version_constraint' => $definition->constraint,
                        'desired_version' => $definition->version,
                        'apt_repository_id' => $repositoryRecord?->id,
                        'status' => ToolStatus::Installing->value,
                    ];
                }

                if ($relinquish) {
                    $kind = 'tool.remove';
                    if ($tool !== null) {
                        $mutations['delete_tool_id'] = $tool->id;
                    }

                    return [
                        'ok' => true,
                        'kind' => $kind,
                        'target_type' => 'node_tools',
                        'target_id' => $nodeId,
                        'node_id' => $nodeId,
                        'lock_key' => null,
                        'triggered_by' => 'operator',
                        'swamp_workflow' => null,
                        'input' => $input,
                        'rust_plan' => null,
                        'budget_seconds' => $this->budgetSeconds($kind, $input),
                        'record_result' => [
                            'manager_version' => null,
                            'installed_version' => null,
                            'outcome' => 'applied',
                            'execution' => 'membership_only',
                        ],
                        'mutations' => (object) $mutations,
                    ];
                }

                if ($verb !== 'remove' && $tool !== null) {
                    $mutations['update_tool'] = [
                        'id' => $tool->id,
                        'desired_version' => $definition->version,
                        'version_constraint' => $definition->constraint,
                        'apt_repository_id' => $repositoryRecord?->id,
                        'status' => null,
                    ];
                }

                if ($manager instanceof ReleaseToolManager) {
                    $input = [...$input, 'verb' => $verb, 'release' => $manager->artifact($package)];
                    $rust = app(RustReleaseAdmission::class);
                    $archive = $firstInstall ? $rust->qualify($nodeId, $input) : null;
                    $releaseSteps = $archive !== null ? $this->releaseSteps($input, $archive) : null;
                    $kind = ReleaseToolManager::Kind;

                    return [
                        'ok' => true,
                        'kind' => $kind,
                        'target_type' => 'node_tools',
                        'target_id' => $nodeId,
                        'node_id' => $nodeId,
                        'lock_key' => $manager->name()->scope()->operationLockKey($nodeId),
                        'triggered_by' => 'operator',
                        'swamp_workflow' => 'operation-tool-release',
                        'input' => $input,
                        'rust_plan' => $releaseSteps,
                        'budget_seconds' => $this->budgetSeconds($kind, $input),
                        'record_result' => null,
                        'mutations' => (object) $mutations,
                    ];
                }

                $kind = 'tool.'.$verb;

                return [
                    'ok' => true,
                    'kind' => $kind,
                    'target_type' => 'node_tools',
                    'target_id' => $nodeId,
                    'node_id' => $nodeId,
                    'lock_key' => $manager->name()->scope()->operationLockKey($nodeId),
                    'triggered_by' => 'operator',
                    'swamp_workflow' => $verb === 'remove' ? 'operation-tool-remove-209' : 'operation-tool-write-209',
                    'input' => $input,
                    'rust_plan' => $steps,
                    'budget_seconds' => $this->budgetSeconds($kind, $input),
                    'record_result' => null,
                    'mutations' => (object) $mutations,
                ];
            },
        );
    }

    /**
     * @return array<string, mixed>
     */
    private function captureConnServerMembership(string $verb, int $nodeId, ?Tool $tool, ToolDefinition $definition): array
    {
        $server = ConnServerNode::query()->where('node_id', $nodeId)->firstOrFail();
        $unchanged = $verb !== 'remove' && $tool !== null && ! $server->tool_withdrawn
            && $definition->sameAs(new ToolDefinition($tool->desired_version, $tool->version_constraint, null));
        if ($verb === 'install' && $tool !== null && ! $unchanged) {
            throw new ResourceOperationException('tool.package_already_installed', 'Update the existing Conn Server membership instead.', 409);
        }

        $kind = 'tool.'.$verb;
        $input = [
            'manager' => ToolManagerName::ConnServer->value,
            'package' => ConnServerToolManager::Package,
            'desired_version' => $definition->version,
            'intent_only' => true,
            'tool_id' => $tool?->id,
        ];
        $mutations = [];
        if (! $unchanged) {
            if ($verb === 'remove') {
                $mutations['conn_server_withdrawn'] = ['node_id' => $nodeId, 'tool_withdrawn' => true];
                if ($tool !== null) {
                    $mutations['delete_tool_id'] = $tool->id;
                }
            } else {
                $existingManager = ToolManagerRecord::query()
                    ->where('node_id', $nodeId)
                    ->where('name', ToolManagerName::ConnServer->value)
                    ->first();
                if ($existingManager === null) {
                    $mutations['create_manager'] = [
                        'node_id' => $nodeId,
                        'name' => ToolManagerName::ConnServer->value,
                        'status' => LifecycleStatus::Active->value,
                    ];
                }
                if ($tool === null) {
                    $mutations['create_tool'] = [
                        'node_id' => $nodeId,
                        'manager_id' => $existingManager?->id,
                        'package' => ConnServerToolManager::Package,
                        'version_constraint' => $definition->constraint,
                        'desired_version' => $definition->version,
                        'apt_repository_id' => null,
                        'status' => ToolStatus::Installed->value,
                    ];
                } else {
                    $mutations['update_tool'] = [
                        'id' => $tool->id,
                        'desired_version' => $definition->version,
                        'version_constraint' => $definition->constraint,
                        'apt_repository_id' => null,
                        'status' => ToolStatus::Installed->value,
                    ];
                }
                $mutations['conn_server_withdrawn'] = ['node_id' => $nodeId, 'tool_withdrawn' => false];
            }
        }

        return [
            'ok' => true,
            'kind' => $kind,
            'target_type' => 'node_tools',
            'target_id' => $nodeId,
            'node_id' => $nodeId,
            'lock_key' => null,
            'triggered_by' => 'operator',
            'swamp_workflow' => null,
            'input' => $input,
            'rust_plan' => null,
            'budget_seconds' => $this->budgetSeconds($kind, $input),
            'record_result' => [
                'outcome' => $unchanged ? 'unchanged' : 'applied',
                'installed_version' => $tool?->installed_version,
                'execution' => 'membership_only',
            ],
            'mutations' => (object) $mutations,
        ];
    }

    /**
     * @param  array<string, mixed>  $request
     * @return array<string, mixed>
     */
    private function captureConverge(array $request): array
    {
        $nodeId = ValidatedData::integer($request['node_id'] ?? null);
        $toolIds = is_array($request['tool_ids'] ?? null) ? ValidatedData::integerList($request['tool_ids']) : null;

        $node = Node::query()->lockForUpdate()->findOrFail($nodeId);
        if ($node->status !== LifecycleStatus::Active || ! $this->eligibility->allows($node)) {
            throw new ResourceOperationException('tool.node_unmanaged', 'Tool convergence requires an active, SSH-managed Node.', 409);
        }

        $existingRepoIds = AptRepository::query()->where('node_id', $node->id)->pluck('id')->all();
        $releaseIds = $this->releaseTools($node, $toolIds)->modelKeys();
        $tools = $this->intent->capture(
            $node,
            ids: $toolIds === null ? null : array_values(array_diff($toolIds, $releaseIds)),
        );

        $createdRepos = AptRepository::query()
            ->where('node_id', $node->id)
            ->whereNotIn('id', $existingRepoIds)
            ->orderBy('id')
            ->get()
            ->map(static fn (AptRepository $repo): array => [
                'temp_id' => $repo->id,
                'node_id' => $repo->node_id,
                'name' => $repo->name,
                'definition' => $repo->definition,
                'status' => $repo->status->value,
                'error_code' => $repo->error_code,
            ])
            ->values()
            ->all();

        $kind = 'tool.converge';

        if ($tools === []) {
            $childReleases = $this->captureReleaseChildren($node, $toolIds);
            $input = ['tools' => []];

            return [
                'ok' => true,
                'kind' => $kind,
                'target_type' => 'node_tools',
                'target_id' => $node->id,
                'node_id' => $node->id,
                'lock_key' => null,
                'triggered_by' => 'operator',
                'swamp_workflow' => null,
                'input' => $input,
                'rust_plan' => null,
                'budget_seconds' => $this->budgetSeconds($kind, $input),
                'record_result' => [
                    'changed' => 0,
                    'tools' => [],
                    'outcome' => $childReleases === [] ? 'unchanged' : 'applied',
                    'release_operations' => [],
                    'cleanup_complete' => true,
                ],
                'mutations' => [
                    'ensure_apt_repos' => $createdRepos,
                    'child_releases' => $childReleases,
                ],
            ];
        }

        $repositories = $this->intent->repositories($tools);
        $held = ToolConvergeIntent::scopes([...$tools, ...($repositories === [] ? [] : [['manager' => 'apt']])]);
        $this->intent->assertIdle($node->id, $held);
        $childReleases = $this->captureReleaseChildren($node, $toolIds);
        $scopes = implode('+', $held);
        $seconds = ToolConvergeIntent::phaseSeconds(count($tools));
        $intent = [
            'node_id' => $node->id,
            'user' => $node->user,
            'tools' => $tools,
            'repositories' => $repositories,
            'tools_seconds' => $seconds,
            'ssh' => $this->ssh->forNode($node),
        ];
        $steps = $toolIds !== null && $releaseIds === [] && $repositories === []
            ? app(RustAptToolAdmission::class)->converge($node->id, $tools)
            : null;
        $input = [
            'intent' => $intent,
            'run_budget_seconds' => $seconds + 200,
            'release_operations' => [],
        ];

        $admitDesired = array_map(static fn (array $plan): array => [
            'id' => ValidatedData::integer($plan['id']),
            'desired_version' => ValidatedData::nullableString($plan['desired_version'] ?? null),
            'version_constraint' => ValidatedData::nullableString($plan['version_constraint'] ?? null),
            'apt_repository_id' => is_int($plan['repository_id'] ?? null) ? $plan['repository_id'] : null,
        ], $tools);

        return [
            'ok' => true,
            'kind' => $kind,
            'target_type' => 'node_tools',
            'target_id' => $node->id,
            'node_id' => $node->id,
            'lock_key' => "node_tools:{$node->id}:converge:{$scopes}",
            'triggered_by' => 'operator',
            'swamp_workflow' => 'operation-tool-converge',
            'input' => $input,
            'rust_plan' => $steps,
            'budget_seconds' => $this->budgetSeconds($kind, $input),
            'record_result' => null,
            'mutations' => [
                'ensure_apt_repos' => $createdRepos,
                'admit_desired' => $admitDesired,
                'claim_repo_ids' => array_map(static fn (array $repo): int => ValidatedData::integer($repo['id']), $repositories),
                'child_releases' => $childReleases,
            ],
        ];
    }

    /**
     * @param  list<int>|null  $toolIds
     * @return list<array<string, mixed>>
     */
    private function captureReleaseChildren(Node $node, ?array $toolIds): array
    {
        $children = [];
        foreach ($this->releaseTools($node, $toolIds) as $tool) {
            $verb = match (true) {
                $tool->status === ToolStatus::Failed && in_array($tool->failed_operation, [ToolOperation::Install, ToolOperation::Update], true) => $tool->failed_operation->value,
                $tool->status === ToolStatus::Installed && $tool->installed_version !== $tool->desired_version => 'update',
                default => null,
            };
            if ($verb === null) {
                continue;
            }
            // One release run holds the Node's release lock at a time, so after capturing the first one any later one would hit operation.target_busy.
            if ($children !== []) {
                break;
            }
            try {
                $children[] = $this->captureDirect(
                    verb: $verb,
                    nodeId: $node->id,
                    managerName: ToolManagerName::Release->value,
                    package: $tool->package,
                    constraint: null,
                    selected: $tool,
                    repository: null,
                    version: null,
                );
            } catch (ResourceOperationException $busy) {
                if ($busy->errorCode !== 'operation.target_busy') {
                    throw $busy;
                }
            }
        }

        return $children;
    }

    /**
     * @param  list<int>|null  $toolIds
     * @return Collection<int, Tool>
     */
    private function releaseTools(Node $node, ?array $toolIds): Collection
    {
        return Tool::query()
            ->where('node_id', $node->id)
            ->whereRelation('manager', 'name', ToolManagerName::Release->value)
            ->when($toolIds !== null, static fn ($query) => $query->whereKey($toolIds))
            ->orderBy('id')
            ->get()
            ->reject(static fn (Tool $tool): bool => $tool->withdrawn())
            ->values();
    }

    /**
     * Builds the exact receipt steps of RustReleaseAdmission::bind with a placeholder for the Operation ID.
     *
     * @param  array<string, mixed>  $input
     * @return array<string, array<string, mixed>>
     */
    private function releaseSteps(array $input, string $archive): array
    {
        $release = ValidatedData::stringMap($input['release']);
        $version = ValidatedData::string($input['desired_version']);
        $folder = $release['root'].'/'.$version.'-engine-'.self::OperationIdPlaceholder;
        $stage = $release['root'].'/.archive-engine-'.self::OperationIdPlaceholder.'.tar.gz';
        $target = $folder.'/'.$release['source'];
        $digest = hash('sha256', $archive);
        $linkRead = ['path' => $release['link'], 'entries' => ['limit' => 1]];

        return [
            'check-link' => ['action' => 'file.read', 'input' => $linkRead, 'expect' => ['state' => 'absent']],
            'stage-archive' => RustReceiptPlan::createFile($stage, $archive, '0600'),
            'unpack' => ['action' => 'archive.unpack', 'input' => [
                'archive' => $stage, 'sha256' => $digest, 'destination' => $folder, 'format' => 'tar.gz',
            ]],
            'check-binary' => ['action' => 'file.read', 'input' => ['path' => $target],
                'expect' => ['state' => 'present', 'type' => 'file', 'uid' => 0, 'execute' => true]],
            'mark-version' => RustReceiptPlan::createFile($folder.'/.orbit-version', $version."\n"),
            'mark-binary' => RustReceiptPlan::createFile($folder.'/.orbit-binary', $release['source']."\n"),
            'publish-link' => ['action' => 'symlink.publish_if_absent', 'input' => [
                'path' => $release['link'], 'target' => $target, 'user' => 'root', 'group' => 'root',
            ]],
            'verify-link' => ['action' => 'file.read', 'input' => $linkRead,
                'expect' => ['state' => 'present', 'type' => 'symlink', 'listing' => ['state' => 'target', 'target' => $target]]],
            'retire-archive' => ['action' => 'file.delete_if_digest', 'input' => ['path' => $stage, 'sha256' => $digest],
                'cleanup_after' => 'stage-archive'],
            'check-link-before-retirement' => ['action' => 'file.read', 'input' => $linkRead,
                'expect' => ['state' => 'absent'], 'optional' => true,
                'cleanup_after' => 'unpack', 'cleanup_only' => true],
            'retire-unpublished-tree' => ['action' => 'file.ensure', 'input' => [
                'path' => $folder, 'state' => 'absent', 'recursive' => true,
            ], 'cleanup_after' => 'check-link-before-retirement', 'cleanup_only' => true],
        ];
    }

    /**
     * @param  array<string, mixed>  $input
     */
    private function budgetSeconds(string $kind, array $input): int
    {
        $operation = new Operation;
        $operation->kind = $kind;
        $operation->input = $input;
        $operation->state = ['swamp_run_id' => 'engine-0'];

        return OperationRunBudgets::seconds($operation);
    }

    /**
     * @param  array<string, mixed>  $details
     * @return array{ok: false, error: array{status: int, code: string, message: string, details: array<string, mixed>|object}}
     */
    private function error(int $status, string $code, string $message, array $details): array
    {
        return [
            'ok' => false,
            'error' => [
                'status' => $status,
                'code' => $code,
                'message' => $message,
                'details' => $details === [] ? (object) [] : $details,
            ],
        ];
    }
}
