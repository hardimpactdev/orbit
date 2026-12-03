<?php

declare(strict_types=1);

use App\Domain\Extensions\ExtensionStore;
use App\Domain\Operations\OperationStatus;
use App\Models\Node;
use App\Models\Operation;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;
use Illuminate\Testing\TestResponse;

uses(LazilyRefreshDatabase::class);

/* Who reads an Operation (docs/reference/operations.md#read-an-operation): access to its Node, or being the Node that requested it. */

function requesterNode(string $name, string $ip): Node
{
    return Node::withoutEvents(fn (): Node => Node::query()->create(['name' => $name, 'status' => 'active',
        'platform' => 'linux', 'wireguard_ip' => $ip, 'public_ssh_host' => $ip, 'user' => 'orbit']));
}

function requesterRead(Node $caller, Operation $operation): TestResponse
{
    return test()->withServerVariables(['REMOTE_ADDR' => $caller->wireguard_ip])->getJson('/api/v1/operations/'.$operation->id);
}

/** @param array<string, mixed> $attributes */
function requesterOperation(string $kind, string $targetType, Node $serving, array $attributes = []): Operation
{
    return Operation::query()->forceCreate(['kind' => $kind, 'target_type' => $targetType, 'target_id' => 7, 'node_id' => $serving->id,
        'input' => [], 'state' => [], 'status' => OperationStatus::Running, 'sequence' => 1, 'attempts' => 1, ...$attributes]);
}

beforeEach(function (): void {
    app(ExtensionStore::class)->set('conn', true);
    $this->serving = requesterNode('serving', '10.44.0.7');
    $this->elsewhere = requesterNode('elsewhere', '10.44.0.9');
    $this->requester = requesterNode('requester', '10.44.0.21');
    $this->sibling = requesterNode('sibling', '10.44.0.22');
    $this->isolated = requesterNode('isolated', '10.44.0.23');
    $this->requester->accessibleNodes()->attach($this->elsewhere->id);
    $this->sibling->accessibleNodes()->attach($this->serving->id);
});

describe('a Conn Operation', function (): void {
    it('reads for a Node with access to its Node, its requester with access to any Node, and no other caller', function (string $kind, string $targetType): void {
        $operation = requesterOperation($kind, $targetType, $this->serving, ['input' => ['caller_node_id' => $this->requester->id]]);

        requesterRead($this->sibling, $operation)->assertOk()->assertJsonPath('data.id', $operation->id);
        requesterRead($this->requester, $operation)->assertOk()->assertJsonPath('data.id', $operation->id);
        requesterRead($this->isolated, $operation)->assertForbidden()->assertJsonPath('error.code', 'node_access.required');
        // A caller with access elsewhere that did not request it is refused as any other caller.
        $this->isolated->accessibleNodes()->attach($this->elsewhere->id);
        requesterRead($this->isolated, $operation)->assertForbidden()->assertJsonPath('error.code', 'node_access.required');
        // Its requester without any access edge is refused.
        $this->requester->accessibleNodes()->detach();
        requesterRead($this->requester, $operation)->assertForbidden()->assertJsonPath('error.code', 'node_access.required');
    })->with([
        'pairing create' => ['conn.pairing_create', 'conn_pairing'],
        'pairing revoke' => ['conn.pairing_revoke', 'conn_pairing_node'],
        'gateway sessions revoke' => ['conn.gateway_sessions_revoke', 'conn_environment'],
        'environment renew' => ['conn.environment_renew', 'conn_environment'],
        'session hold' => ['conn.session_hold', 'conn_pairing'],
    ]);

    it('does not read for its requester when the target type is not the kind\'s', function (): void {
        $operation = requesterOperation('conn.pairing_create', 'instance', $this->serving, ['input' => ['caller_node_id' => $this->requester->id]]);

        requesterRead($this->requester, $operation)->assertForbidden();
    });
});

