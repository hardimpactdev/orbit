<?php

declare(strict_types=1);

use App\Domain\Extensions\ExtensionStore;
use App\Domain\Tasks\ModelCostEstimators;
use App\Domain\Tasks\TaskGroupMetricsRefresher;
use App\Domain\Tasks\ThreadUsage;
use App\Http\Mcp\JsonObjects;
use App\Models\Activity;
use App\Models\AgentThread;
use App\Models\Node;
use App\Models\Project;
use App\Models\Task;
use Carbon\CarbonImmutable;
use Illuminate\Database\QueryException;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;
use Illuminate\Support\Arr;
use Illuminate\Support\Facades\Http;
use Illuminate\Support\Facades\Queue;
use Illuminate\Testing\TestResponse;
use Orbit\Extensions\Conn\Models\ConnEnvironment;
use Orbit\Extensions\Conn\Models\ConnModelPrice;
use Orbit\Extensions\Conn\Models\ConnThreadUsage;

uses(LazilyRefreshDatabase::class);

beforeEach(function (): void {
    Queue::fake();
    Http::preventStrayRequests();
    app(ExtensionStore::class)->set('conn', true);
    $node = static fn (string $name, string $ip): Node => Node::withoutEvents(fn (): Node => Node::query()->create(['name' => $name, 'status' => 'active',
        'platform' => 'linux', 'public_ssh_host' => $ip, 'wireguard_ip' => $ip, 'user' => 'orbit']));
    $this->beast = $node('beast', '10.44.0.7');
    $this->phone = $node('phone', '10.44.0.77');
    $this->stranger = $node('stranger', '10.44.0.78');
    $this->phone->accessibleNodes()->attach($this->beast->id);
    $this->environment = ConnEnvironment::query()->create(['environment_id' => 'env-beast', 'label' => 'beast', 'url' => 'http://10.44.0.7:3773',
        'node_id' => $this->beast->id, 'admin_session' => 'host', 'admin_session_expires_at' => now()->addDays(20), 'registered_at' => now()]);
    $project = Project::query()->create(['name' => 'web', 'slug' => 'web', 'repository_url' => 'https://github.com/example/web.git', 'default_branch' => 'main', 'root' => 'public']);
    $this->group = Task::topLevel()->create(['project_id' => $project->id, 'title' => 'Group', 'brief' => 'Brief']);
});

/** @param array<string, mixed> $body */
function usageCall(Node $caller, string $method, string $thread, array $body = []): TestResponse
{
    return test()->withServerVariables(['REMOTE_ADDR' => $caller->wireguard_ip])->json($method, "/api/v1/conn/environments/env-beast/threads/{$thread}/usage", $body);
}

/**
 * A usage body as Conn Server sends it: input counts include the cache.
 *
 * @param  array<string, mixed>  $usage
 * @return array<string, mixed>
 */
function usageBody(string $thread, string $root, int $revision, array $usage = []): array
{
    return [
        'thread_id' => $thread, 'parent_thread_id' => $thread === $root ? null : $root, 'root_thread_id' => $root, 'revision' => $revision,
        'driver' => 'claudeAgent', 'provider_instance_id' => 'claude-main', 'model' => 'claude-opus-5-5',
        'usage' => [
            'status' => 'completed', 'tokens' => 1100, 'input_tokens' => 1000, 'cached_input_tokens' => 600, 'cache_creation_tokens' => 100,
            'output_tokens' => 100, 'reasoning_tokens' => 20, 'peak_context_tokens' => 900, 'model_calls' => 3, 'tool_uses' => 4, 'turn_count' => 1,
            'duration_ms' => 5000, 'cost_usd' => 0.5,
            'by_model' => ['claude-opus-5-5' => ['tokens' => 1100, 'input_tokens' => 1000, 'cached_input_tokens' => 600, 'output_tokens' => 100, 'model_calls' => 3, 'cost_usd' => 0.5]],
            ...$usage,
        ],
    ];
}

function usageAgent(Task $group, Node $node, string $externalId, string $role = 'implementer'): AgentThread
{
    return AgentThread::query()->create(['task_group_id' => $group->id, 'node_id' => $node->id, 'driver' => 't3', 'runtime_key' => 'node:'.$node->id,
        'external_id' => $externalId, 'role' => $role]);
}

/** @return array<string, mixed> */
function usageMetrics(AgentThread $thread): array
{
    return Arr::only($thread->fresh()?->toArray() ?? [], ['tokens', 'input_tokens', 'cached_input_tokens', 'cache_creation_tokens', 'output_tokens',
        'reasoning_tokens', 'model_calls', 'peak_context_tokens', 'tool_uses', 'duration_ms', 'cost_usd', 'usage_revision', 'usage_root_thread_id']);
}

