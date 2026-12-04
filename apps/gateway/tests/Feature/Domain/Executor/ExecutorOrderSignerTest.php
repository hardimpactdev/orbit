<?php

declare(strict_types=1);

use App\Domain\Executor\ExecutorOrderSigner;
use App\Domain\Executor\NftTableAdmission;
use App\Domain\Instances\InstanceEgress;
use App\Models\Operation;
use Illuminate\Support\Carbon;
use Orbit\Extensions\AiRouter\Domain\AiRouterModelForwarder;

/** A throwaway key for one test; nothing outside the test sees it. */
function executor_test_keypair(): array
{
    $pair = sodium_crypto_sign_keypair();

    return [sodium_crypto_sign_secretkey($pair), sodium_crypto_sign_publickey($pair)];
}

/** An Operation as the signer reads it: its id and its node_id. */
function executor_operation(?int $id = 42, ?int $nodeId = 7): Operation
{
    return (new Operation)->forceFill(['id' => $id, 'node_id' => $nodeId]);
}

/** @return array{0: array<string, mixed>, 1: string, 2: string} */
function executor_split(string $wire): array
{
    [$payload, $signature] = explode('.', $wire, 2);
    $bytes = base64_decode($payload, true);
    expect($bytes)->toBeString();

    return [json_decode((string) $bytes, true, flags: JSON_THROW_ON_ERROR), (string) $bytes, (string) base64_decode($signature, true)];
}

afterEach(fn () => Carbon::setTestNow());

it('signs an order for an Operation that verifies with its public key and holds exactly the ADR fields', function (): void {
    [$secret, $public] = executor_test_keypair();
    Carbon::setTestNow(Carbon::createFromTimestampMs(1_800_000_000_000));

    $order = (new ExecutorOrderSigner($secret))->sign(executor_operation(), 'proof.noop', '7');
    [$payload, $bytes, $signature] = executor_split($order->wire);

    expect(sodium_crypto_sign_verify_detached($signature, $bytes, $public))->toBeTrue()
        ->and(array_keys($payload))->toBe(['action', 'node', 'target', 'operation', 'nonce', 'expires_ms'])
        ->and($payload)->toMatchArray(['action' => 'proof.noop', 'node' => '7', 'target' => '7', 'operation' => '42'])
        ->and($order->operation)->toBe('42')
        ->and($payload['nonce'])->toBe($order->nonce)->toMatch('/\A[0-9a-f]{32}\z/')
        ->and($payload['expires_ms'])->toBe(1_800_000_005_000)->toBe($order->expiresMs);
});

it('builds the same payload bytes as the shared fixture that the executor verifies', function (string $file, int $expiry): void {
    $fixture = json_decode((string) file_get_contents(base_path('../agent/contract/fixtures/'.$file)), true, flags: JSON_THROW_ON_ERROR);
    $fields = $fixture['fields'];
    [, $bytes, $signature] = executor_split($fixture['wire']);

    expect(ExecutorOrderSigner::payload($fields['action'], $fields['node'], $fields['target'], $fields['operation'], $fields['nonce'], $fields['expires_ms'], input: $fields['input'] ?? []))->toBe($bytes)
        ->and(sodium_crypto_sign_verify_detached($signature, $bytes, (string) base64_decode($fixture['public_key'], true)))->toBeTrue()
        ->and($fields['expires_ms'] - $fixture['now_ms'])->toBe($expiry);
})->with([
    'proof' => ['executor-order.json', ExecutorOrderSigner::ExpiresAfterMs],
    'workspace read' => ['executor-instance-work-read.json', ExecutorOrderSigner::ReadExpiresAfterMs],
]);

it('signs a read with no Operation, for its target, expiring with the request that waits for it', function (): void {
    [$secret, $public] = executor_test_keypair();
    Carbon::setTestNow(Carbon::createFromTimestampMs(1_800_000_000_000));
    $signer = new ExecutorOrderSigner($secret);

    $order = $signer->signRead(7, 'instance.work_read', '12', ['project' => 'orbit-instances', 'name' => 'instance-12', 'budget_ms' => 2000]);
    [$payload, $bytes, $signature] = executor_split($order->wire);

    expect(sodium_crypto_sign_verify_detached($signature, $bytes, $public))->toBeTrue()
        ->and($payload)->toMatchArray(['action' => 'instance.work_read', 'node' => '7', 'target' => '12', 'operation' => 'read:12',
            'expires_ms' => 1_800_000_004_000])
        ->and($signer->signRead(7, 'instance.work_read', '12', [], 60_000)->expiresMs)->toBe(1_800_000_010_000)
        ->and($signer->signRead(7, 'instance.work_read', '12', [])->nonce)->not->toBe($order->nonce);
});

