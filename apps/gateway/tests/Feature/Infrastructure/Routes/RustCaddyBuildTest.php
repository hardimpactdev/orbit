<?php

declare(strict_types=1);

use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\Routes\RustCaddyBuild;
use App\Models\Node;
use Illuminate\Http\Client\Request;
use Illuminate\Support\Facades\Http;

it('submits the Node and pinned Operation version through the private console endpoint', function (): void {
    config([
        'orbit.rust_families' => 'route', 'orbit.rust_socket' => '/fixture/route.sock',
        'orbit.rust_engine_socket' => '/fixture/engine.sock',
        'operation_versions' => ['route.caddy_converge' => ['current' => 2]],
    ]);
    Http::fake(['http://127.0.0.1/internal/caddy-build' => Http::response(['operation_id' => 42], 202)]);

    expect(app(RustCaddyBuild::class)->admit((new Node)->forceFill(['id' => 7])))->toBe(42);
    Http::assertSent(static fn (Request $request): bool => $request->method() === 'POST'
        && $request->url() === 'http://127.0.0.1/internal/caddy-build'
        && $request->data() === ['node_id' => 7, 'operation_version' => 2]);
});

it('refuses to submit a Caddy build without a configured worker', function (): void {
    config(['orbit.rust_families' => 'route', 'orbit.rust_socket' => '/fixture/route.sock', 'orbit.rust_engine_socket' => '']);
    Http::fake();

    expect(fn () => app(RustCaddyBuild::class)->admit((new Node)->forceFill(['id' => 7])))
        ->toThrow(ResourceOperationException::class, 'The private Caddy publication handler and worker must both be configured.');
    Http::assertNothingSent();
});