it('takes the same node access as conn:thread:record, refuses a body for another thread, and records no Activity', function (): void {
    usageCall($this->stranger, 'POST', 'root', usageBody('root', 'root', 1))->assertForbidden()->assertJsonPath('error.code', 'node_access.required');
    usageCall($this->stranger, 'GET', 'root')->assertForbidden();
    usageCall($this->phone, 'POST', 'root', usageBody('other', 'other', 1))->assertStatus(422)->assertJsonPath('error.code', 'conn.thread_usage_thread_mismatch');
    usageCall($this->phone, 'POST', 'root', Arr::except(usageBody('root', 'root', 1), 'usage'))->assertStatus(422);
    usageCall($this->phone, 'POST', 'root', usageBody('root', 'root', 1, ['tokens' => '5']))->assertStatus(422);
    usageCall($this->phone, 'POST', 'root', usageBody('root', 'root', 1, ['cached_input_tokens' => 1001]))->assertStatus(422);
    usageCall($this->phone, 'POST', 'child', [...usageBody('child', 'root', 1), 'parent_thread_id' => null])->assertStatus(422);
    usageCall($this->phone, 'GET', 'root')->assertNotFound()->assertJsonPath('error.code', 'conn.thread_usage_missing');
    expect(ConnThreadUsage::query()->count())->toBe(0);

    usageCall($this->phone, 'POST', 'root', usageBody('root', 'root', 1))->assertCreated()
        ->assertJsonPath('data.usage.input_tokens', 1000)->assertJsonPath('data.family.revision', 1);
    usageCall($this->phone, 'GET', 'root')->assertOk()->assertJsonPath('data.thread_id', 'root');
    expect(Activity::query()->where('description', 'like', 'conn:thread:usage%')->count())->toBe(0);
});

it('keeps a thread row to its highest revision: a replay and a lower revision change nothing, another body of the same revision conflicts', function (): void {
    $agent = usageAgent($this->group, $this->beast, 'root');

    usageCall($this->phone, 'POST', 'root', usageBody('root', 'root', 2))->assertCreated();
    // The snapshot is stored as sent; the agent thread holds cache-exclusive input.
    expect(ConnThreadUsage::query()->sole()->usage['input_tokens'])->toBe(1000)
        ->and(usageMetrics($agent))->toBe(['tokens' => 1100, 'input_tokens' => 400, 'cached_input_tokens' => 600, 'output_tokens' => 100,
            'model_calls' => 3, 'peak_context_tokens' => 900, 'cost_usd' => 0.5, 'usage_revision' => 2, 'usage_root_thread_id' => null,
            'cache_creation_tokens' => 100, 'reasoning_tokens' => 20, 'tool_uses' => 4, 'duration_ms' => 5000])
        ->and($agent->fresh()?->by_model)->toBe(['claude-opus-5-5' => ['tokens' => 1100, 'input_tokens' => 400, 'cached_input_tokens' => 600,
            'cache_creation_tokens' => null, 'output_tokens' => 100, 'reasoning_tokens' => null, 'peak_context_tokens' => null,
            'model_calls' => 3, 'tool_uses' => null, 'turn_count' => null, 'duration_ms' => null, 'cost_usd' => 0.5]]);

    usageCall($this->phone, 'POST', 'root', usageBody('root', 'root', 2))->assertOk()->assertJsonPath('data.revision', 2);
    usageCall($this->phone, 'POST', 'root', usageBody('root', 'root', 1, ['tokens' => 50, 'input_tokens' => 40, 'cached_input_tokens' => 0, 'output_tokens' => 10]))
        ->assertOk()->assertJsonPath('data.revision', 2)->assertJsonPath('data.usage.tokens', 1100);
    usageCall($this->phone, 'POST', 'root', usageBody('root', 'root', 2, ['tokens' => 1200, 'output_tokens' => 200]))
        ->assertStatus(409)->assertJsonPath('error.code', 'conn.thread_usage_conflict');
    expect(usageMetrics($agent)['tokens'])->toBe(1100);

    // No cost sent for a priced model: estimated and stored (claude-opus-5-5: (1300*4 + 600*0.2 + 100*5 + 200*20)/1e6 = 0.00982).
    usageCall($this->phone, 'POST', 'root', usageBody('root', 'root', 3, ['tokens' => 2200, 'input_tokens' => 2000, 'output_tokens' => 200, 'cost_usd' => null, 'by_model' => null]))
        ->assertOk()->assertJsonPath('data.revision', 3)->assertJsonPath('data.usage.tokens', 2200);
    expect(usageMetrics($agent))->toMatchArray(['tokens' => 2200, 'input_tokens' => 1400, 'usage_revision' => 3])
        ->and($agent->fresh()?->cost_usd)->toEqualWithDelta(0.00982, 1e-9)
        ->and($agent->fresh()?->by_model)->toBeNull();
});