it('signs an Incus instance read for the Node, its project and name from the Gateway (ADR 0271 N3)', function (): void {
    [$secret, $public] = executor_test_keypair();
    $order = (new ExecutorOrderSigner($secret))->signRead(7, 'incus.instance.read', '7', ['project' => 'orbit-instances', 'name' => 'instance-12', 'timeout_seconds' => 3]);
    [$payload, $bytes, $signature] = executor_split($order->wire);

    expect(sodium_crypto_sign_verify_detached($signature, $bytes, $public))->toBeTrue()
        ->and($payload)->toMatchArray(['action' => 'incus.instance.read', 'node' => '7', 'target' => '7', 'operation' => 'read:7']);
});

it('signs a live WireGuard link read for the serving Node', function (): void {
    [$secret, $public] = executor_test_keypair();
    $input = ['interface' => 'wg0'];
    $order = (new ExecutorOrderSigner($secret))->signRead(7, 'wireguard.link.read', '7', $input);
    [$payload, $bytes, $signature] = executor_split($order->wire);

    expect(sodium_crypto_sign_verify_detached($signature, $bytes, $public))->toBeTrue()
        ->and($payload)->toMatchArray(['action' => 'wireguard.link.read', 'node' => '7', 'target' => '7', 'operation' => 'read:7'])
        ->and($payload['input'])->toBe($input);
});

it('signs an Incus volume list for the Node, its project, pool and name prefix from the Gateway (ADR 0271 N3)', function (): void {
    [$secret, $public] = executor_test_keypair();
    $order = (new ExecutorOrderSigner($secret))->signRead(7, 'incus.volume.list', '7', ['project' => 'orbit-instances', 'pool' => 'orbit-instances', 'name_prefix' => 'spare-inner-12-', 'timeout_ms' => 3000]);
    [$payload, $bytes, $signature] = executor_split($order->wire);

    expect(sodium_crypto_sign_verify_detached($signature, $bytes, $public))->toBeTrue()
        ->and($payload)->toMatchArray(['action' => 'incus.volume.list', 'node' => '7', 'target' => '7', 'operation' => 'read:7']);
});

it('signs the guest session terms and exact Incus target for the serving Node', function (): void {
    [$secret, $public] = executor_test_keypair();
    $signer = new ExecutorOrderSigner($secret);
    $input = [
        'at' => ['instance' => ['project' => 'copies', 'name' => 'copy-1']],
        'binary' => '/opt/conn-server',
        'home' => '/home/agent',
        'uid' => 1000,
        'gid' => 1000,
        'environment_id' => 'env-1',
        'session' => ['label' => 'Gateway', 'subject' => 'renew-42', 'scopes' => ['access:read'], 'ttl' => '30d',
            'seal_to' => $signer->sealRecipient()],
    ];
    $order = $signer->signStep(executor_operation(), 7, 'issue', 'conn.guest_session.issue', '7', $input);
    [$payload, $bytes, $signature] = executor_split($order->wire);

    expect(sodium_crypto_sign_verify_detached($signature, $bytes, $public))->toBeTrue()
        ->and($payload)->toMatchArray(['action' => 'conn.guest_session.issue', 'node' => '7', 'target' => '7', 'operation' => '42:issue'])
        ->and($payload['input'])->toBe($input);
});

