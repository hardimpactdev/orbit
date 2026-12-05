<?php

declare(strict_types=1);

use App\Domain\Metrics\RustMetricsEnableAdmission;
use App\Models\Node;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;

uses(LazilyRefreshDatabase::class);

it('seals the Grafana credential to the recipient recorded on the Node, never to an environment map', function (): void {
    $public = sodium_crypto_box_publickey(sodium_crypto_box_keypair());
    $node = Node::withoutEvents(fn (): Node => Node::query()->create([
        'name' => 'metrics-recipient', 'platform' => 'linux', 'status' => 'active', 'wireguard_ip' => '10.44.0.3',
        'public_ssh_host' => '10.44.0.3', 'user' => 'orbit',
    ]));
    // An enrolled environment map no longer counts: only the converge-reported record does.
    config(['metrics.executor_recipients' => [$node->id => base64_encode($public)]]);

    expect(RustMetricsEnableAdmission::recipient($node))->toBeNull();

    $node->forceFill(['executor_database_recipient' => base64_encode($public)])->save();
    expect(RustMetricsEnableAdmission::recipient($node->refresh()))->toBe($public);

    $node->forceFill(['executor_database_recipient' => base64_encode(str_repeat('k', 31))])->save();
    expect(RustMetricsEnableAdmission::recipient($node->refresh()))->toBeNull();

    $node->forceFill(['executor_database_recipient' => str_repeat('!', 43).'='])->save();
    expect(RustMetricsEnableAdmission::recipient($node->refresh()))->toBeNull();
});
