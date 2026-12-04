<?php

declare(strict_types=1);

namespace App\Domain\Proof;

use App\Domain\Shared\ResourceOperationException;

/**
 * Chooses the cases of a commit from its changed paths and its selection list
 * ([Choose the cases](/reference/feature-flow#choose-the-cases)). Reads only the selected case definitions.
 *
 * @phpstan-type Earlier array{files:array<string,list<string>>,missing:array<string,string>,everything:bool}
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
     * @param  Earlier|null  $earlier  what earlier commits' own rules select, from {@see self::earlier()}
     *
     * @throws ResourceOperationException proof.selection_invalid, proof.path_unmapped
     */
    public static function select(?string $list, ProofChangedFiles $changes, bool $all, array $casesFiles, callable $readSpec, ?array $earlier = null): ProofSelectionResult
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
            // As bin/ci-build-plan: an unmapped path is refused first, then two names for one cases file, even a deleted one.
            self::oneNamePerFile(array_keys($commands));
        }
        if ($earlier !== null) {
            if ($earlier['everything']) {
                $everything ??= 'wildcard';
            }
            $commands += $earlier['missing'];
        }

        $cases = [];
        ksort($commands);
        foreach ($commands as $command => $path) {
            $file = self::fileOf($command);
            if (in_array($file, $casesFiles, true)) {
                $cases[] = ['command' => $command, 'file' => $file];
            } else {
                $uncovered[] = ['path' => $path, 'reason' => 'no cases file for '.$command];
            }
        }
        $additionalFiles = array_keys($earlier['files'] ?? []);
        if ($everything !== null || in_array(self::BatchesFile, $paths, true)) {
            $additionalFiles = $casesFiles;
        }
        foreach (array_diff($additionalFiles, array_column($cases, 'file')) as $file) {
            $cases[] = ['file' => $file];
        }
        $selected = [];
        foreach ($cases as $case) {
            $spec = $readSpec($case['file']);
            $command = self::declaredCommand($spec, $case['command'] ?? null);
            if (($spec['cases'] ?? null) === []) {
                $uncovered[] = ['path' => $case['file'], 'reason' => self::NoCaseYet];

                continue;
            }
            $selected[] = ['command' => $command, 'file' => $case['file']];
        }

        return new ProofSelectionResult($selected, $uncovered, $everything, $changes->mergeBase);
    }

    /**
     * What earlier commits' own selection lists select for their changes that still differ at the head.
     * A later rule, such as a change to `skip`, cannot drop proof for code the PR still changes. Skip, `none:` and
     * unmapped paths add nothing: the head's list governs them. A malformed earlier list adds nothing; the head's list is checked.
     * A valid earlier mapping selects its file even after a rename. An invalid earlier spelling requires a
     * head rule for the same path that selects the current declaration of the same file.
     *
     * @param  iterable<array{list:?string,paths:list<string>,readSpec:callable(string):?array<string,mixed>}>  $commits
     * @param  list<string>  $present  the paths that differ between the base and the head
     * @param  list<string>  $casesFiles  every cases file at head
     * @param  callable(string):array<string,mixed>  $readSpec  read a cases file at head
     * @return Earlier
     *
     * @throws ResourceOperationException proof.selection_invalid when a commit names a command its own cases file does not declare
     */
    public static function earlier(iterable $commits, array $present, array $casesFiles, callable $readSpec, ?ProofSelectionList $headRules): array
    {
        $files = [];
        $missing = [];
        $everything = false;
        foreach ($commits as $commit) {
            if ($commit['list'] === null) {
                continue;
            }
            try {
                $parsed = ProofSelectionList::parse($commit['list']);
            } catch (ResourceOperationException) {
                continue;
            }
            // Two names for one cases file are refused before any read, as bin/ci-build-plan does, also when the file is absent.
            $named = [];
            foreach (array_intersect($commit['paths'], $present) as $path) {
                $rule = $parsed->match($path);
                if ($rule?->kind === ProofRuleKind::Commands) {
                    foreach ($rule->commands as $command) {
                        $named[$command] = true;
                    }
                }
            }
            self::oneNamePerFile(array_keys($named));
            // Many paths can name one command: read each cases file of this commit once. Read errors propagate.
            $specs = [];
            foreach (array_intersect($commit['paths'], $present) as $path) {
                $rule = $parsed->match($path);
                if ($rule?->kind === ProofRuleKind::Everything) {
                    $everything = true;
                } elseif ($rule?->kind === ProofRuleKind::Commands) {
                    foreach ($rule->commands as $command) {
                        $file = self::fileOf($command);
                        $atHead = in_array($file, $casesFiles, true);
                        $spec = $specs[$file] ??= $commit['readSpec']($file);
                        if ($spec !== null && self::declaredCommand($spec, null) !== $command) {
                            $headCommand = $atHead ? self::declaredCommand($readSpec($file), null) : null;
                            if ($headCommand !== null && in_array($headCommand, $headRules?->match($path)->commands ?? [], true)
                                && self::fileOf($headCommand) === $file) {
                                continue;
                            }
                            self::declaredCommand($spec, $command);
                        }
                        if (! $atHead) {
                            $missing[$command] ??= $path;

                            continue;
                        }
                        if ($spec === null) {
                            self::declaredCommand($readSpec($file), $command);
                        }
                        $files[$file][$path] = $path;
                    }
                }
            }
        }
        ksort($files);

        return ['files' => array_map(array_values(...), $files), 'missing' => $missing, 'everything' => $everything];
    }

    /**
     * One commit's selection list may give a cases file only one name, whether or not the file exists, as bin/ci-build-plan checks.
     *
     * @param  list<string>  $commands
     *
     * @throws ResourceOperationException proof.selection_invalid
     */
    private static function oneNamePerFile(array $commands): void
    {
        sort($commands);
        $owners = [];
        foreach ($commands as $command) {
            $file = self::fileOf($command);
            if (isset($owners[$file])) {
                throw new ResourceOperationException('proof.selection_invalid', $file.' is mapped to both '.$owners[$file].' and '.$command.'.', 409,
                    details: ['file' => $file, 'commands' => [$owners[$file], $command]]);
            }
            $owners[$file] = $command;
        }
    }

    /** @param  array<string,mixed>  $spec */
    public static function declaredCommand(array $spec, ?string $expected): string
    {
        $command = $spec['command'] ?? null;
        if ($expected !== null && $command !== $expected) {
            throw new ResourceOperationException('proof.selection_invalid', 'Selected command '.$expected.' has no valid cases.', 409);
        }

        return is_string($command) ? $command
            : throw new ResourceOperationException('proof.selection_invalid', 'Selected cases file has no command.', 409);
    }

    /** The cases file of `family:a:b` is `swamp/proof/family/a-b.cases.yaml`: further colons of the name become `-`. */
    public static function fileOf(string $command): string
    {
        [$family, $name] = explode(':', $command, 2);

        return 'swamp/proof/'.$family.'/'.str_replace(':', '-', $name).'.cases.yaml';
    }
}
