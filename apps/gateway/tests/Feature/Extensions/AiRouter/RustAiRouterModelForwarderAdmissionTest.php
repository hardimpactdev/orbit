<?php

declare(strict_types=1);

use App\Models\Node;
use Orbit\Extensions\AiRouter\Domain\AiRouterModelForwarder;
use Orbit\Extensions\AiRouter\Domain\AiRouterTaskGuard;
use Orbit\Extensions\AiRouter\Domain\RustAiRouterModelForwarderAdmission;
use Orbit\Extensions\AiRouter\Domain\RustAiRouterModelForwarderApply;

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

it('protects the first forwarder before admitting its source and verifies its private witness path', function (): void {
    [$router, $agent] = forwarderWithdrawalFacts();
    $witness = (new Node)->forceFill(['id' => 33, 'wireguard_ip' => '192.0.2.33']);
    $forwarder = app(AiRouterModelForwarder::class);
    $bridge = 'incusbr0';
    $address = '198.51.100.1';
    $guardSha = str_repeat('a', 64);
    $intent = ['state' => 'present', 'caddyfile' => 'prepared guard configuration', 'forwarder' => [
        'state' => 'present', 'bridge' => $bridge, 'address' => $address,
        'caddyfile' => $forwarder->caddyfile($address, 'http://192.0.2.11:8318', '192.0.2.44'),
        'ruleset' => $forwarder->ruleset('192.0.2.11', $bridge, $address),
    ]];
    $credentials = [
        'task-key' => ['path' => AiRouterTaskGuard::Directory.'/task.key', 'sha256' => str_repeat('b', 64)],
        'anchor-key' => ['path' => AiRouterTaskGuard::Directory.'/anchor.key', 'sha256' => str_repeat('c', 64)],
    ];
    $plan = app(RustAiRouterModelForwarderApply::class)->steps($router, $agent, $witness, $intent, $guardSha, 42, $credentials);
    $positions = array_flip(array_keys($plan));
    expect($positions['load-forwarder-protection'])->toBeLessThan($positions['start-forwarder'])
        ->and($positions['verify-forwarder-listener'])->toBeLessThan($positions['allow-forwarder-at-guard'])
        ->and($plan['apply-guard-sources']['input']['files'][0]['from_sha256'])->toBe($guardSha)
        ->and($plan['guard-current']['input']['credential_path'])->toBe(AiRouterTaskGuard::Directory.'/task.key')
        ->and($plan['verify-table-unit']['input']['budget_ms'])->toBe(1500)
        ->and($plan['verify-forwarder-unit']['input']['budget_ms'])->toBe(1500)
        ->and($plan['verify-guard-anchor-slot']['input'])->toBe($credentials['anchor-key'])
        ->and($plan['load-forwarder-protection']['target'])->toBe('22:ai-router-forwarder')
        ->and(array_column($plan['load-forwarder-protection']['input']['chains'], 'hook'))->toBe(['input', 'forward', 'output'])
        ->and($plan['allow-forwarder-at-guard']['input'])->toMatchArray(['source' => '192.0.2.22', 'position' => 1])
        ->and($plan['witness-guard-after']['node'])->toBe(33)
        ->and($plan['probe-relayed-http']['input']['status'])->toBe(401)
        ->and($plan['probe-relayed-http']['namespace_from'])->toBe('create-probe-namespace');

    foreach (['forward' => 'drop', 'output' => 'reset', 'input' => 'reset'] as $chain => $effect) {
        $baseline = $plan["read-{$chain}-{$effect}-counter"];
        $verified = $plan["verify-{$chain}-{$effect}"];
        expect($baseline)->toMatchArray(['expect' => [], 'capture' => true, 'counter_required' => ['chain' => $chain, 'rule' => 0]])
            ->and($verified)->toMatchArray(['expect' => [], 'counter_from' => [
                'step' => "read-{$chain}-{$effect}-counter", 'chain' => $chain, 'rule' => 0,
            ]]);
    }

    expect($plan['bridge-identity']['capture'])->toBeTrue()
        ->and($plan['create-probe-namespace']['receipt_expect'])->toBe(['state' => 'present'])
        ->and($plan['create-probe-pair']['receipt_expect'])->toBe(['state' => 'present'])
        ->and($plan['route-probe-return']['receipt_expect'])->toBe(['state' => 'present', 'destination' => '169.254.254.2/32'])
        ->and($plan['remove-probe-return-route']['cleanup_if_published'])->toBe('route-probe-return')
        ->and($plan['remove-probe-return-route']['cleanup_after'])->toBe('route-probe-return')
        ->and($plan['remove-probe-namespace']['cleanup_if_published'])->toBe('create-probe-namespace')
        ->and($plan['remove-probe-namespace']['cleanup_after'])->toBe('create-probe-namespace')
        ->and($positions['remove-probe-return-route'])->toBeLessThan($positions['remove-probe-pair'])
        ->and($positions['remove-probe-pair'])->toBeLessThan($positions['remove-probe-namespace'])
        ->and($plan['remove-probe-pair']['pair_from'])->toBe('create-probe-pair')
        ->and($plan['remove-probe-return-route']['input']['owner'])->toBe($plan['route-probe-return']['input']['owner'])
        ->and($plan['remove-probe-namespace']['input']['path'])->toBe($plan['create-probe-namespace']['input']['path']);
});
