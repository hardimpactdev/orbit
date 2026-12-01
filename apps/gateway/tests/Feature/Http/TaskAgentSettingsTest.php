<?php

declare(strict_types=1);

use App\Domain\Instances\InstanceContainer;
use App\Domain\Instances\InstanceState;
use App\Domain\Nodes\RoleName;
use App\Domain\RoutedClients\RoutedAgentClients;
use App\Domain\Tasks\TaskAgent;
use App\Domain\Tasks\TaskAgentDefaults;
use App\Domain\Tasks\TaskExtensionState;
use App\Domain\Tasks\TaskGroupStatus;
use App\Domain\Tasks\TaskThreadRole;
use App\Infrastructure\Processes\CommandResult;
use App\Infrastructure\Processes\ProcessInvocation;
use App\Infrastructure\Processes\ProcessRunner;
use App\Infrastructure\Ssh\NativeSshExecutor;
use App\Infrastructure\Ssh\RemoteCommand;
use App\Infrastructure\Ssh\SshConnection;
use App\Infrastructure\Ssh\SshExecutor;
use App\Models\Activity;
use App\Models\AgentThread;
use App\Models\Instance;
use App\Models\InstanceRuntime;
use App\Models\Node;
use App\Models\Project;
use App\Models\Task;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\Str;
use Orbit\Extensions\AiRouter\Domain\AiRouterAccount;
use Orbit\Extensions\AiRouter\Domain\AiRouterModel;
use Orbit\Extensions\AiRouter\Domain\AiRouterSnapshotStore;

uses(LazilyRefreshDatabase::class);

beforeEach(function (): void {
    $gateway = Node::withoutEvents(fn (): Node => Node::query()->create([
        'name' => 'gateway', 'status' => 'active', 'platform' => 'linux', 'public_ssh_host' => '10.44.0.2', 'wireguard_ip' => '10.44.0.2', 'user' => 'orbit',
    ]));
    $gateway->roles()->create(['role' => RoleName::Gateway, 'status' => 'active']);
    $this->withServerVariables(['REMOTE_ADDR' => '10.44.0.2']);
    app(TaskExtensionState::class)->enable();
    $this->project = Project::query()->create(['name' => 'app', 'slug' => 'app', 'repository_url' => 'https://github.com/example/app.git', 'default_branch' => 'main', 'root' => 'public']);
});

/** A thread of the role in the group: the role has had its first turn. */
function agentThreadOf(Task $group, string $role): AgentThread
{
    return AgentThread::query()->create(['task_group_id' => $group->id, 'driver' => 't3', 'runtime_key' => 'instance:1', 'external_id' => (string) Str::uuid(),
        'role' => $role, 'model' => 'claude-opus-5-5', 'effort' => 'high', 'provider_instance' => 'claudeHigh']);
}