it('rolls children that arrive before their root into the family total on the root agent thread, and a child agent thread takes its own row', function (): void {
    $root = usageAgent($this->group, $this->beast, 'root');
    $child = usageAgent($this->group, $this->beast, 'child-a', 'reviewer');
    $elsewhere = usageAgent($this->group, $this->phone, 'root');

    usageCall($this->phone, 'POST', 'child-a', usageBody('child-a', 'root', 2))->assertCreated();
    usageCall($this->phone, 'POST', 'child-b', usageBody('child-b', 'root', 3, ['peak_context_tokens' => 4000, 'cost_usd' => 0.25, 'reasoning_tokens' => null,
        'by_model' => ['claude-haiku-5-5' => ['tokens' => 1100, 'cost_usd' => 0.25]]]))->assertCreated();
    expect(usageMetrics($root))->toMatchArray(['tokens' => 2200, 'usage_revision' => 5, 'peak_context_tokens' => 4000, 'reasoning_tokens' => 20]);

    usageCall($this->phone, 'POST', 'root', usageBody('root', 'root', 4))->assertCreated()
        ->assertJsonPath('data.family', ['root_thread_id' => 'root', 'revision' => 9, 'threads' => 3, 'usage' => [
            'tokens' => 3300, 'input_tokens' => 3000, 'cached_input_tokens' => 1800, 'output_tokens' => 300, 'model_calls' => 9,
            'cache_creation_tokens' => 300, 'reasoning_tokens' => 40, 'peak_context_tokens' => 4000, 'tool_uses' => 12, 'turn_count' => 3,
            'duration_ms' => 15000, 'cost_usd' => 1.25,
            'by_model' => [
                'claude-opus-5-5' => ['tokens' => 2200, 'input_tokens' => 2000, 'cached_input_tokens' => 1200, 'cache_creation_tokens' => null,
                    'output_tokens' => 200, 'reasoning_tokens' => null, 'peak_context_tokens' => null, 'model_calls' => 6,
                    'tool_uses' => null, 'turn_count' => null, 'duration_ms' => null, 'cost_usd' => 1],
                'claude-haiku-5-5' => ['tokens' => 1100, 'input_tokens' => null, 'cached_input_tokens' => null, 'cache_creation_tokens' => null,
                    'output_tokens' => null, 'reasoning_tokens' => null, 'peak_context_tokens' => null, 'model_calls' => null,
                    'tool_uses' => null, 'turn_count' => null, 'duration_ms' => null, 'cost_usd' => 0.25],
            ],
        ]]);

    expect(usageMetrics($root))->toMatchArray(['tokens' => 3300, 'input_tokens' => 1200, 'cached_input_tokens' => 1800, 'cost_usd' => 1.25,
        'usage_revision' => 9, 'usage_root_thread_id' => null])
        ->and(usageMetrics($child))->toMatchArray(['tokens' => 1100, 'input_tokens' => 400, 'usage_revision' => 2, 'usage_root_thread_id' => 'root'])
        // Only agent threads on the environment's Node match.
        ->and(usageMetrics($elsewhere)['tokens'])->toBeNull();
    usageCall($this->phone, 'GET', 'child-b')->assertOk()->assertJsonPath('data.parent_thread_id', 'root')->assertJsonPath('data.family.revision', 9);
});

it('applies already-stored usage immediately when an agent thread links later without another push', function (): void {
    usageCall($this->phone, 'POST', 'root', usageBody('root', 'root', 1))->assertCreated();
    usageCall($this->phone, 'POST', 'child', usageBody('child', 'root', 1))->assertCreated();

    $root = usageAgent($this->group, $this->beast, 'pending:1');
    $root->update(['external_id' => 'root']);
    $child = usageAgent($this->group, $this->beast, 'child', 'reviewer');

    expect(usageMetrics($root))->toMatchArray(['tokens' => 2200, 'usage_revision' => 2, 'usage_root_thread_id' => null])
        ->and(usageMetrics($child))->toMatchArray(['tokens' => 1100, 'usage_revision' => 1, 'usage_root_thread_id' => 'root']);
});

