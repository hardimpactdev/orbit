<?php

declare(strict_types=1);

use App\Domain\Engine\EngineRun;
use App\Domain\Operations\OperationStatus;
use App\Domain\Routes\RouteDestroyEngineFlow;
use App\Domain\Routes\RouteEngineFlow;
use App\Domain\Routes\RouteFileGuards;
use App\Domain\Routes\RouteUpdateEngineFlow;
use App\Models\Operation;
use App\Models\OperationEngineStep;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;

uses(LazilyRefreshDatabase::class);

// A VPN Node's catalog as Swamp's Route withdrawal writes the admitted state (`records` first, each empty array `{}`): the real
// output of orbit_route_withdraw.merge_dns and mergeDns. Each Route kind's first DNS write must take it, and refuse changed content.
function swampCatalogFixture(): array
{
    return json_decode((string) file_get_contents(base_path('tests/Fixtures/PrivateDns/swamp-withdrawal-plan-catalog.json')), true, 512, JSON_THROW_ON_ERROR);
}

/** A run whose two DNS reads found the records as admitted and the catalog with these bytes. */
function swampCatalogRun(int $operation, string $records, string $catalog, string $readRecords, string $readCatalog): EngineRun
{
    $read = static fn (string $content): string => json_encode(['state' => 'present', 'type' => 'file', 'sha256' => hash('sha256', $content), 'uid' => 0, 'gid' => 0, 'mode' => '0644'], JSON_THROW_ON_ERROR);

    return new EngineRun($operation, [
        $readRecords => (new OperationEngineStep)->forceFill(['name' => $readRecords, 'status' => 'done', 'output' => $read($records)]),
        $readCatalog => (new OperationEngineStep)->forceFill(['name' => $readCatalog, 'status' => 'done', 'output' => $read($catalog)]),
    ], 0, null);
}

it('takes the admitted catalog as Swamp wrote it on the first DNS write of route.create, route.update and route.destroy, and refuses changed content', function (): void {
    ['gateway_render' => $admitted, 'written' => $swamp] = swampCatalogFixture();
    $records = "address=/other.example/10.44.0.8\n";
    $changed = str_replace('"10.44.0.8"', '"10.44.0.9"', $swamp);
    expect($swamp)->not->toBe($admitted)->and(hash('sha256', $swamp))->not->toBe(hash('sha256', $admitted));

    // route.create: config.apply guarded by the admission digests NativeRouteCreatePlan::dnsDigests records.
    $create = (new Operation)->forceFill(['id' => 41, 'kind' => 'route.create', 'input' => ['route_create' => ['dns' => [['node_id' => 1,
        'records' => "address=/shop.orbit/10.44.0.2\n", 'catalog' => "{}\n",
        'from' => ['records' => hash('sha256', $records), 'catalog' => hash('sha256', $admitted), ...RouteFileGuards::catalogForms($admitted)]]]]]]);
    $createGuard = fn (string $live): ?string => app(RouteEngineFlow::class)->input($create, 'dns-0',
        swampCatalogRun(41, $records, $live, 'dns-0-read-records', 'dns-0-read-catalog'))['files'][1]['from_sha256'];

    // route.destroy (and instance.destroy, which composes the same steps): config.apply guarded by RouteFileGuards::capture.
    $destroy = (new Operation)->forceFill(['id' => 51, 'kind' => 'route.destroy', 'input' => [
        'route_removal' => ['routes' => [['route_id' => 9, 'domain' => 'shop.orbit', 'replacement_of' => null]]],
        'route_lifecycle' => ['plan' => ['dns' => [['node_id' => 1, 'records' => "\n", 'catalog' => "{}\n"]], 'retire_nodes' => [], 'pools' => [], 'retire' => [], 'cleanup' => []]],
        'route_guards' => ['1' => ['records' => hash('sha256', $records), 'catalog' => RouteFileGuards::catalogDigest($admitted), ...RouteFileGuards::catalogForms($admitted)]],
    ]]);
    $destroyGuard = fn (string $live): ?string => app(RouteDestroyEngineFlow::class)->input($destroy, 'dns-0',
        swampCatalogRun(51, $records, $live, 'dnsread-0-records', 'dnsread-0-catalog'))['files'][1]['from_sha256'];

    // route.update: guarded dns.publish_records with the canonical digest; the executor hashes the live file the same way
    // (dns::catalog_sha256), so a key order never refuses and changed content does.
    $update = Operation::query()->forceCreate(['kind' => 'route.update', 'status' => OperationStatus::Running, 'target_type' => 'route', 'target_id' => 9,
        'node_id' => null, 'input' => ['route_update' => ['route_id' => 9, 'plan' => ['dns' => [['node_id' => 1, 'records' => "\n", 'catalog' => "{}\n"]]],
            'dns_guards' => [1 => ['records' => hash('sha256', $records), 'catalog' => RouteFileGuards::catalogDigest($admitted)]]]], 'state' => []]);
    $updateGuard = app(RouteUpdateEngineFlow::class)->input($update, 'dns-0', new EngineRun($update->id, [], 0, null))['catalog']['from_sha256'];

    expect($createGuard($swamp))->toBe(hash('sha256', $swamp))
        ->and($createGuard($admitted))->toBe(hash('sha256', $admitted))
        ->and($createGuard($changed))->toBe(hash('sha256', $admitted))
        ->and($destroyGuard($swamp))->toBe(hash('sha256', $swamp))
        ->and($destroyGuard($changed))->toBe(hash('sha256', $admitted))
        ->and($updateGuard)->toBe(RouteFileGuards::catalogDigest($swamp))
        ->and(RouteFileGuards::catalogDigest($changed))->not->toBe($updateGuard);
});
