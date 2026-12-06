<?php

declare(strict_types=1);

use App\Domain\Nodes\NodeExecutorInput;
use App\Domain\Schedules\RustScheduleRun;
use App\Models\Node;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;

uses(LazilyRefreshDatabase::class);

function transient_recipient_node(?string $recipient): Node
{
    static $next = 2;
    $address = '10.44.9.'.$next++;
    $node = Node::withoutEvents(fn (): Node => Node::query()->create([
        'name' => 'transient-'.bin2hex(random_bytes(3)), 'platform' => 'linux', 'status' => 'active', 'wireguard_ip' => $address,
        'public_ssh_host' => $address, 'user' => 'orbit',
    ]));
    $node->forceFill(['executor_transient_recipient' => $recipient])->save();

    return $node;
}

function transient_recipient_of(Node $node): ?string
{
    return (new ReflectionMethod(RustScheduleRun::class, 'recipient'))->invoke(null, $node->id);
}

it('reads the recorded transient recipient first, the environment map only for a Node without one, and refuses a disagreement', function (): void {
    $recorded = base64_encode(str_repeat("\x01", SODIUM_CRYPTO_BOX_PUBLICKEYBYTES));
    $other = base64_encode(str_repeat("\x02", SODIUM_CRYPTO_BOX_PUBLICKEYBYTES));
    $node = transient_recipient_node($recorded);
    $fresh = transient_recipient_node(null);

    config()->set('orbit.schedule_transient_recipients', '{}');
    expect(transient_recipient_of($node))->toBe($recorded)
        ->and(transient_recipient_of($fresh))->toBeNull();

    config()->set('orbit.schedule_transient_recipients', json_encode([$node->id => $recorded, $fresh->id => $other], JSON_THROW_ON_ERROR));
    expect(transient_recipient_of($node))->toBe($recorded)
        ->and(transient_recipient_of($fresh))->toBe($other);

    config()->set('orbit.schedule_transient_recipients', json_encode([$node->id => $other], JSON_THROW_ON_ERROR));
    expect(transient_recipient_of($node))->toBeNull();
});

it('ships the exact transient exec catalogue and the recorded recipient in the executor intent', function (): void {
    $node = transient_recipient_node(base64_encode(str_repeat("\x03", SODIUM_CRYPTO_BOX_PUBLICKEYBYTES)));
    $catalogue = (string) file_get_contents(resource_path('agent/schedule-transient-profiles.json'));
    $transient = NodeExecutorInput::transient($node);

    expect(base64_decode($transient['transient_catalogue'], true))->toBe($catalogue)
        ->and($transient['transient_catalogue_sha256'])->toBe(hash('sha256', $catalogue))
        ->and($transient['transient_recipient'])->toBe($node->executor_transient_recipient);
});