it('ignores stale pushes for unrelated roots and recomputes both families when a child moves roots', function (): void {
    $legacy = usageAgent($this->group, $this->beast, 'other-root');
    $legacy->update(['tokens' => 500, 'input_tokens' => 400, 'cached_input_tokens' => 0, 'output_tokens' => 100, 'model_calls' => 1]);
    $rootA = usageAgent($this->group, $this->beast, 'root-a');
    $rootB = usageAgent($this->group, $this->beast, 'root-b');

    usageCall($this->phone, 'POST', 'root-a', usageBody('root-a', 'root-a', 1))->assertCreated();
    usageCall($this->phone, 'POST', 'child', usageBody('child', 'root-a', 2))->assertCreated();
    expect(usageMetrics($rootA))->toMatchArray(['tokens' => 2200, 'usage_revision' => 3]);

    // A stale push naming another root must not touch that unrelated root's legacy agent.
    usageCall($this->phone, 'POST', 'child', usageBody('child', 'other-root', 1))->assertOk()->assertJsonPath('data.root_thread_id', 'root-a');
    expect(usageMetrics($legacy)['tokens'])->toBe(500);

    // A higher revision moving child to root-b updates both root-a and root-b.
    usageCall($this->phone, 'POST', 'child', usageBody('child', 'root-b', 3))->assertOk()->assertJsonPath('data.root_thread_id', 'root-b');
    expect(usageMetrics($rootA))->toMatchArray(['tokens' => 1100, 'usage_revision' => 1])
        ->and(usageMetrics($rootB))->toMatchArray(['tokens' => 1100, 'usage_revision' => 3]);
});

it('preserves per-model peak_context_tokens, tool_uses, turn_count, duration_ms and unknown costs across storage, conflict detection, and aggregation', function (): void {
    $modelA = [
        'tokens' => 1100, 'input_tokens' => 1000, 'cached_input_tokens' => 600, 'output_tokens' => 100,
        'peak_context_tokens' => 900, 'model_calls' => 3, 'tool_uses' => 4, 'turn_count' => 1, 'duration_ms' => 5000, 'cost_usd' => 0.5,
    ];
    usageCall($this->phone, 'POST', 'root', usageBody('root', 'root', 1, ['by_model' => ['claude-opus-5-5' => $modelA]]))->assertCreated()
        ->assertJsonPath('data.usage.by_model.claude-opus-5-5.duration_ms', 5000)
        ->assertJsonPath('data.family.usage.by_model.claude-opus-5-5.tool_uses', 4);

    // Changing only per-model duration_ms at the same revision must conflict (409).
    usageCall($this->phone, 'POST', 'root', usageBody('root', 'root', 1, ['by_model' => ['claude-opus-5-5' => [...$modelA, 'duration_ms' => 6000]]]))
        ->assertStatus(409)->assertJsonPath('error.code', 'conn.thread_usage_conflict');

    // Child with same priced model omitting cost_usd and cache_creation_tokens stays null; peak_context_tokens takes max.
    $modelB = [
        'tokens' => 500, 'input_tokens' => 400, 'cached_input_tokens' => 100, 'output_tokens' => 100,
        'peak_context_tokens' => 1500, 'model_calls' => 1, 'tool_uses' => 2, 'turn_count' => 1, 'duration_ms' => 2000, 'cost_usd' => null,
    ];
    usageCall($this->phone, 'POST', 'child', usageBody('child', 'root', 1, ['tokens' => 500, 'input_tokens' => 400, 'cached_input_tokens' => 100, 'output_tokens' => 100, 'cost_usd' => null, 'by_model' => ['claude-opus-5-5' => $modelB]]))
        ->assertCreated()
        ->assertJsonPath('data.family.usage.cost_usd', null)
        ->assertJsonPath('data.family.usage.by_model.claude-opus-5-5.peak_context_tokens', 1500)
        ->assertJsonPath('data.family.usage.by_model.claude-opus-5-5.tool_uses', 6)
        ->assertJsonPath('data.family.usage.by_model.claude-opus-5-5.turn_count', 2)
        ->assertJsonPath('data.family.usage.by_model.claude-opus-5-5.duration_ms', 7000)
        ->assertJsonPath('data.family.usage.by_model.claude-opus-5-5.cost_usd', null);

    // Zero-token snapshot with no cost preserves null cost_usd.
    $zeroAgent = usageAgent($this->group, $this->beast, 'zero');
    usageCall($this->phone, 'POST', 'zero', usageBody('zero', 'zero', 1, [
        'tokens' => 0, 'input_tokens' => 0, 'cached_input_tokens' => 0, 'output_tokens' => 0, 'model_calls' => 0, 'cost_usd' => null, 'by_model' => null,
    ]))->assertCreated()->assertJsonPath('data.family.usage.cost_usd', null);
    expect(usageMetrics($zeroAgent)['cost_usd'])->toBeNull();
});