it('signs the prior APT coordinate, hold and desired change for one Node', function (): void {
    [$secret, $public] = executor_test_keypair();
    $input = ['package' => 'tree', 'expected' => ['coordinate' => '2.1.1-2', 'held' => false],
        'desired' => ['state' => 'absent']];
    $order = (new ExecutorOrderSigner($secret))->signStep(executor_operation(), 7, 'remove', 'apt.apply', '7', $input);
    [$payload, $bytes, $signature] = executor_split($order->wire);

    expect(sodium_crypto_sign_verify_detached($signature, $bytes, $public))->toBeTrue()
        ->and($payload)->toMatchArray(['action' => 'apt.apply', 'node' => '7', 'target' => '7', 'operation' => '42:remove'])
        ->and($payload['input'])->toBe($input);
});

it('gives every order a new nonce', function (): void {
    [$secret] = executor_test_keypair();
    $signer = new ExecutorOrderSigner($secret);
    $nonces = array_map(fn (): string => $signer->sign(executor_operation(), 'proof.noop', '7')->nonce, range(1, 200));

    expect(array_unique($nonces))->toHaveCount(200);
});

it('refuses an unknown action and a target outside the executor form', function (string $action, string $target): void {
    [$secret] = executor_test_keypair();

    expect(fn () => (new ExecutorOrderSigner($secret))->sign(executor_operation(), $action, $target))->toThrow(InvalidArgumentException::class);
})->with([
    'unknown action' => ['hibernate', '7'],
    'bad character' => ['proof.noop', '7 8'],
    'empty target' => ['proof.noop', ''],
    'over 128 bytes' => ['proof.noop', str_repeat('a', 129)],
]);

it('signs only for an Operation with an id and a node_id', function (?int $id, ?int $nodeId): void {
    [$secret] = executor_test_keypair();

    expect(fn () => (new ExecutorOrderSigner($secret))->sign(executor_operation($id, $nodeId), 'proof.noop', '7'))
        ->toThrow(InvalidArgumentException::class, 'An executor order needs an Operation with an id and a node_id.');
})->with([
    'no node_id' => [42, null],
    'not saved' => [null, 7],
]);

it('keeps the largest possible order within 4 KB', function (): void {
    [$secret] = executor_test_keypair();
    $order = (new ExecutorOrderSigner($secret))->sign(executor_operation(PHP_INT_MAX, PHP_INT_MAX), 'proof.noop', str_repeat('a', 128));

    expect(strlen($order->wire))->toBeLessThanOrEqual(ExecutorOrderSigner::MaxWireBytes);
});

it('reads its key from the Gateway config and refuses a missing or malformed one', function (): void {
    [$secret, $public] = executor_test_keypair();
    config(['orbit.executor.signing_key' => base64_encode($secret)]);
    [, $bytes, $signature] = executor_split(ExecutorOrderSigner::fromConfig()->sign(executor_operation(), 'proof.noop', '7')->wire);
    expect(sodium_crypto_sign_verify_detached($signature, $bytes, $public))->toBeTrue();

    config(['orbit.executor.signing_key' => null]);
    expect(fn () => ExecutorOrderSigner::fromConfig())->toThrow(RuntimeException::class, 'ORBIT_EXECUTOR_SIGNING_KEY is not a base64 Ed25519 secret key.');
    config(['orbit.executor.signing_key' => base64_encode('short')]);
    expect(fn () => ExecutorOrderSigner::fromConfig())->toThrow(RuntimeException::class);
});

it('refuses a valid nftables table the caller does not own before it signs', function (string $action, string $target, array $input): void {
    [$secret] = executor_test_keypair();

    expect(fn () => (new ExecutorOrderSigner($secret))->sign(executor_operation(), $action, $target, input: $input))
        ->toThrow(InvalidArgumentException::class, 'The caller does not own nftables table ['.($input['table'] ?? '').'].');
})->with([
    'remove neighbor' => ['nft.table.ensure', '7:'.AiRouterModelForwarder::TableScope, ['family' => 'inet', 'table' => 'neighbor', 'state' => 'absent']],
    'remove filter' => ['nft.table.ensure', '7:'.AiRouterModelForwarder::TableScope, ['family' => 'inet', 'table' => 'filter', 'state' => 'absent']],
    'remove the bus guard' => ['nft.table.ensure', '7:'.InstanceEgress::TableScope, ['family' => 'inet', 'table' => 'orbit_bus_guard', 'state' => 'absent']],
    'replace neighbor' => ['nft.table.ensure', '7:'.AiRouterModelForwarder::TableScope, ['family' => 'inet', 'table' => 'neighbor', 'state' => 'present', 'chains' => []]],
    'read neighbor' => ['nft.counter.read', '7:'.AiRouterModelForwarder::TableScope, ['family' => 'inet', 'table' => 'neighbor']],
    'missing table' => ['nft.table.ensure', '7:'.AiRouterModelForwarder::TableScope, ['family' => 'inet', 'state' => 'absent']],
    'bare node removes the forwarder table' => ['nft.table.ensure', '7', ['family' => 'inet', 'table' => AiRouterModelForwarder::Table, 'state' => 'absent']],
    'bare node removes the egress table' => ['nft.table.ensure', '7', ['family' => 'inet', 'table' => InstanceEgress::Table, 'state' => 'absent']],
]);

