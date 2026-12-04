<?php

declare(strict_types=1);

use App\Domain\Proof\ProofChangedFile;
use App\Domain\Proof\ProofChangedFiles;
use App\Domain\Proof\ProofSelection;
use App\Domain\Proof\ProofSelectionList;

it('ignores a stale historical name when only the mapping changed', function (string $headRule): void {
    $file = 'swamp/proof/gateway/release-deploy.cases.yaml';
    $path = 'apps/gateway-rust/swamp/service-packaging/install.sh';
    $command = 'gateway:release:deploy';
    $readSpec = fn (string $path): array => ['command' => $command, 'cases' => [['id' => 'invalid-commit']]];
    $changes = new ProofChangedFiles(str_repeat('a', 40), [
        new ProofChangedFile($path, 'modified'),
        new ProofChangedFile(ProofSelectionList::Path, 'modified'),
    ], true);
    $history = [['list' => "$path gateway:release-deploy", 'paths' => [$path], 'readSpec' => $readSpec]];

    $earlier = ProofSelection::earlier($history, $changes->paths(), [$file], $readSpec);
    $headList = "$path $headRule\n".ProofSelectionList::Path.' skip';
    $result = ProofSelection::select($headList, $changes, false, [$file], $readSpec, $earlier);

    expect($earlier['commands'])->toBe([])
        ->and($result->cases)->toBe($headRule === 'skip' ? [] : [['command' => $command, 'file' => $file]]);
})->with(['corrected spelling' => 'gateway:release:deploy', 'removed mapping' => 'skip']);