describe('the copy turn agent of a task group', function (): void {
    it('stores what task:create names and resolves the rest from the Project and the Gateway, with the source of each value', function (): void {
        $this->project->update(['task_reviewer_model' => 'claude-sonnet-5-5']);

        $response = $this->postJson('/api/v1/tasks', ['project_id' => $this->project->id, 'title' => 'Group', 'brief' => 'Brief',
            'implementer_model' => 'claude-fable-5-2', 'implementer_effort' => 'max', 'reviewer_provider' => 'claude'])->assertCreated();

        $group = Task::topLevel()->findOrFail($response->json('data.id'));
        expect($group->only(['implementer_agent_provider', 'implementer_agent_model', 'implementer_agent_effort', 'reviewer_agent_provider', 'reviewer_agent_model', 'reviewer_agent_effort']))->toBe([
            'implementer_agent_provider' => null, 'implementer_agent_model' => 'claude-fable-5-2', 'implementer_agent_effort' => 'max',
            'reviewer_agent_provider' => 'claude', 'reviewer_agent_model' => null, 'reviewer_agent_effort' => null,
        ])
            ->and($response->json('data.implementer_model'))->toBe('claude-fable-5-2')
            ->and($response->json('data.reviewer_model'))->toBeNull()
            ->and($response->json('data.resolved_agents'))->toBe([
                'implementer' => ['provider' => ['value' => 'claude', 'source' => 'gateway'], 'model' => ['value' => 'claude-fable-5-2', 'source' => 'group'],
                    'effort' => ['value' => 'max', 'source' => 'group']],
                'reviewer' => ['provider' => ['value' => 'claude', 'source' => 'group'], 'model' => ['value' => 'claude-sonnet-5-5', 'source' => 'project'],
                    'effort' => ['value' => 'high', 'source' => 'gateway']],
            ]);
    });

    it('stores no agent value for a group that names none: the Gateway\'s Claude defaults resolve', function (): void {
        $response = $this->postJson('/api/v1/tasks', ['project_id' => $this->project->id, 'title' => 'Group', 'brief' => 'Brief'])->assertCreated();

        expect(Task::topLevel()->findOrFail($response->json('data.id'))->only(['implementer_agent_provider', 'implementer_agent_model', 'implementer_agent_effort']))
            ->toBe(['implementer_agent_provider' => null, 'implementer_agent_model' => null, 'implementer_agent_effort' => null])
            ->and($response->json('data.implementer_model'))->toBeNull()
            ->and($response->json('data.resolved_agents.implementer.model'))->toBe(['value' => 'claude-opus-5-5', 'source' => 'gateway'])
            ->and($response->json('data.resolved_agents.implementer.effort'))->toBe(['value' => 'medium', 'source' => 'gateway'])
            ->and($response->json('data.resolved_agents.reviewer.effort'))->toBe(['value' => 'high', 'source' => 'gateway']);
    });

    it('keeps a new group readable by the release before it: the task VM model columns hold each role\'s resolved Claude model, and no read shows them', function (): void {
        $this->project->update(['task_reviewer_model' => 'claude-haiku-5-5']);

        $plain = $this->postJson('/api/v1/tasks', ['project_id' => $this->project->id, 'title' => 'Plain', 'brief' => 'Brief'])->assertCreated();
        $named = $this->postJson('/api/v1/tasks', ['project_id' => $this->project->id, 'title' => 'Named', 'brief' => 'Brief', 'implementer_model' => 'claude-fable-5-2'])
            ->assertCreated();

        // The row as the earlier release reads it: both columns are strings, never null, and name a Claude model.
        $rows = DB::table('tasks')->whereIn('id', [$plain->json('data.id'), $named->json('data.id')])->orderBy('id')->get(['implementer_model', 'reviewer_model']);
        expect($rows->map(static fn (object $row): array => (array) $row)->all())->toBe([
            ['implementer_model' => 'claude-opus-5-5', 'reviewer_model' => 'claude-haiku-5-5'],
            ['implementer_model' => 'claude-fable-5-2', 'reviewer_model' => 'claude-haiku-5-5'],
        ])
            // The reads show the agent values the group names, and the resolved ones; never the task VM columns.
            ->and($plain->json('data.implementer_model'))->toBeNull()->and($plain->json('data.reviewer_model'))->toBeNull()
            ->and($this->getJson('/api/v1/tasks/'.$plain->json('data.id'))->json('data.reviewer_model'))->toBeNull()
            ->and($named->json('data.implementer_model'))->toBe('claude-fable-5-2');
    });

    it('resolves an open group whose task VM columns hold the task VM\'s Pi model to the copy defaults', function (): void {
        $group = Task::topLevel()->create(['project_id' => $this->project->id, 'title' => 'Group', 'brief' => 'Brief', 'status' => TaskGroupStatus::Todo,
            'implementer_model' => TaskAgentDefaults::ImplementerModel, 'reviewer_model' => TaskAgentDefaults::ReviewerModel]);

        $this->getJson('/api/v1/tasks/'.$group->id)->assertOk()
            ->assertJsonPath('data.implementer_model', null)->assertJsonPath('data.reviewer_model', null)
            ->assertJsonPath('data.resolved_agents.implementer.model', ['value' => 'claude-opus-5-5', 'source' => 'gateway'])
            ->assertJsonPath('data.resolved_agents.reviewer.model', ['value' => 'claude-opus-5-5', 'source' => 'gateway']);
    });

    it('refuses a provider, effort or model the copy cannot take', function (array $body, string $field): void {
        $this->postJson('/api/v1/tasks', ['project_id' => $this->project->id, 'title' => 'Group', 'brief' => 'Brief', ...$body])
            ->assertUnprocessable()->assertJsonValidationErrors($field, 'error.details');
        $group = Task::topLevel()->create(['project_id' => $this->project->id, 'title' => 'Group', 'brief' => 'Brief', 'status' => TaskGroupStatus::Backlog]);
        $this->patchJson('/api/v1/tasks/'.$group->id, $body)->assertUnprocessable()->assertJsonValidationErrors($field, 'error.details');
        $this->patchJson('/api/v1/projects/'.$this->project->id, array_combine(array_map(static fn (string $key): string => 'task_'.$key, array_keys($body)), $body))
            ->assertUnprocessable()->assertJsonValidationErrors('task_'.$field, 'error.details');
    })->with([
        'a provider the copy has no instance of' => [['implementer_provider' => 'pi'], 'implementer_provider'],
        'an effort no provider has an instance for' => [['reviewer_effort' => 'minimal'], 'reviewer_effort'],
        'a model with a provider in it' => [['reviewer_model' => 'claudeAgent/claude-opus-5-5'], 'reviewer_model'],
        'an empty model' => [['reviewer_model' => ''], 'reviewer_model'],
        'a blank model' => [['implementer_model' => ' '], 'implementer_model'],
        'an empty provider' => [['reviewer_provider' => ''], 'reviewer_provider'],
        'a blank effort' => [['implementer_effort' => '  '], 'implementer_effort'],
    ]);

    it('names the field, the value and what is accepted for an unknown provider, an unknown effort or no model name, on every surface', function (array $body, string $field, string $message): void {
        $prefixed = static fn (array $values): array => array_combine(array_map(static fn (string $key): string => 'task_'.$key, array_keys($values)), $values);

        $this->postJson('/api/v1/tasks', ['project_id' => $this->project->id, 'title' => 'Group', 'brief' => 'Brief', ...$body])
            ->assertUnprocessable()->assertJsonPath('error.code', 'validation.failed')->assertJsonPath('error.details.'.$field.'.0', $message);
        $group = Task::topLevel()->create(['project_id' => $this->project->id, 'title' => 'Group', 'brief' => 'Brief', 'status' => TaskGroupStatus::Backlog]);
        $this->patchJson('/api/v1/tasks/'.$group->id, $body)->assertUnprocessable()->assertJsonPath('error.details.'.$field.'.0', $message);
        $this->patchJson('/api/v1/projects/'.$this->project->id, $prefixed($body))->assertUnprocessable()->assertJsonPath('error.details.task_'.$field.'.0', $message);
    })->with([
        'an unknown provider' => [['implementer_provider' => 'pi'], 'implementer_provider',
            'The implementer provider pi is no task copy provider; the providers are claude, codex, antigravity.'],
        'an unknown effort' => [['reviewer_effort' => 'minimal'], 'reviewer_effort',
            'The reviewer effort minimal is no effort of a task copy provider; claude accepts low, medium, high, xhigh, max; codex accepts low, medium, high, xhigh, max, ultra; '
            .'antigravity accepts low, medium, high, xhigh by model.'],
        'no model name' => [['reviewer_model' => 'claudeAgent/claude-opus-5-5'], 'reviewer_model',
            'The reviewer model claudeAgent/claude-opus-5-5 is no model name. A model name starts with a letter or digit and has up to 128 letters, digits, dots, underscores, colons and hyphens.'],
    ]);

    it('checks both resolved roles on task:create, even with no agent field', function (): void {
        // Stored before the rule: the Project's implementer default names Antigravity, over the Gateway's Claude model.
        $this->project->update(['task_implementer_provider' => 'antigravity']);
        $before = Task::query()->count();

        $this->postJson('/api/v1/tasks', ['project_id' => $this->project->id, 'title' => 'Group', 'brief' => 'Brief'])->assertUnprocessable()
            ->assertJsonPath('error.details.implementer_model.0', 'The implementer model claude-opus-5-5 (from the Gateway) is no Antigravity model; antigravity accepts gemini-4-neon, '
                .'gemini-4-hydrogen, gemini-4-carbon, gemini-4-argon, gemini-3.8-flash, gemini-3.7-flash, gemini-3.6-flash, gemini-3.1-pro. Set the implementer model.');
        $this->postJson('/api/v1/tasks', ['project_id' => $this->project->id, 'title' => 'Group', 'brief' => 'Brief', 'reviewer_effort' => 'low'])->assertUnprocessable()
            ->assertJsonValidationErrors('implementer_model', 'error.details');
        expect(Task::query()->count())->toBe($before);
        $this->postJson('/api/v1/tasks', ['project_id' => $this->project->id, 'title' => 'Group', 'brief' => 'Brief', 'implementer_model' => 'gemini-4-neon',
            'implementer_effort' => 'medium'])->assertCreated();
    });

    it('checks the whole resolved role on task:update and project:update when one value of it is sent, model name included', function (): void {
        // Stored before the rule: a Project model that is no model name.
        $this->project->update(['task_reviewer_model' => 'claudeAgent/claude-opus-5-5']);
        $group = Task::topLevel()->create(['project_id' => $this->project->id, 'title' => 'Group', 'brief' => 'Brief', 'status' => TaskGroupStatus::Backlog]);
        $message = 'The reviewer model claudeAgent/claude-opus-5-5 (from the Project) is no model name. A model name starts with a letter or digit and has up to 128 letters, '
            .'digits, dots, underscores, colons and hyphens.';

        $this->patchJson('/api/v1/tasks/'.$group->id, ['reviewer_effort' => 'low'])->assertUnprocessable()->assertJsonPath('error.details.reviewer_model.0', $message);
        $this->patchJson('/api/v1/projects/'.$this->project->id, ['task_reviewer_effort' => 'low'])->assertUnprocessable()
            ->assertJsonPath('error.details.task_reviewer_model.0', $message);
        // A role the request does not touch stays as stored.
        $this->patchJson('/api/v1/tasks/'.$group->id, ['implementer_effort' => 'low'])->assertOk();
        $this->patchJson('/api/v1/projects/'.$this->project->id, ['task_implementer_effort' => 'low'])->assertOk();
    });

    it('rewrites no group on project:update: a group a new default leaves unhonoured keeps its values', function (): void {
        $group = Task::topLevel()->create(['project_id' => $this->project->id, 'title' => 'Group', 'brief' => 'Brief', 'status' => TaskGroupStatus::Backlog,
            'implementer_agent_provider' => 'antigravity', 'implementer_agent_model' => 'gemini-3.1-pro']);
        $columns = ['implementer_agent_provider', 'implementer_agent_model', 'implementer_agent_effort'];
        $stored = $group->only($columns);

        $this->patchJson('/api/v1/projects/'.$this->project->id, ['task_implementer_effort' => 'medium'])->assertOk();

        expect($group->refresh()->only($columns))->toBe($stored)
            ->and(TaskAgent::refusal(TaskThreadRole::Implementer, TaskAgent::resolve($group, TaskThreadRole::Implementer))['message'] ?? null)
            ->toBe('The implementer effort medium (from the Project) is not offered for gemini-3.1-pro on antigravity; it accepts low, high.');
    });

    it('takes Codex for the reviewer on a task and as the Project\'s default, at each effort the copy offers it', function (): void {
        $body = ['reviewer_provider' => 'codex', 'reviewer_model' => 'gpt-6.1-sol', 'reviewer_effort' => 'high'];

        $this->postJson('/api/v1/tasks', ['project_id' => $this->project->id, 'title' => 'Group', 'brief' => 'Brief', ...$body])->assertCreated()
            ->assertJsonPath('data.resolved_agents.reviewer.provider', ['value' => 'codex', 'source' => 'group'])
            ->assertJsonPath('data.resolved_agents.reviewer.effort', ['value' => 'high', 'source' => 'group']);
        $group = Task::topLevel()->create(['project_id' => $this->project->id, 'title' => 'Group', 'brief' => 'Brief', 'status' => TaskGroupStatus::Backlog]);
        $this->patchJson('/api/v1/tasks/'.$group->id, [...$body, 'reviewer_effort' => 'ultra'])->assertOk()->assertJsonPath('data.reviewer_provider', 'codex');
        $this->patchJson('/api/v1/projects/'.$this->project->id, ['task_reviewer_provider' => 'codex', 'task_reviewer_model' => 'gpt-6.1-sol', 'task_reviewer_effort' => 'high'])
            ->assertOk();
        expect($this->project->refresh()->only(['task_reviewer_provider', 'task_reviewer_effort']))->toBe(['task_reviewer_provider' => 'codex', 'task_reviewer_effort' => 'high']);
    });

    it('takes Antigravity for either role on a task and as the Project\'s default with a model and effort it offers, and stores them as set', function (): void {
        $this->postJson('/api/v1/tasks', ['project_id' => $this->project->id, 'title' => 'Group', 'brief' => 'Brief', 'implementer_provider' => 'antigravity',
            'implementer_model' => 'gemini-4-neon', 'implementer_effort' => 'medium', 'reviewer_provider' => 'claude', 'reviewer_model' => 'claude-opus-5-5',
            'reviewer_effort' => 'high'])->assertCreated()
            ->assertJsonPath('data.resolved_agents.implementer', ['provider' => ['value' => 'antigravity', 'source' => 'group'],
                'model' => ['value' => 'gemini-4-neon', 'source' => 'group'], 'effort' => ['value' => 'medium', 'source' => 'group']])
            ->assertJsonPath('data.resolved_agents.reviewer.effort', ['value' => 'high', 'source' => 'group']);
        $group = Task::topLevel()->create(['project_id' => $this->project->id, 'title' => 'Group', 'brief' => 'Brief', 'status' => TaskGroupStatus::Backlog]);
        $this->patchJson('/api/v1/tasks/'.$group->id, ['reviewer_provider' => 'antigravity', 'reviewer_model' => 'gemini-4-hydrogen', 'reviewer_effort' => 'xhigh'])->assertOk()
            ->assertJsonPath('data.resolved_agents.reviewer.model', ['value' => 'gemini-4-hydrogen', 'source' => 'group']);
        $this->patchJson('/api/v1/projects/'.$this->project->id, ['task_implementer_provider' => 'antigravity', 'task_implementer_model' => 'gemini-3.1-pro',
            'task_implementer_effort' => 'low'])->assertOk()->assertJsonPath('data.task_implementer_effort', 'low');
        expect($this->project->refresh()->only(['task_implementer_provider', 'task_implementer_model', 'task_implementer_effort']))
            ->toBe(['task_implementer_provider' => 'antigravity', 'task_implementer_model' => 'gemini-3.1-pro', 'task_implementer_effort' => 'low']);
    });

    it('refuses on task:create, task:update and project:update a role whose resolved provider, model and effort the provider cannot honour, naming the field, value and what it accepts', function (array $project, array $body, string $field, string $message): void {
        $this->project->update($project);
        $prefixed = static fn (array $values): array => array_combine(array_map(static fn (string $key): string => 'task_'.$key, array_keys($values)), $values);

        $this->postJson('/api/v1/tasks', ['project_id' => $this->project->id, 'title' => 'Group', 'brief' => 'Brief', ...$body])
            ->assertUnprocessable()->assertJsonPath('error.code', 'validation.failed')->assertJsonPath('error.details.'.$field.'.0', $message);
        $group = Task::topLevel()->create(['project_id' => $this->project->id, 'title' => 'Group', 'brief' => 'Brief', 'status' => TaskGroupStatus::Backlog]);
        $this->patchJson('/api/v1/tasks/'.$group->id, $body)->assertUnprocessable()->assertJsonPath('error.details.'.$field.'.0', $message);
        expect($group->refresh()->only(array_keys(TaskAgent::groupColumns($body))))->each->toBeNull();
        // The Project's own default resolves from the Project and the Gateway: its message names the Project where the group's names the group.
        $this->patchJson('/api/v1/projects/'.$this->project->id, $prefixed($body))->assertUnprocessable()
            ->assertJsonPath('error.details.task_'.$field.'.0', str_replace('(from the group)', '(from the Project)', $message));
        expect($this->project->refresh()->only(array_keys($prefixed($body))))
            ->toBe(array_merge(array_fill_keys(array_keys($prefixed($body)), null), array_intersect_key($project, $prefixed($body))));
    })->with([
        'Antigravity alone over the Project\'s Claude model' => [['task_implementer_model' => 'claude-opus-5-5'], ['implementer_provider' => 'antigravity'], 'implementer_model',
            'The implementer model claude-opus-5-5 (from the Project) is no Antigravity model; antigravity accepts gemini-4-neon, gemini-4-hydrogen, gemini-4-carbon, '
            .'gemini-4-argon, gemini-3.8-flash, gemini-3.7-flash, gemini-3.6-flash, gemini-3.1-pro. Set the implementer model.'],
        'an Antigravity model at an effort it lacks' => [[], ['reviewer_provider' => 'antigravity', 'reviewer_model' => 'gemini-3.1-pro', 'reviewer_effort' => 'medium'], 'reviewer_effort',
            'The reviewer effort medium (from the group) is not offered for gemini-3.1-pro on antigravity; it accepts low, high.'],
        'Claude at Codex\'s ultra' => [[], ['implementer_provider' => 'claude', 'implementer_effort' => 'ultra'], 'implementer_effort',
            'The implementer effort ultra (from the group) is no claude effort; claude accepts low, medium, high, xhigh, max.'],
        'an Antigravity model at a level only another model has' => [[], ['reviewer_provider' => 'antigravity', 'reviewer_model' => 'gemini-4-carbon', 'reviewer_effort' => 'xhigh'], 'reviewer_effort',
            'The reviewer effort xhigh (from the group) is not offered for gemini-4-carbon on antigravity; it accepts low, medium, high.'],
    ]);

    // The body is the SDK fixture `tasks/task-create/agent-refused`, which the CLI renders.
    it('names the refused field and what Antigravity accepts in the task:create refusal the CLI shows', function (): void {
        $body = $this->postJson('/api/v1/tasks', ['project_id' => $this->project->id, 'title' => 'Group', 'brief' => 'Brief', 'implementer_provider' => 'antigravity'])
            ->assertUnprocessable()->json();

        $recorded = ['schema' => 1, 'request' => 'Orbit\\Sdk\\Requests\\Tasks\\CreateTaskRequest', 'route' => 'POST /api/v1/tasks', 'status' => 422, 'body' => $body];
        $path = base_path('../../packages/php-sdk/fixtures/tasks/task-create/agent-refused.json');
        if (getenv('ORBIT_FIXTURES') === 'record') {
            file_put_contents($path, json_encode($recorded, JSON_PRETTY_PRINT | JSON_UNESCAPED_SLASHES | JSON_THROW_ON_ERROR)."\n");
        }
        expect($recorded)->toBe(json_decode((string) file_get_contents($path), true, flags: JSON_THROW_ON_ERROR));
    });

    it('takes Codex at ultra, which Claude refuses', function (): void {
        $this->postJson('/api/v1/tasks', ['project_id' => $this->project->id, 'title' => 'Group', 'brief' => 'Brief', 'reviewer_provider' => 'codex', 'reviewer_model' => 'gpt-6.1-sol',
            'reviewer_effort' => 'ultra'])->assertCreated()->assertJsonPath('data.resolved_agents.reviewer.effort', ['value' => 'ultra', 'source' => 'group']);
        $this->patchJson('/api/v1/projects/'.$this->project->id, ['task_reviewer_provider' => 'codex', 'task_reviewer_effort' => 'ultra'])->assertOk();
    });

    it('changes and clears both roles with task:update before and after threads exist, records each switch, and refuses ended groups', function (): void {
        $group = Task::topLevel()->create(['project_id' => $this->project->id, 'title' => 'Group', 'brief' => 'Brief', 'status' => TaskGroupStatus::Todo,
            'implementer_agent_model' => 'claude-fable-5-2', 'reviewer_agent_effort' => 'max']);

        // Before any turn: both roles update and record switch activity.
        $this->patchJson('/api/v1/tasks/'.$group->id, ['implementer_model' => null, 'implementer_effort' => 'low', 'reviewer_effort' => 'xhigh'])->assertOk()
            ->assertJsonPath('data.implementer_effort', 'low')
            ->assertJsonPath('data.resolved_agents.implementer.model', ['value' => 'claude-opus-5-5', 'source' => 'gateway'])
            ->assertJsonPath('data.resolved_agents.reviewer.effort', ['value' => 'xhigh', 'source' => 'group']);
        expect($group->refresh()->only(['implementer_agent_model', 'implementer_agent_effort', 'reviewer_agent_effort']))
            ->toBe(['implementer_agent_model' => null, 'implementer_agent_effort' => 'low', 'reviewer_agent_effort' => 'xhigh']);

        $switches = Activity::query()->where('log_name', 'tasks')->where('description', 'agent settings switched')
            ->where('subject_id', $group->id)->orderBy('id')->get();
        expect($switches)->toHaveCount(2)
            ->and($switches[0]->properties?->toArray())->toMatchArray([
                'task_group_id' => $group->id,
                'role' => 'implementer',
                'who' => 'gateway',
                'from' => ['provider' => 'claude', 'model' => 'claude-fable-5-2', 'effort' => 'medium',
                    'sources' => ['provider' => 'gateway', 'model' => 'group', 'effort' => 'gateway']],
                'to' => ['provider' => 'claude', 'model' => 'claude-opus-5-5', 'effort' => 'low',
                    'sources' => ['provider' => 'gateway', 'model' => 'gateway', 'effort' => 'group']],
            ])
            ->and($switches[0]->properties?->get('when'))->toBeString()->not->toBeEmpty()
            ->and($switches[1]->properties?->toArray())->toMatchArray([
                'task_group_id' => $group->id,
                'role' => 'reviewer',
                'who' => 'gateway',
                'from' => ['provider' => 'claude', 'model' => 'claude-opus-5-5', 'effort' => 'max',
                    'sources' => ['provider' => 'gateway', 'model' => 'gateway', 'effort' => 'group']],
                'to' => ['provider' => 'claude', 'model' => 'claude-opus-5-5', 'effort' => 'xhigh',
                    'sources' => ['provider' => 'gateway', 'model' => 'gateway', 'effort' => 'group']],
            ]);

        // After both roles already have threads, both remain switchable and clearable while the group is open.
        agentThreadOf($group, 'reviewer');
        agentThreadOf($group, 'implementer');
        $group->update(['status' => TaskGroupStatus::Running]);

        $this->patchJson('/api/v1/tasks/'.$group->id, [
            'implementer_provider' => 'codex', 'implementer_model' => 'gpt-6.1-sol', 'implementer_effort' => 'high',
            'reviewer_model' => 'claude-haiku-5-5',
        ])->assertOk()
            ->assertJsonPath('data.resolved_agents.implementer', [
                'provider' => ['value' => 'codex', 'source' => 'group'],
                'model' => ['value' => 'gpt-6.1-sol', 'source' => 'group'],
                'effort' => ['value' => 'high', 'source' => 'group'],
            ])
            ->assertJsonPath('data.resolved_agents.reviewer.model', ['value' => 'claude-haiku-5-5', 'source' => 'group']);

        $this->patchJson('/api/v1/tasks/'.$group->id, ['implementer_provider' => null, 'implementer_model' => null, 'implementer_effort' => null])
            ->assertOk()
            ->assertJsonPath('data.resolved_agents.implementer', [
                'provider' => ['value' => 'claude', 'source' => 'gateway'],
                'model' => ['value' => 'claude-opus-5-5', 'source' => 'gateway'],
                'effort' => ['value' => 'medium', 'source' => 'gateway'],
            ]);

        // No-op update records no extra switch activity.
        $countBefore = Activity::query()->where('log_name', 'tasks')->where('description', 'agent settings switched')->count();
        $this->patchJson('/api/v1/tasks/'.$group->id, ['reviewer_model' => 'claude-haiku-5-5'])->assertOk();
        expect(Activity::query()->where('log_name', 'tasks')->where('description', 'agent settings switched')->count())->toBe($countBefore);

        // Ended groups refuse agent changes with tasks.group_closed.
        foreach (TaskGroupStatus::endedStatuses() as $ended) {
            $group->update(['status' => $ended]);
            $this->patchJson('/api/v1/tasks/'.$group->id, ['implementer_effort' => 'high'])
                ->assertStatus(409)->assertJsonPath('error.code', 'tasks.group_closed');
        }
    });

    it('refuses a provider or model absent from the AI router\'s authoritative snapshot at task:update time without recording a switch', function (): void {
        app(AiRouterSnapshotStore::class)->write(
            [
                new AiRouterAccount('claude-1', 'claude', 'claude', false, 'active', []),
                new AiRouterAccount('codex-1', 'codex', 'codex', false, 'active', []),
            ],
            '2026-12-01T00:00:00Z',
            [
                new AiRouterModel('claude-opus-5-5', 'claude'),
                new AiRouterModel('claude-sonnet-5-5', 'claude'),
                new AiRouterModel('gpt-6.1-sol', 'codex'),
            ],
        );
        $group = Task::topLevel()->create(['project_id' => $this->project->id, 'title' => 'Group', 'brief' => 'Brief', 'status' => TaskGroupStatus::Running]);

        // Unoffered model on a routed provider fails fast with tasks.copy_turn_model_unoffered.
        $this->patchJson('/api/v1/tasks/'.$group->id, ['implementer_provider' => 'claude', 'implementer_model' => 'claude-missing-99', 'implementer_effort' => 'high'])
            ->assertUnprocessable()
            ->assertJsonPath('error.code', 'tasks.copy_turn_model_unoffered')
            ->assertJsonPath('error.details.role', 'implementer')
            ->assertJsonPath('error.details.offered', ['claude-opus-5-5', 'claude-sonnet-5-5']);

        // Unrouted provider (antigravity absent from snapshot) fails fast too.
        $this->patchJson('/api/v1/tasks/'.$group->id, ['implementer_provider' => 'antigravity', 'implementer_model' => 'gemini-4-neon', 'implementer_effort' => 'high'])
            ->assertUnprocessable()
            ->assertJsonPath('error.code', 'tasks.copy_turn_model_unoffered')
            ->assertJsonPath('error.details.role', 'implementer');

        expect($group->refresh()->only(['implementer_agent_provider', 'implementer_agent_model', 'implementer_agent_effort']))->each->toBeNull()
            ->and(Activity::query()->where('log_name', 'tasks')->where('description', 'agent settings switched')->count())->toBe(0);

        // An offered model succeeds and records the switch.
        $this->patchJson('/api/v1/tasks/'.$group->id, ['implementer_provider' => 'claude', 'implementer_model' => 'claude-opus-5-5', 'implementer_effort' => 'high'])
            ->assertOk()
            ->assertJsonPath('data.resolved_agents.implementer', [
                'provider' => ['value' => 'claude', 'source' => 'group'],
                'model' => ['value' => 'claude-opus-5-5', 'source' => 'group'],
                'effort' => ['value' => 'high', 'source' => 'group'],
            ]);
        expect(Activity::query()->where('log_name', 'tasks')->where('description', 'agent settings switched')->count())->toBe(1);

        // Claude copy alias `opus` is accepted when `claude-opus-5-5` is offered by the router.
        $this->patchJson('/api/v1/tasks/'.$group->id, ['implementer_model' => 'opus'])->assertOk();

        // Exact Claude alias mapping: `opus` is refused when only `claude-opus-4-7` or literal `opus` is offered; `fable` is accepted when `claude-fable-5-2` is offered.
        app(AiRouterSnapshotStore::class)->write(
            [new AiRouterAccount('claude-1', 'claude', 'claude', false, 'active', [])],
            '2026-12-01T00:00:00Z',
            [new AiRouterModel('opus', 'claude'), new AiRouterModel('claude-opus-4-7', 'claude'), new AiRouterModel('claude-fable-5-2', 'claude')],
        );
        $this->patchJson('/api/v1/tasks/'.$group->id, ['implementer_model' => 'opus'])
            ->assertUnprocessable()->assertJsonPath('error.code', 'tasks.copy_turn_model_unoffered');
        $this->patchJson('/api/v1/tasks/'.$group->id, ['implementer_model' => 'fable'])->assertOk();
    });

    it('enforces enabled account availability, empty model lists, Google-owned Antigravity models, and base Antigravity model matching', function (): void {
        $group = Task::topLevel()->create(['project_id' => $this->project->id, 'title' => 'Group', 'brief' => 'Brief', 'status' => TaskGroupStatus::Running]);

        // pool_left: codex pool is gone even though a stale codex model remains in models -> codex refused (422).
        // Disabled codex account with a listed codex model -> codex refused (422).
        app(AiRouterSnapshotStore::class)->write(
            [
                new AiRouterAccount('claude-1', 'claude', 'claude', false, 'active', []),
                new AiRouterAccount('codex-disabled', 'codex', 'codex', true, 'disabled', []),
            ],
            '2026-12-01T00:00:00Z',
            [new AiRouterModel('claude-opus-5-5', 'claude'), new AiRouterModel('gpt-6.1-sol', 'codex')],
        );
        $this->patchJson('/api/v1/tasks/'.$group->id, ['implementer_provider' => 'codex', 'implementer_model' => 'gpt-6.1-sol', 'implementer_effort' => 'high'])
            ->assertUnprocessable()->assertJsonPath('error.code', 'tasks.copy_turn_model_unoffered');

        // Active codex pool with an empty model list refuses `never-offered-4398`.
        // Active antigravity pool with only tiered `gemini-4-neon-high` refuses `gemini-4-neon` (agy sends base model).
        // Google-owned non-Antigravity model `gemini-1.5-pro` is not mapped onto `antigravity`.
        app(AiRouterSnapshotStore::class)->write(
            [
                new AiRouterAccount('codex-1', 'codex', 'codex', false, 'active', []),
                new AiRouterAccount('ag-1', 'antigravity', 'ag', false, 'active', []),
            ],
            '2026-12-01T00:00:00Z',
            [new AiRouterModel('gemini-4-neon-high', 'google'), new AiRouterModel('gemini-1.5-pro', 'google')],
        );
        $this->patchJson('/api/v1/tasks/'.$group->id, ['implementer_provider' => 'codex', 'implementer_model' => 'never-offered-4398', 'implementer_effort' => 'high'])
            ->assertUnprocessable()->assertJsonPath('error.code', 'tasks.copy_turn_model_unoffered');
        $this->patchJson('/api/v1/tasks/'.$group->id, ['implementer_provider' => 'antigravity', 'implementer_model' => 'gemini-4-neon', 'implementer_effort' => 'high'])
            ->assertUnprocessable()->assertJsonPath('error.code', 'tasks.copy_turn_model_unoffered');
        expect(app(RoutedAgentClients::class)->offeredModels()['antigravity'] ?? [])->not->toContain('gemini-1.5-pro');

        // Active antigravity pool with Google-owned base `gemini-4-neon` is accepted.
        app(AiRouterSnapshotStore::class)->write(
            [new AiRouterAccount('ag-1', 'antigravity', 'ag', false, 'active', [])],
            '2026-12-01T00:00:00Z',
            [new AiRouterModel('gemini-4-neon', 'google')],
        );
        $this->patchJson('/api/v1/tasks/'.$group->id, ['implementer_provider' => 'antigravity', 'implementer_model' => 'gemini-4-neon', 'implementer_effort' => 'high'])
            ->assertOk();
    });

    it('reads a live copy model manifest through a bound fake SshExecutor without spawning native SSH in tests', function (): void {
        $node = Node::withoutEvents(fn (): Node => Node::query()->create([
            'name' => 'copy-node', 'status' => 'active', 'platform' => 'linux', 'public_ssh_host' => '10.44.0.71', 'wireguard_ip' => '10.44.0.71', 'user' => 'orbit',
        ]));
        $node->forceFill(['instance_bridge' => '10.253.0.0/24'])->saveQuietly();
        $instance = Instance::query()->create([
            'project_id' => $this->project->id, 'node_id' => $node->id, 'name' => 'task-copy', 'checkout_path' => '/var/lib/incus/rootfs/srv/workspace',
            'status' => InstanceState::Active, 'branch' => 'task-copy',
        ]);
        $runtime = InstanceRuntime::query()->create([
            'node_id' => $node->id, 'power_state' => 'running', 'runtime_version' => 'test', 'agent_version' => 'test', 'instance_id' => $instance->id,
            'incus_project' => 'orbit-instances', 'container_name' => 'instance-'.$instance->id, 'bridge_address' => '10.253.0.5', 'seed_commit' => str_repeat('a', 40),
        ]);

        // With NativeSshExecutor bound (default in tests), copyCatalog() never spawns a real ssh process.
        $runner = new class implements ProcessRunner
        {
            public int $calls = 0;

            public function run(ProcessInvocation $invocation): CommandResult
            {
                $this->calls++;

                return new CommandResult(1, '', 'unexpected native ssh', 1, false);
            }
        };
        app()->instance(ProcessRunner::class, $runner);

        expect(app(SshExecutor::class))->toBeInstanceOf(NativeSshExecutor::class)
            ->and(InstanceContainer::copyCatalog($runtime))->toBe(['models' => null, 'aliases' => []])
            ->and($runner->calls)->toBe(0);

        // With an explicit fake SshExecutor bound, the live SSH manifest fallback remains active and testable.
        $ssh = new class implements SshExecutor
        {
            public int $calls = 0;

            public ?string $host = null;

            public ?string $command = null;

            public function execute(SshConnection $connection, RemoteCommand $command): CommandResult
            {
                $this->calls++;
                $this->host = $connection->host;
                $this->command = $command->shellCommand();
                $payload = json_encode([
                    'manifest' => [
                        'providers' => [
                            'claudeAgent' => ['models' => [['slug' => 'claude-opus-5-5', 'aliases' => ['opus']]]],
                            'codex' => ['models' => [['slug' => 'gpt-6.1-sol']]],
                        ],
                    ],
                ], JSON_THROW_ON_ERROR);

                return new CommandResult(0, $payload, '', 1, false);
            }
        };
        app()->instance(SshExecutor::class, $ssh);

        expect(InstanceContainer::copyCatalog($runtime))->toBe([
            'models' => [
                'claude' => ['claude-opus-5-5', 'opus'],
                'codex' => ['gpt-6.1-sol'],
            ],
            'aliases' => [
                'claude' => ['opus' => 'claude-opus-5-5'],
            ],
        ])
            ->and($ssh->calls)->toBe(1)
            ->and($ssh->host)->toBe('10.44.0.71')
            ->and($ssh->command)->toContain('/home/agent/.t3/userdata/model-manifest.json');
    });
});

