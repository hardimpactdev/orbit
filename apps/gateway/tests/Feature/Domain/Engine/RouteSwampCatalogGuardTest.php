<?php

declare(strict_types=1);

use App\Domain\Engine\EngineRun;
use App\Domain\Routes\RouteDestroyEngineFlow;
use App\Domain\Routes\RouteFileGuards;
use App\Models\Operation;
use App\Models\OperationEngineStep;

// A VPN Node's catalog as Swamp's real writers leave it (orbit_route_withdraw.merge_dns, mergeDns), beside the Gateway's render of
// the same state. route.destroy and the clone withdrawal (one composition, RouteWithdrawalSteps) read the catalog with file.read and
// write it with config.apply, guarded by the read digest only when it is the admitted state in the Gateway's or Swamp's bytes.
function swampCatalogFixture(string $name): array
{
    return json_decode((string) file_get_contents(base_path("tests/Fixtures/PrivateDns/{$name}.json")), true, 512, JSON_THROW_ON_ERROR);
}

/** route.destroy's DNS write after the reads found these records and catalog, with the admission's digests of `$admitted`. */
function swampCatalogGuard(string $admitted, string $live): ?string
{
    $records = "address=/other.example/10.44.0.8\n";
    $read = static fn (string $content): string => json_encode(['state' => 'present', 'type' => 'file', 'sha256' => hash('sha256', $content), 'uid' => 0, 'gid' => 0, 'mode' => '0644'], JSON_THROW_ON_ERROR);
    $operation = (new Operation)->forceFill(['id' => 51, 'kind' => 'route.destroy', 'input' => [
        'route_removal' => ['routes' => [['route_id' => 9, 'domain' => 'shop.orbit', 'replacement_of' => null]]],
        'route_lifecycle' => ['plan' => ['dns' => [['node_id' => 1, 'records' => "\n", 'catalog' => "{}\n"]], 'retire_nodes' => [], 'pools' => [], 'retire' => [], 'cleanup' => []]],
        'route_guards' => ['1' => ['records' => hash('sha256', $records), 'catalog' => RouteFileGuards::catalogDigest($admitted),
            'catalog_file' => hash('sha256', $admitted), 'catalog_swamp' => hash('sha256', RouteFileGuards::swampCatalog($admitted)),
            'catalog_accepted' => implode(',', RouteFileGuards::acceptedCatalogDigests($admitted))]],
    ]]);
    $run = new EngineRun(51, [
        'dnsread-0-records' => (new OperationEngineStep)->forceFill(['name' => 'dnsread-0-records', 'status' => 'done', 'output' => $read($records)]),
        'dnsread-0-catalog' => (new OperationEngineStep)->forceFill(['name' => 'dnsread-0-catalog', 'status' => 'done', 'output' => $read($live)]),
    ], 0, null);

    return app(RouteDestroyEngineFlow::class)->input($operation, 'dns-0', $run)['files'][1]['from_sha256'];
}

it('takes each catalog the real Swamp writers wrote for the admitted state on the first try, and refuses a changed answer', function (string $name): void {
    // Verbatim writer output: main's requesters-first catalog, a Route withdrawal's records-first one, and a LAN Route's
    // withdrawal (records, overrides first), alone and while a retired answer of the same requester goes.
    ['gateway_render' => $admitted, 'written' => $swamp] = swampCatalogFixture($name);
    $changed = preg_replace('/"10\.44\.0\.8"/', '"10.44.0.99"', $swamp, 1);

    expect(hash('sha256', $swamp))->not->toBe(hash('sha256', $admitted))
        ->and(swampCatalogGuard($admitted, $swamp))->toBe(hash('sha256', $swamp))
        ->and(swampCatalogGuard($admitted, $admitted))->toBe(hash('sha256', $admitted))
        // A changed answer keeps the admission digest, which the live file no longer holds: config.apply refuses.
        ->and($changed)->not->toBe($swamp)
        ->and(swampCatalogGuard($admitted, (string) $changed))->toBe(hash('sha256', $admitted));
})->with(['swamp-withdrawn-catalog', 'swamp-withdrawal-plan-catalog', 'swamp-lan-withdrawal-catalog', 'swamp-lan-retired-catalog']);

it('leaves no empty requester map after a Swamp LAN-Route withdrawal, also when a retired answer of the same requester goes', function (string $name): void {
    // The writers' fix: the requester the withdrawal empties goes, so the catalog's content equals the Gateway's render.
    $fixture = swampCatalogFixture($name);

    expect($fixture['written'])->not->toContain('"10.44.0.9":{}')
        ->and(RouteFileGuards::catalogDigest($fixture['written']))->toBe(RouteFileGuards::catalogDigest($fixture['gateway_render']));
})->with(['swamp-lan-withdrawal-catalog', 'swamp-lan-retired-catalog']);