describe('an instance lifecycle Operation', function (): void {
    it('reads for the Node that admitted it with access to any Node', function (string $kind): void {
        $operation = requesterOperation($kind, 'instance', $this->serving, ['triggered_by' => 'node:'.$this->requester->id]);

        requesterRead($this->requester, $operation)->assertOk();
        requesterRead($this->sibling, $operation)->assertOk();
        requesterRead($this->isolated, $operation)->assertForbidden();
        $this->isolated->accessibleNodes()->attach($this->elsewhere->id);
        requesterRead($this->isolated, $operation)->assertForbidden();
        $this->requester->accessibleNodes()->detach();
        requesterRead($this->requester, $operation)->assertForbidden();
    })->with(['create' => ['instance.create'], 'finalize' => ['instance.finalize'], 'complete' => ['instance.complete']]);

    it('reads a completion for the Node that created the clone, which admitted the first completion', function (): void {
        requesterOperation('instance.create', 'instance', $this->serving, ['triggered_by' => 'node:'.$this->requester->id]);
        $completion = requesterOperation('instance.complete', 'instance', $this->serving, ['triggered_by' => 'node:'.$this->sibling->id]);

        requesterRead($this->requester, $completion)->assertOk();
        requesterRead($this->isolated, $completion)->assertForbidden();
    });

    it('reads a removal for the Node that started it through Conn only', function (): void {
        $started = requesterOperation('instance.destroy', 'instance', $this->serving,
            ['triggered_by' => 'node:'.$this->requester->id, 'state' => ['conn_destroy_caller_node_id' => $this->requester->id]]);
        $other = requesterOperation('instance.destroy', 'instance', $this->serving, ['triggered_by' => 'node:'.$this->requester->id]);

        requesterRead($this->requester, $started)->assertOk();
        requesterRead($this->requester, $other)->assertForbidden();
        requesterRead($this->sibling, $started)->assertOk();
    });

    it('does not widen to a kind outside the requester allowlist', function (): void {
        $operation = requesterOperation('database.create', 'database', $this->serving,
            ['triggered_by' => 'node:'.$this->requester->id, 'input' => ['caller_node_id' => $this->requester->id]]);

        requesterRead($this->requester, $operation)->assertForbidden();
        requesterRead($this->sibling, $operation)->assertOk();
    });
});

function requesterCancel(Node $caller, Operation $operation): TestResponse
{
    return test()->withServerVariables(['REMOTE_ADDR' => $caller->wireguard_ip])->call('POST', '/api/v1/operations/'.$operation->id.'/cancel',
        [], [], [], ['CONTENT_TYPE' => 'application/json', 'HTTP_ACCEPT' => 'application/json'], '{}');
}

describe('the cancel of an Operation', function (): void {
    it('admits its requester with access to any Node for the kinds a requester cancels, and no other caller without access to its Node', function (string $kind, string $targetType): void {
        $operation = requesterOperation($kind, $targetType, $this->serving,
            ['triggered_by' => 'node:'.$this->requester->id, 'input' => ['caller_node_id' => $this->requester->id]]);

        requesterCancel($this->isolated, $operation)->assertForbidden()->assertJsonPath('error.code', 'node_access.required');
        $this->isolated->accessibleNodes()->attach($this->elsewhere->id);
        requesterCancel($this->isolated, $operation)->assertForbidden()->assertJsonPath('error.code', 'node_access.required');
        expect($operation->refresh()->cancel_requested_at)->toBeNull();

        requesterCancel($this->requester, $operation)->assertOk()->assertJsonPath('data.id', $operation->id)->assertJsonPath('data.cancel_requested', true);
        // A Node with access to the Operation's Node cancels as it did before.
        $other = requesterOperation($kind, $targetType, $this->serving, ['input' => ['caller_node_id' => $this->requester->id]]);
        requesterCancel($this->sibling, $other)->assertOk()->assertJsonPath('data.cancel_requested', true);
    })->with([
        'pairing create' => ['conn.pairing_create', 'conn_pairing'],
        'environment renew' => ['conn.environment_renew', 'conn_environment'],
        'create' => ['instance.create', 'instance'],
        'complete' => ['instance.complete', 'instance'],
    ]);

    it('does not admit a requester without access to its Node for a removal or a finalize', function (string $kind): void {
        $operation = requesterOperation($kind, 'instance', $this->serving, [
            'triggered_by' => 'node:'.$this->requester->id, 'state' => ['conn_destroy_caller_node_id' => $this->requester->id],
        ]);

        requesterCancel($this->requester, $operation)->assertForbidden()->assertJsonPath('error.code', 'node_access.required');
        expect($operation->refresh()->cancel_requested_at)->toBeNull();
        requesterRead($this->requester, $operation)->assertOk();
    })->with(['removal' => ['instance.destroy'], 'finalize' => ['instance.finalize']]);

    it('does not admit a launch Operation to anyone', function (): void {
        $operation = requesterOperation('conn.launch', 'conn_launch', $this->serving, ['input' => ['caller_node_id' => $this->requester->id]]);

        requesterCancel($this->sibling, $operation)->assertNotFound();
        requesterCancel($this->requester, $operation)->assertNotFound();
    });
});

it('requires enabled Conn only for requester access to show and cancel', function (): void {
    app(ExtensionStore::class)->set('conn', false);
    $operation = requesterOperation('instance.create', 'instance', $this->serving, ['triggered_by' => 'node:'.$this->requester->id]);

    requesterRead($this->requester, $operation)->assertConflict()->assertJsonPath('error.code', 'extension.disabled');
    requesterCancel($this->requester, $operation)->assertConflict()->assertJsonPath('error.code', 'extension.disabled');
    expect($operation->refresh()->cancel_requested_at)->toBeNull();
    requesterRead($this->isolated, $operation)->assertForbidden();
    requesterRead($this->sibling, $operation)->assertOk();
    requesterCancel($this->sibling, $operation)->assertOk()->assertJsonPath('data.cancel_requested', true);
});