describe('the Project default of the copy turn agent', function (): void {
    it('sets and clears the six defaults with project:update, shows them, and resolves a group from them', function (): void {
        $group = Task::topLevel()->create(['project_id' => $this->project->id, 'title' => 'Group', 'brief' => 'Brief', 'status' => TaskGroupStatus::Backlog]);
        $defaults = ['task_implementer_provider' => 'claude', 'task_implementer_model' => 'claude-sonnet-5-5', 'task_implementer_effort' => 'low',
            'task_reviewer_provider' => 'claude', 'task_reviewer_model' => 'claude-haiku-5-5', 'task_reviewer_effort' => 'max'];

        $this->patchJson('/api/v1/projects/'.$this->project->id, $defaults)->assertOk();

        $shown = $this->getJson('/api/v1/projects/'.$this->project->id)->assertOk();
        foreach ($defaults as $key => $value) {
            $shown->assertJsonPath('data.'.$key, $value);
        }
        $this->getJson('/api/v1/tasks/'.$group->id)->assertOk()
            ->assertJsonPath('data.resolved_agents.reviewer.effort', ['value' => 'max', 'source' => 'project'])
            ->assertJsonPath('data.resolved_agents.implementer.model', ['value' => 'claude-sonnet-5-5', 'source' => 'project']);

        $this->patchJson('/api/v1/projects/'.$this->project->id, ['task_reviewer_effort' => null])->assertOk()->assertJsonPath('data.task_reviewer_effort', null);
        expect($this->project->refresh()->task_reviewer_model)->toBe('claude-haiku-5-5');
        $this->getJson('/api/v1/tasks/'.$group->id)->assertOk()->assertJsonPath('data.resolved_agents.reviewer.effort', ['value' => 'high', 'source' => 'gateway']);
    });
});