it('rolls back the snapshot and root agent update atomically if a child agent write fails', function (): void {
    $root = usageAgent($this->group, $this->beast, 'root');
    $child = usageAgent($this->group, $this->beast, 'child', 'reviewer');
    usageCall($this->phone, 'POST', 'root', usageBody('root', 'root', 1))->assertCreated();
    usageCall($this->phone, 'POST', 'child', usageBody('child', 'root', 1))->assertCreated();

    $fail = true;
    AgentThread::updating(static function (AgentThread $thread) use ($child, &$fail): void {
        if ($fail && $thread->id === $child->id) {
            throw new RuntimeException('Simulated child write failure');
        }
    });

    try {
        usageCall($this->phone, 'POST', 'child', usageBody('child', 'root', 2, ['tokens' => 2000, 'input_tokens' => 1800, 'output_tokens' => 200]))
            ->assertStatus(500);
    } finally {
        $fail = false;
    }

    expect(ConnThreadUsage::query()->where('thread_id', 'child')->value('revision'))->toBe(1)
        ->and(usageMetrics($root))->toMatchArray(['tokens' => 2200, 'usage_revision' => 2])
        ->and(usageMetrics($child))->toMatchArray(['tokens' => 1100, 'usage_revision' => 1]);
});

it('keeps unrevisioned copy-turn results from displacing versioned families, guards child scope, and deduplicates group metrics', function (): void {
    $root = usageAgent($this->group, $this->beast, 'root');
    $child = usageAgent($this->group, $this->beast, 'child', 'reviewer');
    usageCall($this->phone, 'POST', 'root', usageBody('root', 'root', 1))->assertCreated();
    usageCall($this->phone, 'POST', 'child', usageBody('child', 'root', 1))->assertCreated();

    // Unrevisioned 5-field or rich copy-turn payload cannot displace a versioned family; unrevisioned rich payload applies on an unversioned thread.
    expect(ThreadUsage::turn(['tokens' => 1100, 'input_tokens' => 400, 'cached_input_tokens' => 600, 'output_tokens' => 100, 'model_calls' => 3], 2))->toBe([])
        ->and(ThreadUsage::turn(['tokens' => 1100, 'input_tokens' => 1000, 'cached_input_tokens' => 600, 'output_tokens' => 100, 'model_calls' => 3, 'status' => 'completed'], 2))->toBe([])
        ->and(ThreadUsage::turn(['tokens' => 1100, 'input_tokens' => 1000, 'cached_input_tokens' => 600, 'output_tokens' => 100, 'model_calls' => 3, 'status' => 'completed'], null))->toMatchArray(['tokens' => 1100, 'input_tokens' => 400])
        // Copy-turn family snapshot cannot overwrite a matched child's own row.
        ->and(ThreadUsage::turn(['revision' => 5, 'tokens' => 2200, 'input_tokens' => 2000, 'cached_input_tokens' => 1200, 'output_tokens' => 200, 'model_calls' => 6], 1, 'root'))->toBe([]);

    // TaskGroupMetricsRefresher counts matched children once (2200, not 3300).
    $refreshed = app(TaskGroupMetricsRefresher::class)->refresh($this->group->fresh());
    expect($refreshed->tokens)->toBe(2200);
});

it('clears an emptied root on child move, honors a former root\'s child membership, and preserves newer copy snapshots in an unchanged family', function (): void {
    $rootA = usageAgent($this->group, $this->beast, 'root-a');
    $rootB = usageAgent($this->group, $this->beast, 'root-b');

    // Only child arrives before root-a, then moves to root-b: root-a is emptied and cleared.
    usageCall($this->phone, 'POST', 'only-child', usageBody('only-child', 'root-a', 1))->assertCreated();
    expect(usageMetrics($rootA)['tokens'])->toBe(1100);
    usageCall($this->phone, 'POST', 'only-child', usageBody('only-child', 'root-b', 2))->assertOk();
    expect(usageMetrics($rootA)['tokens'])->toBeNull()
        ->and(usageMetrics($rootA)['usage_revision'])->toBeNull()
        ->and(usageMetrics($rootB)['tokens'])->toBe(1100);

    // Former root becomes a child of root-b while an older descendant still names it as root.
    $formerRoot = usageAgent($this->group, $this->beast, 'former-root');
    usageCall($this->phone, 'POST', 'descendant', usageBody('descendant', 'former-root', 1, ['tokens' => 600, 'input_tokens' => 500, 'cached_input_tokens' => 0, 'output_tokens' => 100]))->assertCreated();
    usageCall($this->phone, 'POST', 'former-root', usageBody('former-root', 'root-b', 2))->assertCreated();
    expect(usageMetrics($formerRoot))->toMatchArray(['tokens' => 1100, 'usage_revision' => 2, 'usage_root_thread_id' => 'root-b']);
    $formerRoot->delete();
    $lateFormerRoot = usageAgent($this->group, $this->beast, 'former-root', 'reviewer');
    expect(usageMetrics($lateFormerRoot))->toMatchArray(['tokens' => 1100, 'usage_revision' => 2, 'usage_root_thread_id' => 'root-b']);

    // Within an unchanged family, an older Conn push does not undo a newer copy snapshot.
    $rootC = usageAgent($this->group, $this->beast, 'root-c');
    $rootC->update(['tokens' => 5500, 'usage_revision' => 5, 'usage_root_thread_id' => null]);
    usageCall($this->phone, 'POST', 'root-c', usageBody('root-c', 'root-c', 2))->assertCreated();
    expect(usageMetrics($rootC))->toMatchArray(['tokens' => 5500, 'usage_revision' => 5]);
});

