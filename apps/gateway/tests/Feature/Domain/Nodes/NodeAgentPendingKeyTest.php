<?php

declare(strict_types=1);

use App\Domain\Nodes\NodeAgentPendingKey;
use App\Domain\Nodes\RustNodeAgentRekey;
use App\Domain\Shared\LifecycleStatus;
use App\Infrastructure\Nodes\NodeAgentSshExecutor;
use App\Models\Node;
use App\Models\Operation;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;
use Illuminate\Support\Facades\DB;
use Illuminate\Testing\TestResponse;

uses(LazilyRefreshDatabase::class);

function pendingKeyNode(?string $pendingSecret = 'pending-secret'): Node
{
    return Node::withoutEvents(function () use ($pendingSecret): Node {
        $node = Node::query()->create([
            'name' => 'rekey-target', 'status' => LifecycleStatus::Active, 'platform' => 'linux', 'public_ssh_host' => '10.44.0.9',
            'wireguard_ip' => '10.44.0.9', 'user' => 'orbit',
        ]);
        $node->forceFill(['ssh_host_fingerprint' => 'SHA256:fingerprint', 'agent_secret_hash' => hash('sha256', 'current-secret'),
            'agent_secret_pending_hash' => $pendingSecret === null ? null : hash('sha256', $pendingSecret)])->save();
        if ($pendingSecret !== null) {
            DB::table(NodeAgentPendingKey::Transfers)->insert(['node_id' => $node->id, 'verifier_hash' => hash('sha256', $pendingSecret), 'sealed' => 'sealed-fixture']);
        }

        return $node;
    });
}

function pendingKeyLogin(Node $node, string $secret): TestResponse
{
    return test()->withServerVariables(['REMOTE_ADDR' => $node->wireguard_ip])->withToken($secret)->getJson('/api/v1/agent/realtime');
}

it('accepts the current key while a key is pending and keeps both', function (): void {
    $node = pendingKeyNode();

    expect(pendingKeyLogin($node, 'current-secret')->status())->not->toBe(403);

    $node->refresh();
    expect($node->agent_secret_hash)->toBe(hash('sha256', 'current-secret'))
        ->and($node->agent_secret_pending_hash)->toBe(hash('sha256', 'pending-secret'))
        ->and(DB::table(NodeAgentPendingKey::Transfers)->count())->toBe(1);
});

it('promotes the pending key on its first login and then refuses the old key', function (): void {
    $node = pendingKeyNode();

    expect(pendingKeyLogin($node, 'pending-secret')->status())->not->toBe(403);

    $node->refresh();
    expect($node->agent_secret_hash)->toBe(hash('sha256', 'pending-secret'))
        ->and($node->agent_secret_pending_hash)->toBeNull()
        ->and(DB::table(NodeAgentPendingKey::Transfers)->count())->toBe(0);
    pendingKeyLogin($node, 'current-secret')->assertForbidden()->assertJsonPath('error.code', 'agent.secret_invalid');
    expect(pendingKeyLogin($node, 'pending-secret')->status())->not->toBe(403);
});

it('refuses a key that is neither current nor pending without changing either', function (): void {
    $node = pendingKeyNode();

    pendingKeyLogin($node, 'other-secret')->assertForbidden()->assertJsonPath('error.code', 'agent.secret_invalid');

    expect($node->refresh()->agent_secret_pending_hash)->toBe(hash('sha256', 'pending-secret'));
});

it('leaves a pending key that changed after the request loaded the Node', function (): void {
    $node = pendingKeyNode();
    $stale = Node::query()->findOrFail($node->id);
    $node->forceFill(['agent_secret_pending_hash' => hash('sha256', 'newer-secret')])->save();

    NodeAgentPendingKey::promoteOnLogin($stale);

    expect($node->refresh()->agent_secret_hash)->toBe(hash('sha256', 'current-secret'))
        ->and($node->agent_secret_pending_hash)->toBe(hash('sha256', 'newer-secret'))
        ->and(DB::table(NodeAgentPendingKey::Transfers)->count())->toBe(1);
});

it('refuses a rekey with node.executor_unavailable and records nothing when the Node has no enrolled recipient', function (): void {
    $node = pendingKeyNode(null);

    $this->artisan('orbit:node-agent-rekey', ['node' => $node->id])
        ->expectsOutputToContain('node.executor_unavailable')
        ->assertFailed();

    expect(Operation::query()->count())->toBe(0)
        ->and($node->refresh()->agent_secret_pending_hash)->toBeNull()
        ->and(DB::table(RustNodeAgentRekey::Transfers)->count())->toBe(0);
});

it('clears the pending key and its transfer when the agent converge records a new key', function (): void {
    $node = pendingKeyNode();
    $record = new ReflectionMethod(NodeAgentSshExecutor::class, 'recordSecret');

    $record->invoke(app(NodeAgentSshExecutor::class), $node, hash('sha256', 'converged-secret'));

    expect($node->refresh()->agent_secret_hash)->toBe(hash('sha256', 'converged-secret'))
        ->and($node->agent_secret_pending_hash)->toBeNull()
        ->and(DB::table(NodeAgentPendingKey::Transfers)->count())->toBe(0);
});
