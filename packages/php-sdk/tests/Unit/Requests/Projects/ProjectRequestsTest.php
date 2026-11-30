<?php

declare(strict_types=1);

use Orbit\Sdk\GatewayConnector;
use Orbit\Sdk\Requests\Projects\CreateProjectRequest;
use Orbit\Sdk\Requests\Projects\DestroyProjectRequest;
use Orbit\Sdk\Requests\Projects\DisableProjectReviewAndMergeRequest;
use Orbit\Sdk\Requests\Projects\EnableProjectReviewAndMergeRequest;
use Orbit\Sdk\Requests\Projects\ListProjectsRequest;
use Orbit\Sdk\Requests\Projects\ShowProjectRequest;
use Orbit\Sdk\Requests\Projects\UpdateProjectRequest;
use Orbit\Sdk\Requests\Tasks\TaskAgentsInput;
use Orbit\Sdk\Responses\Projects\ProjectResponse;
use Orbit\Sdk\Responses\Projects\ProjectsResponse;
use Saloon\Enums\Method;
use Saloon\Http\Faking\MockClient;
use Saloon\Http\Faking\MockResponse;

describe('project requests', function (): void {
    it('creates a project and omits nullable project fields when they are absent', function (): void {
        $mockClient = new MockClient([
            CreateProjectRequest::class => MockResponse::make([
                'data' => project_gateway_data(),
                'meta' => ['request_id' => orbit_request_id()],
            ], 201),
        ]);
        $connector = project_gateway_connector($mockClient);
        $request = new CreateProjectRequest(
            slug: 'orbit-docs',
            repositoryUrl: 'git@github.com:nckrtl/orbit-docs.git',
            root: 'public',
        );

        $response = $connector->send($request)->dto();

        expect($request->getMethod())
            ->toBe(Method::POST)
            ->and($request->resolveEndpoint())
            ->toBe('/api/v1/projects')
            ->and($request->body()->all())
            ->toBe([
                'slug' => 'orbit-docs',
                'type' => 'laravel-app',
                'repository_url' => 'git@github.com:nckrtl/orbit-docs.git',
                'root' => 'public',
            ])
            ->and($response)
            ->toBeInstanceOf(ProjectResponse::class)
            ->and($response->requestId)
            ->toBe(orbit_request_id());
    });

    it('serializes explicit source defaults exactly as supplied', function (): void {
        $request = new CreateProjectRequest(
            slug: 'orbit-docs',
            repositoryUrl: 'git@github.com:nckrtl/orbit-docs.git',
            root: 'web/public',
            name: 'Orbit Docs',
            defaultBranch: 'stable',
        );

        expect($request->body()->all())->toBe([
            'name' => 'Orbit Docs',
            'slug' => 'orbit-docs',
            'type' => 'laravel-app',
            'repository_url' => 'git@github.com:nckrtl/orbit-docs.git',
            'default_branch' => 'stable',
            'root' => 'web/public',
        ]);
    });

    it('lists projects through the explicit collection route', function (): void {
        $mockClient = new MockClient([
            ListProjectsRequest::class => MockResponse::make([
                'data' => [project_gateway_data()],
                'meta' => ['request_id' => orbit_request_id()],
            ]),
        ]);
        $connector = project_gateway_connector($mockClient);

        $response = $connector->send(new ListProjectsRequest)->dto();
        $request = $mockClient->getLastRequest();

        expect($request?->getMethod())
            ->toBe(Method::GET)
            ->and($request?->resolveEndpoint())
            ->toBe('/api/v1/projects')
            ->and($response)
            ->toBeInstanceOf(ProjectsResponse::class)
            ->and($response->projects)
            ->toHaveCount(1)
            ->and($response->projects[0])
            ->toBeInstanceOf(ProjectResponse::class)
            ->and($response->toArray())
            ->toBe([
                'projects' => [project_public_data()],
                'request_id' => orbit_request_id(),
            ]);
    });

    it('creates a generic Project about a Node without repository fields', function (): void {
        $request = new CreateProjectRequest(slug: 'mini', repositoryUrl: null, root: null, type: 'generic', nodeId: 11);

        expect($request->body()->all())->toBe(['slug' => 'mini', 'type' => 'generic', 'node_id' => 11])
            ->and((new CreateProjectRequest(slug: 'site', repositoryUrl: 'https://github.com/acme/site.git', root: 'public'))->body()->all())
            ->not->toHaveKey('node_id');
    });

    it('looks up the Project of a Node by its ID and sends no query otherwise', function (): void {
        expect((new ListProjectsRequest(nodeId: 11))->query()->all())->toBe(['node_id' => 11])
            ->and((new ListProjectsRequest)->query()->all())->toBe([]);
    });

    it('reads a generic Project with no repository and its Node', function (): void {
        $generic = ProjectResponse::fromGatewayData([
            ...project_gateway_data(), 'type' => 'generic', 'repository_url' => null, 'default_branch' => null, 'root' => null,
            'node_id' => 11, 'repository' => null, 'node_name' => 'mini', 'icon' => null, 'color' => null, 'instance_count' => 0,
        ], orbit_request_id());
        $older = ProjectResponse::fromGatewayData(project_gateway_data(), orbit_request_id());

        expect($generic->repositoryUrl)->toBeNull()
            ->and($generic->nodeId)->toBe(11)
            ->and($generic->toArray())->toMatchArray(['repository_url' => null, 'node_id' => 11, 'repository' => null, 'node_name' => 'mini'])
            ->and($older->toArray())->not->toHaveKey('node_id');
    });

    it('shows a project by numeric ID', function (): void {
        $mockClient = new MockClient([
            ShowProjectRequest::class => MockResponse::make([
                'data' => project_gateway_data(),
                'meta' => ['request_id' => orbit_request_id()],
            ]),
        ]);
        $connector = project_gateway_connector($mockClient);

        $response = $connector->send(new ShowProjectRequest(3))->dto();
        $request = $mockClient->getLastRequest();

        expect($request?->getMethod())
            ->toBe(Method::GET)
            ->and($request?->resolveEndpoint())
            ->toBe('/api/v1/projects/3')
            ->and($response)
            ->toBeInstanceOf(ProjectResponse::class);
    });

    it('removes a project by numeric ID and returns its deleted snapshot', function (): void {
        $mockClient = new MockClient([
            DestroyProjectRequest::class => MockResponse::make([
                'data' => project_gateway_data(),
                'meta' => ['request_id' => orbit_request_id()],
            ]),
        ]);
        $connector = project_gateway_connector($mockClient);

        $response = $connector->send(new DestroyProjectRequest(3))->dto();
        $request = $mockClient->getLastRequest();

        expect($request?->getMethod())
            ->toBe(Method::DELETE)
            ->and($request?->resolveEndpoint())
            ->toBe('/api/v1/projects/3')
            ->and($response)
            ->toBeInstanceOf(ProjectResponse::class)
            ->and($response->id)
            ->toBe(3);
    });

    it('updates a project through PATCH and omits unchanged fields', function (): void {
        $mockClient = new MockClient([
            UpdateProjectRequest::class => MockResponse::make([
                'data' => [
                    ...project_gateway_data(),
                    'repository_url' => 'https://github.com/nckrtl/orbit-docs.git',
                    'default_branch' => 'stable',
                ],
                'meta' => ['request_id' => orbit_request_id()],
            ]),
        ]);
        $connector = project_gateway_connector($mockClient);
        $request = new UpdateProjectRequest(
            projectId: 3,
            repositoryUrl: 'https://github.com/nckrtl/orbit-docs.git',
            defaultBranch: 'stable',
        );

        $response = $connector->send($request)->dto();

        expect($request->getMethod())
            ->toBe(Method::PATCH)
            ->and($request->resolveEndpoint())
            ->toBe('/api/v1/projects/3')
            ->and($request->body()->all())
            ->toBe([
                'repository_url' => 'https://github.com/nckrtl/orbit-docs.git',
                'default_branch' => 'stable',
            ])
            ->and($request->body()->all())
            ->not
            ->toHaveKey('main_branch')
            ->and($response)
            ->toBeInstanceOf(ProjectResponse::class)
            ->and($response->repositoryUrl)
            ->toBe('https://github.com/nckrtl/orbit-docs.git')
            ->and($response->defaultBranch)
            ->toBe('stable');
    });

    it('transports a display name update only when one is given', function (): void {
        expect(new UpdateProjectRequest(projectId: 3, name: 'Ofide')->body()->all())
            ->toBe(['name' => 'Ofide'])
            ->and(new UpdateProjectRequest(projectId: 3, slug: 'ofide', name: 'Ofide')->body()->all())
            ->toBe(['name' => 'Ofide', 'slug' => 'ofide'])
            ->and(new UpdateProjectRequest(projectId: 3, slug: 'ofide')->body()->all())
            ->toBe(['slug' => 'ofide']);
    });

    it('transports the copy turn agent defaults with the task_ prefix, and null to clear one', function (): void {
        expect(new UpdateProjectRequest(projectId: 3, taskAgents: new TaskAgentsInput(['implementer_model' => 'claude-sonnet-5-5']))->body()->all())
            ->toBe(['task_implementer_model' => 'claude-sonnet-5-5'])
            ->and(new UpdateProjectRequest(projectId: 3, taskAgents: TaskAgentsInput::clearRole('implementer'))->body()->all())
            ->toBe(['task_implementer_provider' => null, 'task_implementer_model' => null, 'task_implementer_effort' => null]);
    });

    it('transports a task check update and an explicit clear', function (): void {
        $set = new UpdateProjectRequest(projectId: 3, taskCheck: 'vp run check', taskCheckProvided: true);
        $clear = new UpdateProjectRequest(projectId: 3, taskCheckProvided: true);

        expect($set->body()->all())
            ->toBe(['task_check' => 'vp run check'])
            ->and($clear->body()->all())
            ->toBe(['task_check' => null])
            ->and(new UpdateProjectRequest(projectId: 3, root: 'public')->body()->all())
            ->toBe(['root' => 'public']);
    });

    it('sends a task check on create only when one is given, including an explicit null', function (): void {
        $request = static fn (?string $taskCheck, bool $provided): CreateProjectRequest => new CreateProjectRequest(
            slug: 'kit',
            repositoryUrl: 'https://github.com/acme/kit.git',
            root: '.',
            type: 'node-package',
            taskCheck: $taskCheck,
            taskCheckProvided: $provided,
        );

        expect($request(null, false)->body()->all())->not->toHaveKey('task_check')
            ->and($request('vp run check', true)->body()->all())->toMatchArray(['task_check' => 'vp run check'])
            ->and($request(null, true)->body()->all())->toMatchArray(['task_check' => null]);
    });

    it('reads the task check from a Project response', function (): void {
        $response = ProjectResponse::fromGatewayData([
            'id' => 3,
            'name' => 'kit',
            'slug' => 'kit',
            'type' => 'laravel-package',
            'repository_url' => 'https://github.com/acme/kit.git',
            'default_branch' => 'main',
            'root' => '.',
            'task_check' => 'composer check',
        ], 'request-id');

        expect($response->taskCheck)->toBe('composer check')
            ->and($response->toArray()['task_check'])->toBe('composer check')
            ->and(ProjectResponse::fromGatewayData(['id' => 4], 'request-id')->taskCheck)->toBeNull();
    });

    it('transports source access on create and update only when given', function (): void {
        $create = static fn (?string $sourceAccess): CreateProjectRequest => new CreateProjectRequest(
            slug: 'leden',
            repositoryUrl: 'git@github.com:acme/leden.git',
            root: 'public',
            sourceAccess: $sourceAccess,
        );

        expect($create(null)->body()->all())->not->toHaveKey('source_access')
            ->and($create('gh_cli')->body()->all())->toMatchArray(['source_access' => 'gh_cli'])
            ->and(new UpdateProjectRequest(projectId: 14, defaultBranch: 'main', sourceAccess: 'gh_cli')->body()->all())
            ->toBe(['source_access' => 'gh_cli', 'default_branch' => 'main'])
            ->and(new UpdateProjectRequest(projectId: 14, defaultBranch: 'main')->body()->all())
            ->not->toHaveKey('source_access');
    });

    it('reads source access from a Project response', function (): void {
        $response = ProjectResponse::fromGatewayData(['id' => 14, 'source_access' => 'gh_cli'], 'request-id');

        expect($response->sourceAccess)->toBe('gh_cli')
            ->and($response->toArray()['source_access'])->toBe('gh_cli')
            ->and(ProjectResponse::fromGatewayData(['id' => 4], 'request-id')->sourceAccess)->toBe('github_app');
    });

    it('serializes task workspace routing as true, false, or omitted', function (): void {
        $create = static fn (?bool $routed): CreateProjectRequest => new CreateProjectRequest(
            slug: 'kit',
            repositoryUrl: 'https://github.com/acme/kit.git',
            root: '.',
            type: 'node-package',
            taskWorkspaceRouted: $routed,
        );
        $update = static fn (?bool $routed): UpdateProjectRequest => new UpdateProjectRequest(
            projectId: 3,
            taskWorkspaceRouted: $routed,
        );

        expect($create(null)->body()->all())->not->toHaveKey('task_workspace_routed')
            ->and($create(false)->body()->all())->toMatchArray(['task_workspace_routed' => false])
            ->and((string) $create(false)->body())->toContain('"task_workspace_routed":false')
            ->and($create(true)->body()->all())->toMatchArray(['task_workspace_routed' => true])
            ->and($update(null)->body()->all())->toBe([])
            ->and($update(false)->body()->all())->toBe(['task_workspace_routed' => false])
            ->and((string) $update(false)->body())->toBe('{"task_workspace_routed":false}')
            ->and($update(true)->body()->all())->toBe(['task_workspace_routed' => true]);
    });

    it('switches review and merge through its own requests and sends the merge check only when given', function (): void {
        $enable = new EnableProjectReviewAndMergeRequest(3);
        $disable = new DisableProjectReviewAndMergeRequest(3);

        expect($enable->getMethod())->toBe(Method::POST)
            ->and($enable->resolveEndpoint())->toBe('/api/v1/projects/3/review-and-merge/enable')
            ->and($disable->getMethod())->toBe(Method::POST)
            ->and($disable->resolveEndpoint())->toBe('/api/v1/projects/3/review-and-merge/disable')
            ->and(new UpdateProjectRequest(projectId: 3, mergeCheck: 'Required checks', mergeCheckProvided: true)->body()->all())->toBe(['merge_check' => 'Required checks'])
            ->and(new UpdateProjectRequest(projectId: 3, mergeCheckProvided: true)->body()->all())->toBe(['merge_check' => null])
            ->and(new UpdateProjectRequest(projectId: 3, mergeCheck: 'Ignored')->body()->all())->toBe([]);
    });

    it('parses the review-and-merge settings', function (): void {
        $on = ProjectResponse::fromGatewayData(['id' => 3, 'review_and_merge' => true, 'merge_check' => 'Required checks'], 'request-id');
        $omitted = ProjectResponse::fromGatewayData(['id' => 4], 'request-id');

        expect($on->reviewAndMerge)->toBeTrue()
            ->and($on->mergeCheck)->toBe('Required checks')
            ->and($on->toArray())->toMatchArray(['review_and_merge' => true, 'merge_check' => 'Required checks'])
            ->and($omitted->reviewAndMerge)->toBeNull()
            ->and($omitted->toArray())->not->toHaveKey('review_and_merge');
    });

    it('parses true, false, and omitted task workspace routing without coercing other types', function (): void {
        $response = static fn (mixed $routed): ProjectResponse => ProjectResponse::fromGatewayData([
            'id' => 3,
            'task_workspace_routed' => $routed,
        ], 'request-id');
        $omitted = ProjectResponse::fromGatewayData(['id' => 4], 'request-id');

        expect($response(false)->taskWorkspaceRouted)->toBeFalse()
            ->and($response(false)->toArray()['task_workspace_routed'])->toBeFalse()
            ->and(json_encode($response(false)->toArray(), JSON_THROW_ON_ERROR))->toContain('"task_workspace_routed":false')
            ->and($response(true)->taskWorkspaceRouted)->toBeTrue()
            ->and($response(true)->toArray()['task_workspace_routed'])->toBeTrue()
            ->and($omitted->taskWorkspaceRouted)->toBeNull()
            ->and($omitted->toArray())->not->toHaveKey('task_workspace_routed')
            ->and($response('false')->taskWorkspaceRouted)->toBeNull()
            ->and($response(0)->taskWorkspaceRouted)->toBeNull()
            ->and($response(null)->toArray())->not->toHaveKey('task_workspace_routed');
    });

    it('does not keep the replaced Project request class name', function (): void {
        expect(class_exists('Orbit\\Sdk\\Requests\\Projects\\RemoveAppRequest'))->toBeFalse();
    });
    it('sends task_pr_mode only when provided, and null to clear it', function (): void {
        expect(new UpdateProjectRequest(projectId: 3, taskPrMode: 'pr_when_done', taskPrModeProvided: true)->body()->all())->toBe(['task_pr_mode' => 'pr_when_done'])
            ->and(new UpdateProjectRequest(projectId: 3, taskPrModeProvided: true)->body()->all())->toBe(['task_pr_mode' => null])
            ->and(new UpdateProjectRequest(projectId: 3, name: 'App')->body()->all())->not->toHaveKey('task_pr_mode');
    });
    it('sends default_auto_deploy only when provided, false included', function (): void {
        expect(new UpdateProjectRequest(projectId: 3, defaultAutoDeploy: false)->body()->all())->toBe(['default_auto_deploy' => false])
            ->and(new UpdateProjectRequest(projectId: 3, defaultAutoDeploy: true)->body()->all())->toBe(['default_auto_deploy' => true])
            ->and(new UpdateProjectRequest(projectId: 3, name: 'App')->body()->all())->not->toHaveKey('default_auto_deploy');
    });
    it('sends container_server only when provided', function (): void {
        expect(new UpdateProjectRequest(projectId: 3, containerServer: 'conn')->body()->all())->toBe(['container_server' => 'conn'])
            ->and(new UpdateProjectRequest(projectId: 3, name: 'App')->body()->all())->not->toHaveKey('container_server');
    });
    it('sends engine_composed only when provided, an empty list that clears it included', function (): void {
        expect(new UpdateProjectRequest(projectId: 3, engineComposed: ['instance.create', 'instance.finalize'])->body()->all())->toBe(['engine_composed' => ['instance.create', 'instance.finalize']])
            ->and(new UpdateProjectRequest(projectId: 3, engineComposed: [])->body()->all())->toBe(['engine_composed' => []])
            ->and(new UpdateProjectRequest(projectId: 3, name: 'App')->body()->all())->not->toHaveKey('engine_composed');
    });
});

function project_gateway_connector(MockClient $mockClient): GatewayConnector
{
    $connector = new GatewayConnector('https://10.44.0.1');
    $connector->withMockClient($mockClient);

    return $connector;
}

/** @return array<string, mixed> */
function project_gateway_data(): array
{
    return [
        'id' => 3,
        'name' => 'orbit-docs',
        'slug' => 'orbit-docs',
        'type' => 'laravel-app',
        'repository_url' => 'git@github.com:nckrtl/orbit-docs.git',
        'source_access' => 'github_app',
        'default_branch' => 'main',
        'root' => 'public',
        'task_check' => 'composer check',
        'task_workspace_routed' => true,
    ];
}

/** @return array<string, mixed> */
function project_public_data(): array
{
    return project_gateway_data();
}

function orbit_request_id(): string
{
    return '0198e15c-bf97-7c23-8f1f-61b8fe67a844';
}