it('clears projected metrics on relink, respects the conn extension switch, keeps partial model cost unknown, and enforces wire-schema model maps', function (): void {
    usageCall($this->phone, 'POST', 'new-root', usageBody('new-root', 'new-root', 1))->assertCreated();

    // Direct relink clears old metrics and revision 8 so new-root's revision 1 applies.
    $agent = usageAgent($this->group, $this->beast, 'old-root');
    $agent->update(['tokens' => 8800, 'cost_usd' => 4.0, 'duration_ms' => 8000, 'tool_uses' => 17, 'usage_revision' => 8]);
    $agent->update(['external_id' => 'new-root']);
    expect(usageMetrics($agent))->toMatchArray(['tokens' => 1100, 'cost_usd' => 0.5, 'duration_ms' => 5000, 'tool_uses' => 4, 'usage_revision' => 1]);

    // Relinking to an unknown thread clears all old metrics instead of carrying them over.
    $agent->update(['external_id' => 'untracked-root']);
    expect(usageMetrics($agent)['tokens'])->toBeNull()
        ->and(usageMetrics($agent)['cost_usd'])->toBeNull()
        ->and(usageMetrics($agent)['duration_ms'])->toBeNull()
        ->and(usageMetrics($agent)['tool_uses'])->toBeNull();

    // Disabling Conn disables late-link projection.
    app(ExtensionStore::class)->set('conn', false);
    $disabled = usageAgent($this->group, $this->beast, 'new-root');
    expect(usageMetrics($disabled)['tokens'])->toBeNull();
    app(ExtensionStore::class)->set('conn', true);

    // Partial model usage (input+output without tokens or cost) keeps model cost unknown (null).
    usageCall($this->phone, 'POST', 'partial-root', usageBody('partial-root', 'partial-root', 1, [
        'by_model' => ['claude-opus-5-5' => ['tokens' => 1100, 'input_tokens' => 1000, 'output_tokens' => 100, 'cost_usd' => 0.5]],
    ]))->assertCreated();
    usageCall($this->phone, 'POST', 'partial-child', usageBody('partial-child', 'partial-root', 1, [
        'cost_usd' => null,
        'by_model' => ['claude-opus-5-5' => ['input_tokens' => 1000, 'output_tokens' => 100]],
    ]))->assertCreated()->assertJsonPath('data.family.usage.by_model.claude-opus-5-5.cost_usd', null);

    // Wire-schema model maps: {} stays {}, numeric string keys "123" work, lists and unknown fields 422.
    $emptyMap = usageCall($this->phone, 'POST', 'empty-map', usageBody('empty-map', 'empty-map', 1, ['by_model' => new stdClass]))->assertCreated();
    expect($emptyMap->getContent())->toContain('"by_model":{}');
    $emptyEntry = usageCall($this->phone, 'POST', 'empty-entry', usageBody('empty-entry', 'empty-entry', 1, ['by_model' => ['123' => new stdClass]]))->assertCreated();
    expect($emptyEntry->getContent())->toContain('"by_model":{"123":{}}');
    usageCall($this->phone, 'POST', 'bad-list', usageBody('bad-list', 'bad-list', 1, ['by_model' => []]))->assertStatus(422);
    usageCall($this->phone, 'POST', 'bad-entry', usageBody('bad-entry', 'bad-entry', 1, ['by_model' => ['m' => [1, 2]]]))->assertStatus(422);
    usageCall($this->phone, 'POST', 'bad-field', usageBody('bad-field', 'bad-field', 1, ['by_model' => ['m' => ['extra' => 1]]]))->assertStatus(422);
    usageCall($this->phone, 'POST', 'bad-empty-str', usageBody('bad-empty-str', 'bad-empty-str', 1, ['by_model' => '']))->assertStatus(422);
    usageCall($this->phone, 'POST', 'bad-ws-str', usageBody('bad-ws-str', 'bad-ws-str', 1, ['by_model' => '   ']))->assertStatus(422);

    // Stored raw JSON in conn_thread_usages and JsonObjects preserve {}, {"m":{}}, and {"0":{"tokens":10}}.
    $zeroKey = usageCall($this->phone, 'POST', 'zero-key', usageBody('zero-key', 'zero-key', 1, ['by_model' => (object) ['0' => ['tokens' => 10]]]))->assertCreated();
    expect($zeroKey->getContent())->toContain('"by_model":{"0":{"tokens":10}}')
        ->and((string) ConnThreadUsage::query()->where('thread_id', 'empty-map')->first()?->getRawOriginal('usage'))->toContain('"by_model":{}')
        ->and((string) ConnThreadUsage::query()->where('thread_id', 'empty-entry')->first()?->getRawOriginal('usage'))->toContain('"by_model":{"123":{}}')
        ->and((string) ConnThreadUsage::query()->where('thread_id', 'zero-key')->first()?->getRawOriginal('usage'))->toContain('"by_model":{"0":{"tokens":10}}')
        ->and(json_encode(JsonObjects::decode('{"by_model":{"0":{"tokens":10}}}'), JSON_THROW_ON_ERROR))->toBe('{"by_model":{"0":{"tokens":10}}}');

    // Copy-turn path rejects unkeyed model lists, list-valued entries, and undeclared fields.
    $baseTurn = ['revision' => 5, 'tokens' => 1200, 'input_tokens' => 1000, 'cached_input_tokens' => 0, 'output_tokens' => 200, 'model_calls' => 1];
    expect(ThreadUsage::turn([...$baseTurn, 'by_model' => [['tokens' => 10]]], 2))->toBe([])
        ->and(ThreadUsage::turn([...$baseTurn, 'by_model' => ['m' => [1, 2]]], 2))->toBe([])
        ->and(ThreadUsage::turn([...$baseTurn, 'by_model' => ['m' => ['extra' => 1]]], 2))->toBe([]);
});