it('refuses a counter read of an unowned table before it signs', function (): void {
    [$secret] = executor_test_keypair();

    expect(fn () => (new ExecutorOrderSigner($secret))->signRead(7, 'nft.counter.read', '7:'.AiRouterModelForwarder::TableScope, ['family' => 'inet', 'table' => 'neighbor']))
        ->toThrow(InvalidArgumentException::class, 'The caller does not own nftables table [neighbor].');
});

it('refuses one nftables caller signing the other caller\'s table', function (string $action, string $scope, string $table): void {
    [$secret] = executor_test_keypair();
    $input = $action === 'nft.counter.read'
        ? ['family' => 'inet', 'table' => $table]
        : ['family' => 'inet', 'table' => $table, 'state' => 'absent'];
    $signer = new ExecutorOrderSigner($secret);
    $target = '7:'.$scope;
    $message = 'The caller does not own nftables table ['.$table.'].';

    expect(fn () => $signer->sign(executor_operation(), $action, $target, input: $input))->toThrow(InvalidArgumentException::class, $message);
    expect(fn () => $signer->signRead(7, $action, $target, $input))->toThrow(InvalidArgumentException::class, $message);
    expect(fn () => $signer->signStep(executor_operation(), 7, 'table', $action, $target, $input))->toThrow(InvalidArgumentException::class, $message);
})->with([
    'forwarder removes the egress table' => ['nft.table.ensure', AiRouterModelForwarder::TableScope, InstanceEgress::Table],
    'egress removes the forwarder table' => ['nft.table.ensure', InstanceEgress::TableScope, AiRouterModelForwarder::Table],
    'forwarder reads the egress table' => ['nft.counter.read', AiRouterModelForwarder::TableScope, InstanceEgress::Table],
    'egress reads the forwarder table' => ['nft.counter.read', InstanceEgress::TableScope, AiRouterModelForwarder::Table],
]);

it('refuses a caller scope addressed to another node', function (): void {
    [$secret] = executor_test_keypair();

    expect(fn () => (new ExecutorOrderSigner($secret))->sign(executor_operation(42, 7), 'nft.table.ensure', '8:'.AiRouterModelForwarder::TableScope, input: ['family' => 'inet', 'table' => AiRouterModelForwarder::Table, 'state' => 'absent']))
        ->toThrow(InvalidArgumentException::class, 'The caller does not own nftables table ['.AiRouterModelForwarder::Table.'].');
});

it('signs removal and a counter read only for the table of that caller', function (string $action, string $scope, string $table): void {
    [$secret, $public] = executor_test_keypair();
    $input = $action === 'nft.counter.read'
        ? ['family' => 'inet', 'table' => $table]
        : ['family' => 'inet', 'table' => $table, 'state' => 'absent'];
    $target = '7:'.$scope;
    $signer = new ExecutorOrderSigner($secret);

    $order = $signer->sign(executor_operation(), $action, $target, input: $input);
    [$payload, $bytes, $signature] = executor_split($order->wire);
    $read = $signer->signRead(7, $action, $target, $input);
    [$readPayload, $readBytes, $readSignature] = executor_split($read->wire);

    expect(sodium_crypto_sign_verify_detached($signature, $bytes, $public))->toBeTrue()
        ->and($payload)->toMatchArray(['action' => $action, 'target' => $target, 'input' => $input])
        ->and(sodium_crypto_sign_verify_detached($readSignature, $readBytes, $public))->toBeTrue()
        ->and($readPayload)->toMatchArray(['action' => $action, 'target' => $target, 'operation' => 'read:'.$target, 'input' => $input]);
})->with([
    'remove the forwarder table' => ['nft.table.ensure', AiRouterModelForwarder::TableScope, AiRouterModelForwarder::Table],
    'remove the egress table' => ['nft.table.ensure', InstanceEgress::TableScope, InstanceEgress::Table],
    'read the forwarder table' => ['nft.counter.read', AiRouterModelForwarder::TableScope, AiRouterModelForwarder::Table],
    'read the egress table' => ['nft.counter.read', InstanceEgress::TableScope, InstanceEgress::Table],
]);

