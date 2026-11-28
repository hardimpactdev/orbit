<?php

declare(strict_types=1);

use App\Domain\Engine\EngineRun;
use App\Domain\Routes\RouteDestroyEngineFlow;
use App\Domain\Routes\RouteFileGuards;
use App\Models\Operation;
use App\Models\OperationEngineStep;

// Swamp's writers (orbit_route_withdraw.merge_dns, mergeDns) write every catalog as the Gateway's canonical render, whatever order
// the file they merged into had. route.destroy and the clone withdrawal (one composition, RouteWithdrawalSteps) keep main's guard:
// the read digest passes as the admitted render, main's Swamp form or the canonical form, or as the desired file.
function swampCatalogFixture(string $name): array
{
    return json_decode((string) file_get_contents(base_path("tests/Fixtures/PrivateDns/{$name}.json")), true, 512, JSON_THROW_ON_ERROR);
}

/** route.destroy's catalog write after the read found `$live`, admitted from `$admitted`, toward `$desired`. */
function swampCatalogWrite(string $admitted, string $desired, string $live): array
{
    $records = "address=/other.example/10.44.0.8\n";
    $read = static fn (string $content): string => json_encode(['state' => 'present', 'type' => 'file', 'sha256' => hash('sha256', $content), 'uid' => 0, 'gid' => 0, 'mode' => '0644'], JSON_THROW_ON_ERROR);
    $operation = (new Operation)->forceFill(['id' => 51, 'kind' => 'route.destroy', 'input' => [
        'route_removal' => ['routes' => [['route_id' => 9, 'domain' => 'shop.orbit', 'replacement_of' => null]]],
        'route_lifecycle' => ['plan' => ['dns' => [['node_id' => 1, 'records' => "\n", 'catalog' => $desired]], 'retire_nodes' => [], 'pools' => [], 'retire' => [], 'cleanup' => []]],
        'route_guards' => ['1' => ['records' => hash('sha256', $records), 'catalog' => RouteFileGuards::catalogDigest($admitted),
            'catalog_file' => hash('sha256', $admitted), 'catalog_swamp' => hash('sha256', RouteFileGuards::swampCatalog($admitted))]],
    ]]);
    $run = new EngineRun(51, [
        'dnsread-0-records' => (new OperationEngineStep)->forceFill(['name' => 'dnsread-0-records', 'status' => 'done', 'output' => $read($records)]),
        'dnsread-0-catalog' => (new OperationEngineStep)->forceFill(['name' => 'dnsread-0-catalog', 'status' => 'done', 'output' => $read($live)]),
    ], 0, null);

    return app(RouteDestroyEngineFlow::class)->input($operation, 'dns-0', $run)['files'][1];
}

it('takes the catalog Swamp\'s canonical writers leave as admitted and as already desired, and refuses a changed answer', function (string $name): void {
    // Real writer output, from a requesters-first file, a records-first one, a LAN Route's withdrawal, and one that retires an answer.
    ['gateway_render' => $render, 'written' => $swamp] = swampCatalogFixture($name);
    $changed = (string) preg_replace('/"10\.44\.0\.8"/', '"10.44.0.99"', $swamp, 1);
    $admitted = swampCatalogWrite($render, "{}\n", $swamp);
    $desired = swampCatalogWrite("{\"requesters\":{}}\n", $render, $swamp);

    expect($swamp)->toBe(RouteFileGuards::canonicalCatalog($render))
        // Admitted: the read digest guards the write.
        ->and($admitted['from_sha256'])->toBe(hash('sha256', $swamp))
        // Already desired: the same bytes are written, so config.apply changes nothing.
        ->and($desired['from_sha256'])->toBe(hash('sha256', $swamp))
        ->and($desired['content']['blob']['content'])->toBe($swamp)
        // A changed answer keeps the admission digest, which the live file no longer holds: config.apply refuses.
        ->and($changed)->not->toBe($swamp)
        ->and(swampCatalogWrite($render, "{}\n", $changed)['from_sha256'])->toBe(hash('sha256', $render));
})->with(['swamp-requesters-first-catalog', 'swamp-withdrawal-plan-catalog', 'swamp-lan-withdrawal-catalog', 'swamp-lan-retired-catalog']);
