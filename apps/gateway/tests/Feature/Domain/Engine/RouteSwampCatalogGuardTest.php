<?php

declare(strict_types=1);

use App\Domain\Engine\EngineRun;
use App\Domain\Operations\OperationStatus;
use App\Domain\Routes\RouteDestroyEngineFlow;
use App\Domain\Routes\RouteEngineFlow;
use App\Domain\Routes\RouteFileGuards;
use App\Domain\Routes\RouteUpdateEngineFlow;
use App\Models\Operation;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;

uses(LazilyRefreshDatabase::class);

// A VPN Node's catalog as Swamp's Route withdrawal wrote it (`records` first, each empty array `{}`): the real output of
// orbit_route_withdraw.merge_dns. Every Route kind writes private DNS with the guarded dns.publish_records, whose catalog guard is
// the admitted state's canonical digest, which the executor computes over the live file (dns::catalog_sha256): the Swamp bytes
// pass on the first try, and a catalog whose content changed refuses.
it('guards the first DNS write of route.create, route.update, route.destroy and the clone withdrawal by the admitted catalog\'s canonical digest, which Swamp\'s bytes match', function (): void {
    $fixture = json_decode((string) file_get_contents(base_path('tests/Fixtures/PrivateDns/swamp-withdrawal-plan-catalog.json')), true, 512, JSON_THROW_ON_ERROR);
    ['gateway_render' => $admitted, 'written' => $swamp] = $fixture;
    $records = "address=/other.example/10.44.0.8\n";
    $canonical = RouteFileGuards::catalogDigest($admitted);
    $changed = str_replace('"10.44.0.8"', '"10.44.0.9"', $swamp);

    $create = (new Operation)->forceFill(['id' => 41, 'kind' => 'route.create', 'input' => ['route_create' => ['dns' => [['node_id' => 1,
        'records' => "address=/shop.orbit/10.44.0.2\n", 'catalog' => "{}\n", 'from' => ['records' => hash('sha256', $records), 'catalog' => $canonical]]]]]]);
    $destroy = (new Operation)->forceFill(['id' => 51, 'kind' => 'route.destroy', 'input' => [
        'route_removal' => ['routes' => [['route_id' => 9, 'domain' => 'shop.orbit', 'replacement_of' => null]]],
        'route_lifecycle' => ['plan' => ['dns' => [['node_id' => 1, 'records' => "\n", 'catalog' => "{}\n"]], 'retire_nodes' => [], 'pools' => [], 'retire' => [], 'cleanup' => []]],
        'route_guards' => ['1' => ['records' => hash('sha256', $records), 'catalog' => $canonical]],
    ]]);
    $update = Operation::query()->forceCreate(['kind' => 'route.update', 'status' => OperationStatus::Running, 'target_type' => 'route', 'target_id' => 9,
        'node_id' => null, 'input' => ['route_update' => ['route_id' => 9, 'plan' => ['dns' => [['node_id' => 1, 'records' => "\n", 'catalog' => "{}\n"]]],
            'dns_guards' => [1 => ['records' => hash('sha256', $records), 'catalog' => $canonical]]]], 'state' => []]);
    $run = static fn (int $id): EngineRun => new EngineRun($id, [], 0, null);
    $catalogGuard = static fn (array $input): string => $input['catalog']['from_sha256'];

    // The clone withdrawal composes route.destroy's steps (RouteWithdrawalSteps), so its DNS input is route.destroy's.
    expect(hash('sha256', $swamp))->not->toBe(hash('sha256', $admitted))
        ->and(RouteFileGuards::catalogDigest($swamp))->toBe($canonical)
        ->and(RouteFileGuards::catalogDigest($changed))->not->toBe($canonical)
        ->and($catalogGuard(app(RouteEngineFlow::class)->input($create, 'dns-0', $run(41))))->toBe($canonical)
        ->and($catalogGuard(app(RouteDestroyEngineFlow::class)->input($destroy, 'dns-0', $run(51))))->toBe($canonical)
        ->and($catalogGuard(app(RouteUpdateEngineFlow::class)->input($update, 'dns-0', $run($update->id))))->toBe($canonical);
});

it('matches the catalog a Swamp LAN-Route withdrawal writes to the Gateway render by the canonical digest the guard sends', function (): void {
    // merge_dns's output once it drops the requester map the withdrawal empties (`"overrides":{}`), beside the Gateway's render.
    $fixture = json_decode((string) file_get_contents(base_path('tests/Fixtures/PrivateDns/swamp-lan-withdrawal-catalog.json')), true, 512, JSON_THROW_ON_ERROR);

    expect(hash('sha256', $fixture['written']))->not->toBe(hash('sha256', $fixture['gateway_render']))
        ->and(RouteFileGuards::catalogDigest($fixture['written']))->toBe(RouteFileGuards::catalogDigest($fixture['gateway_render']))
        ->and(RouteFileGuards::catalogDigest(str_replace('"overrides":{}', '"overrides":{"10.44.0.9":{}}', $fixture['written'])))
        ->not->toBe(RouteFileGuards::catalogDigest($fixture['gateway_render']));
});

it('matches the catalog a Swamp withdrawal writes while it retires a stale answer of the same requester to the Gateway render', function (): void {
    // mergeDns's output: the requester the withdrawal and withdrawRetired leave empty goes; the other requester's answer stays.
    $fixture = json_decode((string) file_get_contents(base_path('tests/Fixtures/PrivateDns/swamp-lan-retired-catalog.json')), true, 512, JSON_THROW_ON_ERROR);

    expect(RouteFileGuards::catalogDigest($fixture['written']))->toBe(RouteFileGuards::catalogDigest($fixture['gateway_render']));
});
