<?php

declare(strict_types=1);

use App\Models\Activity;
use App\Models\Node;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;
use Illuminate\Http\Client\Request;
use Illuminate\Support\Facades\Http;

uses(LazilyRefreshDatabase::class);

beforeEach(function (): void {
    $gateway = Node::withoutEvents(fn (): Node => Node::query()->create([
        'name' => 'gateway', 'platform' => 'linux', 'status' => 'active', 'wireguard_ip' => '10.44.0.1',
        'public_ssh_host' => '10.44.0.1', 'user' => 'orbit',
    ]));
    $gateway->roles()->create(['role' => 'gateway', 'status' => 'active']);
    $this->withServerVariables(['REMOTE_ADDR' => $gateway->wireguard_ip]);
});

it('switches both Activity routes together after binding and authorizing the public request', function (): void {
    Http::fake(fn () => Http::response(['data' => 'private answer']));
    expect(config('orbit.rust_families'))->toBe('');
    $this->getJson('/api/v1/activities')->assertOk()->assertJsonPath('data', []);
    $id = Activity::query()->sole()->id;
    $this->getJson('/api/v1/activities/'.$id)->assertOk()->assertJsonPath('data.id', $id);
    Http::assertNothingSent();

    config(['orbit.rust_families' => 'activity', 'orbit.rust_socket' => '/test/activity.sock']);
    $this->getJson('/api/v1/activities')->assertOk()->assertJsonPath('data', 'private answer');
    $this->getJson('/api/v1/activities/'.$id)->assertOk()->assertJsonPath('data', 'private answer');
    $this->getJson('/api/v1/activities/absent')->assertNotFound();
    $this->withServerVariables(['REMOTE_ADDR' => '10.44.0.9'])
        ->getJson('/api/v1/activities', ['X-Orbit-Ingress-Peer' => '10.44.0.1'])->assertForbidden();
    Http::assertSentCount(2);
});

it('forwards only validated Activity filters including JSON input on GET', function (): void {
    config(['orbit.rust_families' => 'activity', 'orbit.rust_socket' => '/test/activity.sock']);
    Http::fake(fn () => Http::response(['data' => []]));
    $this->json('GET', '/api/v1/activities?limit=201&status=failed', [
        'limit' => 3, 'command' => '  node:list  ', 'unknown' => 'unused',
    ])->assertOk();
    Http::assertSent(fn (Request $request): bool => $request->method() === 'GET'
        && $request->url() === 'http://127.0.0.1/api/v1/activities?limit=3&status=failed&command=node%3Alist'
        && $request->body() === '');
    $this->getJson('/api/v1/activities?limit[]=2')->assertUnprocessable()->assertJsonPath('error.code', 'validation.failed');
    Http::assertSentCount(1);
});