it('admits each nftables caller only its own table', function (): void {
    expect(NftTableAdmission::Tables)->toBe([
        AiRouterModelForwarder::TableScope => AiRouterModelForwarder::Table,
        InstanceEgress::TableScope => InstanceEgress::Table,
    ]);
});

it('still signs another action when its input names an nftables table', function (): void {
    [$secret, $public] = executor_test_keypair();

    $order = (new ExecutorOrderSigner($secret))->sign(executor_operation(), 'proof.noop', '7', input: ['table' => 'neighbor']);
    [$payload, $bytes, $signature] = executor_split($order->wire);

    expect(sodium_crypto_sign_verify_detached($signature, $bytes, $public))->toBeTrue()
        ->and($payload['input']['table'])->toBe('neighbor');
});

it('signs sleep and discard on Instance targets', function (string $action): void {
    [$secret, $public] = executor_test_keypair();
    $order = (new ExecutorOrderSigner($secret))->sign(executor_operation(), $action, '23');
    [$payload, $bytes, $signature] = executor_split($order->wire);
    expect($payload)->toMatchArray(['action' => $action, 'target' => '23'])
        ->and(sodium_crypto_sign_verify_detached($signature, $bytes, $public))->toBeTrue();
})->with(['sleep', 'wake', 'discard']);

it('signs the held reboot assessment reads for the selected Node', function (string $action, array $input): void {
    [$secret, $public] = executor_test_keypair();
    $order = (new ExecutorOrderSigner($secret))->signRead(7, $action, '7', $input);
    [$payload, $bytes, $signature] = executor_split($order->wire);

    expect(sodium_crypto_sign_verify_detached($signature, $bytes, $public))->toBeTrue()
        ->and($payload)->toMatchArray(['action' => $action, 'node' => '7', 'target' => '7', 'input' => $input]);
})->with([
    'marker time' => ['file.stat', ['path' => '/var/run/reboot-required']],
    'failed units' => ['systemd.unit.failed_list', ['timeout_seconds' => 4]],
]);

it('signs the Ingress probe status mode and IPv4 interface rule with their routing terms intact', function (): void {
    [$secret, $public] = executor_test_keypair();
    $signer = new ExecutorOrderSigner($secret);
    $probe = ['url' => 'https://ingress.example/', 'budget_ms' => 2000, 'method' => 'HEAD',
        'status' => 'non5xx', 'resolve' => 'ingress.example:443:192.0.2.10', 'ca' => '/etc/ssl/certs/orbit.pem'];
    $rule = ['action' => 'allow', 'interface_in' => 'orbit', 'source' => 'any', 'destination' => '10.253.0.12',
        'port' => 'any', 'protocol' => 'any', 'comment' => 'orbit:wireguard-members', 'ensure' => 'present'];

    foreach ([
        [$signer->signRead(12, 'http.probe', '12', $probe), 'http.probe', 'read:12', $probe],
        [$signer->signStep(executor_operation(), 12, 'target-member-trust', 'ufw.ensure_rule', '12', $rule),
            'ufw.ensure_rule', '42:target-member-trust', $rule],
    ] as [$order, $action, $operation, $input]) {
        [$payload, $bytes, $signature] = executor_split($order->wire);
        expect(sodium_crypto_sign_verify_detached($signature, $bytes, $public))->toBeTrue()
            ->and($payload)->toMatchArray(['action' => $action, 'node' => '12', 'target' => '12', 'operation' => $operation])
            ->and($payload['input'])->toBe($input);
    }
});
