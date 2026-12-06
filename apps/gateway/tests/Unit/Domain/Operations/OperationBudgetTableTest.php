<?php

declare(strict_types=1);

use App\Domain\Operations\OperationBudgetTable;
use App\Domain\Proof\ProofBatchPlan;
use App\Domain\Proof\ProofChangedFile;
use App\Domain\Proof\ProofChangedFiles;
use App\Domain\Proof\ProofSelection;
use App\Domain\Proof\ProofSelectionList;
use Symfony\Component\Yaml\Yaml;

it('gives each kind a fixed number of seconds or the captured admission field', function (): void {
    foreach (OperationBudgetTable::SecondsByKind as $kind => $budget) {
        expect(is_int($budget) ? $budget > 0 : $budget === 'run_budget_seconds')->toBeTrue("{$kind} has an invalid budget");
    }
});

it('takes the longest fixed budget as the Swamp serve run cap', function (): void {
    $fixed = array_filter(OperationBudgetTable::SecondsByKind, is_int(...));

    expect(OperationBudgetTable::longestFixedSeconds())->toBe(max($fixed))->and(max($fixed))->toBeGreaterThanOrEqual(10800);
});

it('selects no proof for a budget-only change even when budgeted commands have cases files', function (): void {
    $root = dirname(base_path(), 2);
    $files = array_map(static fn (string $file): string => substr($file, strlen($root) + 1),
        glob($root.'/swamp/proof/*/*.cases.yaml') ?: []);
    $selected = ProofSelection::select((string) ProofSelectionList::checkoutText($root),
        new ProofChangedFiles(str_repeat('a', 40), [new ProofChangedFile('apps/gateway/app/Domain/Operations/OperationBudgetTable.php', 'modified')], true),
        false, ProofSelection::casesFiles($files), fn (string $file): array => Yaml::parseFile($root.'/'.$file));

    expect($selected->files())->toBe([])
        ->and($selected->everythingBecause)->toBeNull()
        ->and($selected->nothingToProve())->toBeTrue();
});

it('lets serve run the longest proof shard, whose budget the table does not hold', function (): void {
    // A proof shard captures its budget at admission, so the serve cap does not see it.
    expect(OperationBudgetTable::longestFixedSeconds())->toBeGreaterThanOrEqual(ProofBatchPlan::MaxShardSeconds);
});

it('holds every batch of instance:destroy at its own deadline within one proof.verify run', function (): void {
    $root = dirname(base_path(), 2);
    $file = Yaml::parseFile($root.'/swamp/proof/instance/destroy.cases.yaml');
    // A cases file's own batches follow the shared ones (docs/reference/verification-cases.mdx#file-keys).
    $batches = Yaml::parseFile($root.'/swamp/proof/batches.yaml')['batches'] + ($file['batches'] ?? []);
    $cases = $file['cases'];
    $used = array_values(array_unique(array_column($cases, 'batch')));
    $deadlines = array_sum(array_map(static fn (string $batch): int => $batches[$batch]['budget_seconds'] ?? 4680,
        array_filter($used, static fn (string $batch): bool => $batch !== 'fleet-deferred')));

    expect($used)->toContain('fresh-fleet', 'real-copy-shapes')
        ->and(OperationBudgetTable::SecondsByKind['proof.verify'])->toBeGreaterThan($deadlines);
});