it('preserves child usage when a sole root moves under another root and keeps metrics intact when a direct relink fails', function (): void {
    // Sole root moves under another root: its own 1100-token child projection survives empty-family cleanup.
    $soleRoot = usageAgent($this->group, $this->beast, 'sole-root');
    usageCall($this->phone, 'POST', 'sole-root', usageBody('sole-root', 'sole-root', 1))->assertCreated();
    expect(usageMetrics($soleRoot))->toMatchArray(['tokens' => 1100, 'usage_revision' => 1, 'usage_root_thread_id' => null]);
    usageCall($this->phone, 'POST', 'sole-root', usageBody('sole-root', 'parent-root', 2))->assertOk();
    expect(usageMetrics($soleRoot))->toMatchArray(['tokens' => 1100, 'usage_revision' => 2, 'usage_root_thread_id' => 'parent-root']);

    // Rejected direct relink (occupied external_id) leaves existing metrics untouched.
    $occupied = usageAgent($this->group, $this->beast, 'occupied-id');
    $keep = usageAgent($this->group, $this->beast, 'keep-id');
    $keep->update(['tokens' => 1300, 'input_tokens' => 1000, 'cached_input_tokens' => 0, 'output_tokens' => 300, 'model_calls' => 2]);
    expect(fn () => $keep->update(['external_id' => $occupied->external_id]))->toThrow(QueryException::class);
    expect(usageMetrics($keep)['tokens'])->toBe(1300);
});

