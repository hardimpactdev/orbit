<?php

declare(strict_types=1);

use App\Domain\Proof\ProofChangedFile;
use App\Domain\Proof\ProofChangedFiles;
use App\Domain\Proof\ProofSelection;
use App\Domain\Proof\ProofSelectionList;
use App\Domain\Shared\ResourceOperationException;

it('checks historical mappings against their commit and the head rule for the same path', function (string $earlierCommand, string $headCommand, string $headRule, bool $valid): void {
    $file = 'swamp/proof/gateway/release-deploy.cases.yaml';
    $path = 'apps/gateway-rust/swamp/service-packaging/install.sh';
    $readSpec = fn (): array => ['command' => $headCommand, 'cases' => [['id' => 'deploy']]];
    $changes = new ProofChangedFiles(str_repeat('a', 40), [
        new ProofChangedFile($path, 'modified'),
        new ProofChangedFile(ProofSelectionList::Path, 'modified'),
    ], true);
    $history = [['list' => "$path gateway:release-deploy", 'paths' => [$path], 'readSpec' => fn (): array => ['command' => $earlierCommand]]];
    $headList = "** skip\n$headRule";
    $select = function () use ($headList, $history, $changes, $file, $readSpec): array {
        $earlier = ProofSelection::earlier($history, $changes->paths(), [$file], $readSpec, ProofSelectionList::parse($headList));

        return ProofSelection::select($headList, $changes, false, [$file], $readSpec, $earlier)->cases;
    };

    if ($valid) {
        expect($select())->toBe([['command' => $headCommand, 'file' => $file]]);
    } else {
        expect($select)->toThrow(function (ResourceOperationException $error): void {
            expect($error->errorCode)->toBe('proof.selection_invalid');
        });
    }
})->with([
    'corrected spelling on the same path' => ['gateway:release:deploy', 'gateway:release:deploy', 'apps/** gateway:release:deploy', true],
    'valid rename followed by skip' => ['gateway:release-deploy', 'gateway:release:deploy', 'apps/** skip', true],
    'head declaration adopts an invalid earlier name' => ['gateway:release:deploy', 'gateway:release-deploy', 'apps/** skip', false],
    'invalid spelling followed by skip' => ['gateway:release:deploy', 'gateway:release:deploy', 'apps/** skip', false],
    'head rule selects another cases file' => ['gateway:release:deploy', 'gateway:other', 'apps/** gateway:other', false],
    'correct spelling on another changed path' => ['gateway:release:deploy', 'gateway:release:deploy', 'swamp/** gateway:release:deploy', false],
]);
