<?php

declare(strict_types=1);

use App\Domain\Proof\ProofBatchPlan;
use App\Domain\Proof\ProofCommitSource;
use App\Domain\Proof\ProofRuleKind;
use App\Domain\Proof\ProofSelectionList;
use App\Domain\Shared\ResourceOperationException;

/** The corpus tools/test_ci_proof_parser_parity.py runs against the CI planner. The Gateway is the reference. */
function proofParserCorpus(string $section): array
{
    $corpus = json_decode((string) file_get_contents(dirname(__DIR__, 6).'/tools/fixtures/proof-parser-parity.json'), true, flags: JSON_THROW_ON_ERROR);

    return $corpus[$section];
}

it('reads every selection list of the shared corpus as the planner must', function (): void {
    foreach (proofParserCorpus('selection') as $entry) {
        if ($entry['error'] ?? false) {
            expect(fn () => ProofSelectionList::parse($entry['list']))->toThrow(ResourceOperationException::class, null, $entry['name']);

            continue;
        }
        $list = ProofSelectionList::parse($entry['list']);
        foreach ($entry['paths'] as $path => $expected) {
            $rule = $list->match((string) $path);
            $value = match ($rule?->kind) {
                null => null,
                ProofRuleKind::Skip => 'skip',
                ProofRuleKind::Everything => '*',
                ProofRuleKind::None => 'none: '.$rule->reason,
                ProofRuleKind::Commands => implode(' ', $rule->commands),
            };
            expect($value)->toBe($expected, $entry['name'].': '.$path);
        }
    }
});

it('reads every proof YAML file of the shared corpus as the planner must', function (): void {
    foreach (proofParserCorpus('yaml') as $entry) {
        $source = Mockery::mock(ProofCommitSource::class);
        $source->shouldReceive('file')->with('head', 'cases.yaml')->andReturn($entry['text']);
        $read = fn (): array => (new ProofBatchPlan($source))->definition('head', 'cases.yaml');
        if ($entry['error'] ?? false) {
            expect($read)->toThrow(ResourceOperationException::class, null, $entry['name']);

            continue;
        }
        $spec = $read();
        expect($spec['command'] ?? null)->toBe($entry['command'], $entry['name'])
            ->and(($spec['cases'] ?? null) === [])->toBe($entry['empty_cases'], $entry['name']);
    }
});

it('reads every edit of the shared corpus as the planner expects', function (): void {
    foreach (proofParserCorpus('edits') as $entry) {
        $read = function (string $text): array {
            $source = Mockery::mock(ProofCommitSource::class);
            $source->shouldReceive('file')->with('head', 'cases.yaml')->andReturn($text);

            return (new ProofBatchPlan($source))->definition('head', 'cases.yaml');
        };
        $before = $read($entry['before']);
        if ($entry['gateway'] === 'error') {
            expect(fn () => $read($entry['after']))->toThrow(ResourceOperationException::class, null, $entry['name']);

            continue;
        }
        expect($read($entry['after']) === $before)->toBe($entry['gateway'] === 'same', $entry['name']);
    }
});