it('estimates and freezes cost on Conn usage without provider cost, keeps replays frozen, and handles mixed/null/zero family members', function (): void {
    $this->travelTo(CarbonImmutable::parse('2026-05-01T12:00:00Z'));

    $rootAgent = usageAgent($this->group, $this->beast, 'est-root');
    // Seeded claude-opus-5-5: input=4, cached_input=0.2, cache_creation=5, output=20 per 1M
    // uncached = 1000 - 600 - 100 = 300 => (300*4 + 600*0.2 + 100*5 + 100*20) / 1_000_000 = 0.003820
    $noCostBody = usageBody('est-root', 'est-root', 1, [
        'cost_usd' => null,
        'by_model' => [
            'claude-opus-5-5' => [
                'tokens' => 1100,
                'input_tokens' => 1000,
                'cached_input_tokens' => 600,
                'cache_creation_tokens' => 100,
                'output_tokens' => 100,
                'model_calls' => 3,
                'cost_usd' => null,
            ],
        ],
    ]);
    $first = usageCall($this->phone, 'POST', 'est-root', $noCostBody)->assertCreated();
    expect($first->json('data.usage.cost_usd'))->toEqualWithDelta(0.003820, 1e-9)
        ->and($rootAgent->fresh()?->cost_usd)->toEqualWithDelta(0.003820, 1e-9);

    // Append a higher price later; identical replay at revision 1 keeps the frozen 0.003820 cost.
    $this->travelTo(CarbonImmutable::parse('2026-05-02T12:00:00Z'));
    ConnModelPrice::query()->create([
        'model' => 'claude-opus-5-5',
        'effective_from' => ConnModelPrice::storageKey(CarbonImmutable::parse('2026-05-02T00:00:00Z')),
        'input' => 30.0,
        'cached_input' => 3.0,
        'cache_creation' => 37.5,
        'output' => 150.0,
    ]);
    $replay = usageCall($this->phone, 'POST', 'est-root', $noCostBody)->assertOk();
    expect($replay->json('data.usage.cost_usd'))->toEqualWithDelta(0.003820, 1e-9)
        ->and($rootAgent->fresh()?->cost_usd)->toEqualWithDelta(0.003820, 1e-9);

    // Equal-revision copy turn never reprices the frozen cost on the agent thread.
    expect(ThreadUsage::turn(
        ['revision' => 1, 'tokens' => 1100, 'input_tokens' => 1000, 'cached_input_tokens' => 600, 'cache_creation_tokens' => 100, 'output_tokens' => 100, 'model_calls' => 3, 'cost_usd' => null],
        $rootAgent->fresh()?->usage_revision,
        null,
        'claude-opus-5-5',
        app(ModelCostEstimators::class),
        now()->utc(),
    ))->toBe([]);

    // Provider cost of 0.0 is preserved, never overwritten by an estimate.
    $zeroCost = usageCall($this->phone, 'POST', 'zero-provider', usageBody('zero-provider', 'zero-provider', 1, ['cost_usd' => 0.0]))->assertCreated();
    expect($zeroCost->json('data.usage.cost_usd'))->toEqual(0.0);

    // Unknown model freezes null; appending a price later does not change an identical replay.
    $unknownBody = [
        ...usageBody('unknown-thread', 'unknown-thread', 1, ['cost_usd' => null, 'by_model' => null]),
        'model' => 'unpriced-model',
    ];
    usageCall($this->phone, 'POST', 'unknown-thread', $unknownBody)->assertCreated()
        ->assertJsonPath('data.usage.cost_usd', null);
    ConnModelPrice::query()->create([
        'model' => 'unpriced-model',
        'effective_from' => ConnModelPrice::storageKey(CarbonImmutable::parse('2025-01-01T00:00:00Z')),
        'input' => 5.0,
        'cached_input' => 0.5,
        'cache_creation' => 5.0,
        'output' => 25.0,
    ]);
    usageCall($this->phone, 'POST', 'unknown-thread', $unknownBody)->assertOk()
        ->assertJsonPath('data.usage.cost_usd', null);

    // Mixed family: root (estimated 0.003820) + child with provider cost (0.25) + zero-usage child (even with 0.25 provider cost on both top-level and by_model) => 0.253820
    usageCall($this->phone, 'POST', 'est-child-paid', usageBody('est-child-paid', 'est-root', 1, ['cost_usd' => 0.25, 'by_model' => ['claude-opus-5-5' => ['tokens' => 1100, 'input_tokens' => 1000, 'cached_input_tokens' => 600, 'output_tokens' => 100, 'model_calls' => 3, 'cost_usd' => 0.25]]]))->assertCreated();
    $zeroChild = usageCall($this->phone, 'POST', 'est-child-zero', usageBody('est-child-zero', 'est-root', 1, [
        'tokens' => 0, 'input_tokens' => 0, 'cached_input_tokens' => 0, 'cache_creation_tokens' => 0, 'output_tokens' => 0, 'reasoning_tokens' => 0, 'model_calls' => 0, 'tool_uses' => 0, 'turn_count' => 0, 'cost_usd' => 0.25,
        'by_model' => ['claude-opus-5-5' => ['tokens' => 0, 'input_tokens' => 0, 'cached_input_tokens' => 0, 'cache_creation_tokens' => 0, 'output_tokens' => 0, 'model_calls' => 0, 'cost_usd' => 0.25]],
    ]))->assertCreated();
    expect($zeroChild->json('data.usage.cost_usd'))->toEqual(0.25)
        ->and($zeroChild->json('data.family.usage.by_model.claude-opus-5-5.cost_usd'))->toEqualWithDelta(0.253820, 1e-9)
        ->and($rootAgent->fresh()?->cost_usd)->toEqualWithDelta(0.253820, 1e-9);

    // Adding a child with zero top-level counts but unpriced by_model usage turns family cost null.
    usageCall($this->phone, 'POST', 'est-child-null', [
        ...usageBody('est-child-null', 'est-root', 1, [
            'tokens' => 0, 'input_tokens' => 0, 'cached_input_tokens' => 0, 'cache_creation_tokens' => 0, 'output_tokens' => 0, 'reasoning_tokens' => 0, 'model_calls' => 0, 'tool_uses' => 0, 'turn_count' => 0, 'cost_usd' => null,
            'by_model' => ['still-unpriced-model' => ['tokens' => 1_000_000, 'input_tokens' => 1_000_000, 'cached_input_tokens' => 0, 'cache_creation_tokens' => 0, 'output_tokens' => 0, 'cost_usd' => null]],
        ]),
        'model' => 'still-unpriced-model',
    ])->assertCreated();
    expect($rootAgent->fresh()?->cost_usd)->toBeNull();
});
