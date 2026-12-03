<?php

declare(strict_types=1);

namespace App\Domain\Proof;

use App\Domain\Shared\ResourceOperationException;

/**
 * Chooses the cases of a commit from its changed paths and its selection list
 * ([Choose the cases](/reference/feature-flow#choose-the-cases)). Reads only the selected case definitions.
 */
final readonly class ProofSelection
{
    public const string NoCaseYet = 'none: no case yet';

    public const string BatchesFile = 'swamp/proof/batches.yaml';

    private const string CasesFilePattern = '~\Aswamp/proof/([a-z][a-z0-9_]*)/([a-z][a-z0-9_-]*)\.cases\.yaml\z~D';

    /**
     * @param  list<string>  $treePaths  every path of the commit's tree under `swamp/proof`
     * @return list<string> the cases files, sorted
     */
    public static function casesFiles(array $treePaths): array
    {
        $files = array_values(array_filter($treePaths, static fn (string $path): bool => preg_match(self::CasesFilePattern, $path) === 1));
        sort($files);

        return $files;
    }

    /**
     * @param  string|null  $list  the selection list of the commit, null when the commit has none
     * @param  list<string>  $casesFiles  every cases file of the commit
     * @param  callable(string):array<string,mixed>  $readSpec
     *
     * @throws ResourceOperationException proof.selection_invalid, proof.path_unmapped
     */
    public static function select(?string $list, ProofChangedFiles $changes, bool $all, array $casesFiles, callable $readSpec): ProofSelectionResult
    {
        $paths = $changes->paths();
        $everything = match (true) {
            $all => 'all_requested',
            ! $changes->complete => 'file_list_incomplete',
            $list === null => 'selection_list_missing',
            default => null,
        };
        $commands = [];
        $uncovered = [];
        if ($list !== null) {
            $parsed = ProofSelectionList::parse($list);
            $unmapped = [];
            foreach ($paths as $path) {
                $rule = $parsed->match($path);
                if ($rule === null) {
                    $unmapped[] = $path;

                    continue;
                }
                match ($rule->kind) {
                    ProofRuleKind::Skip => null,
                    ProofRuleKind::None => $uncovered[] = ['path' => $path, 'reason' => 'none: '.$rule->reason],
                    ProofRuleKind::Everything => $everything ??= 'wildcard',
                    ProofRuleKind::Commands => array_map(static function (string $command) use (&$commands, $path): void {
                        $commands[$command] ??= $path;
                    }, $rule->commands),
                };
            }
            if ($unmapped !== []) {
                throw new ResourceOperationException('proof.path_unmapped', 'The path ['.$unmapped[0].'] matches no line of '.ProofSelectionList::Path.'.', 422,
                    details: ['path' => $unmapped[0], 'paths' => array_slice($unmapped, 0, 20)]);
            }
        }

        // Every explicit mapping keeps its name, also when every cases file is selected, so a file that declares another one is refused below.
        $cases = [];
        ksort($commands);
        foreach ($commands as $command => $path) {
            $file = self::fileOf($command);
            if (in_array($file, $casesFiles, true)) {
                $cases[] = ['command' => $command, 'file' => $file];
            } elseif ($everything === null) {
                $uncovered[] = ['path' => $path, 'reason' => 'no cases file for '.$command];
            }
        }
        $discovered = $everything !== null || in_array(self::BatchesFile, $paths, true) ? array_diff($casesFiles, array_column($cases, 'file')) : [];
        foreach ($discovered as $file) {
            $cases[] = ['file' => $file];
        }
        if ($everything !== null) {
            usort($cases, static fn (array $a, array $b): int => $a['file'] <=> $b['file']);
        }
        $selected = [];
        foreach ($cases as $case) {
            $spec = $readSpec($case['file']);
            // An explicit name must be the command its cases file declares at this commit, also when the file holds no case yet.
            if (isset($case['command']) && ($spec['command'] ?? null) !== $case['command']) {
                throw new ResourceOperationException('proof.selection_invalid', 'Selected command '.$case['command'].' has no valid cases.', 409);
            }
            if (($spec['cases'] ?? null) === []) {
                $uncovered[] = ['path' => $case['file'], 'reason' => self::NoCaseYet];

                continue;
            }
            $selected[] = ['command' => $case['command'] ?? self::declaredCommand($spec), 'file' => $case['file']];
        }

        return new ProofSelectionResult($selected, $uncovered, $everything, $changes->mergeBase);
    }

    /** @param  array<string,mixed>  $spec */
    public static function declaredCommand(array $spec): string
    {
        return is_string($spec['command'] ?? null) ? $spec['command']
            : throw new ResourceOperationException('proof.selection_invalid', 'Selected cases file has no command.', 409);
    }

    /** The cases file of `family:a:b` is `swamp/proof/family/a-b.cases.yaml`: further colons of the name become `-`. */
    public static function fileOf(string $command): string
    {
        [$family, $name] = explode(':', $command, 2);

        return 'swamp/proof/'.$family.'/'.str_replace(':', '-', $name).'.cases.yaml';
    }
}
