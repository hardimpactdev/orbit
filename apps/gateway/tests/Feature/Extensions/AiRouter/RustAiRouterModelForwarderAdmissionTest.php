<?php

declare(strict_types=1);

use App\Models\Node;
use Orbit\Extensions\AiRouter\Domain\AiRouterModelForwarder;
use Orbit\Extensions\AiRouter\Domain\AiRouterTaskGuard;
use Orbit\Extensions\AiRouter\Domain\RustAiRouterModelForwarderAdmission;

/** @return array{Node, Node, array<string,mixed>, array<string,mixed>} */
function forwarderWithdrawalFacts(): array
{
    $router = (new Node)->forceFill(['id' => 11, 'wireguard_ip' => '192.0.2.11']);
    $agent = (new Node)->forceFill(['id' => 22, 'wireguard_ip' => '192.0.2.22']);
    $intent = ['state' => 'absent', 'forwarder' => ['state' => 'absent', 'bridge' => 'incusbr0', 'address' => '198.51.100.1']];
    $live = [
        'account' => ['state' => 'present', 'user' => AiRouterModelForwarder::User, 'group' => AiRouterModelForwarder::User, 'uid' => 998],
        'forwarder-unit' => ['state' => 'present', 'type' => 'file', 'uid' => 0, 'gid' => 0, 'mode' => '0644', 'sha256' => str_repeat('a', 64)],
        'table-unit' => ['state' => 'absent'], 'caddyfile' => ['state' => 'absent'], 'ruleset' => ['state' => 'absent'],
        'configuration' => ['state' => 'present', 'type' => 'directory', 'uid' => 0],
        'service-state' => ['state' => 'present', 'type' => 'directory', 'uid' => 998],
    ];

    return [$router, $agent, $intent, $live];
}

it('proves the router guard idle before withdrawing forwarder protection on its agent Node', function (): void {
    [$router, $agent, $intent, $live] = forwarderWithdrawalFacts();
    $plan = app(RustAiRouterModelForwarderAdmission::class)->withdrawal($router, $agent, $intent, $live);

    expect(array_keys($plan))->toBe([
        'guard-port-idle', 'router-ssh-before', 'withdraw-forwarder-rule', 'stop-forwarder', 'stop-table-unit',
        'withdraw-table', 'remove-forwarder-unit', 'remove-configuration', 'remove-service-state', 'reload-unit-manager',
        'remove-forwarder-account', 'verify-forwarder-unit', 'verify-table-unit', 'verify-caddyfile', 'verify-ruleset',
        'verify-configuration', 'verify-service-state', 'verify-forwarder-account', 'verify-forwarder-idle',
        'router-ssh-after', 'guard-refused-after',
    ])->and($plan['guard-port-idle'])->toBe([
        'node' => 11, 'action' => 'tcp.listen.read', 'input' => ['port' => AiRouterTaskGuard::Port], 'expect' => ['state' => 'idle'],
    ])->and(array_unique(array_column(array_slice($plan, 1), 'node')))->toBe([22])
        ->and($plan['withdraw-table'])->toBe(['node' => 22, 'target' => '22:ai-router-forwarder', 'action' => 'nft.table.ensure',
            'input' => ['family' => 'inet', 'table' => AiRouterModelForwarder::Table, 'state' => 'absent']])
        ->and($plan['remove-forwarder-unit']['input']['from_revision'])->toBe([
            'sha256' => str_repeat('a', 64), 'uid' => 0, 'gid' => 0, 'mode' => '0644',
        ])->and($plan['remove-configuration']['input']['recursive'])->toBeFalse()
        ->and($plan['remove-service-state']['input']['recursive'])->toBeTrue()
        ->and($plan['guard-refused-after']['input'])->toMatchArray(['source' => '192.0.2.22', 'destination' => '192.0.2.11:8318'])
        ->and($plan['guard-refused-after']['expect_one_of']['state'])->toBe(['timed_out', 'refused'])
        ->and($plan['router-ssh-after']['expect_one_of']['state'])->toBe(['connected']);
});

it('does not open a withdrawal plan while the guard or forwarder is wanted', function (string $which): void {
    [$router, $agent, $intent, $live] = forwarderWithdrawalFacts();
    if ($which === 'guard') {
        $intent['state'] = 'present';
    } else {
        $intent['forwarder']['state'] = 'present';
    }

    expect(app(RustAiRouterModelForwarderAdmission::class)->withdrawal($router, $agent, $intent, $live))->toBeNull();
})->with(['guard', 'forwarder']);

it('leaves unowned or unexpected host state to the stock admission', function (string $resource, array $metadata): void {
    [$router, $agent, $intent, $live] = forwarderWithdrawalFacts();
    $live[$resource] = [...$live[$resource], ...$metadata];

    expect(app(RustAiRouterModelForwarderAdmission::class)->withdrawal($router, $agent, $intent, $live))->toBeNull();
})->with([
    'foreign account' => ['account', ['group' => 'www-data']],
    'unit symlink' => ['forwarder-unit', ['type' => 'symlink']],
    'foreign state directory' => ['service-state', ['uid' => 1000]],
]);

it('checks previously absent files without issuing a removal for them', function (): void {
    [$router, $agent, $intent, $live] = forwarderWithdrawalFacts();
    $live = array_fill_keys(array_keys($live), ['state' => 'absent']);
    $plan = app(RustAiRouterModelForwarderAdmission::class)->withdrawal($router, $agent, $intent, $live);

    expect(array_filter(array_keys($plan), fn (string $name): bool => str_starts_with($name, 'remove-')))->toBe([])
        ->and($plan['verify-forwarder-account']['expect'])->toBe(['state' => 'absent'])
        ->and($plan['verify-forwarder-unit']['expect'])->toBe(['state' => 'absent']);
});
