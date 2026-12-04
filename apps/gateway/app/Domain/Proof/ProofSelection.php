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
     * @param  array{commands:array<string,list<string>>,everything:bool,checked?:list<string>}|null  $earlier  what earlier commits' own rules select, from {@see self::earlier()}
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
        $checked = [];
        if ($earlier !== null) {
            if ($earlier['everything']) {
                $everything ??= 'wildcard';
            }
            foreach ($earlier['commands'] as $command => $earlierPaths) {
                if (! isset($commands[$command]) && in_array($command, $earlier['checked'] ?? [], true)) {
                    $checked[$command] = true;
                }
                $commands[$command] ??= $earlierPaths[0];
            }
        }

        // An earlier commit's name was already checked against its own cases file, so a renamed command plans its file under the head's name.
        $cases = [];
        ksort($commands);
        foreach ($commands as $command => $path) {
            $file = self::fileOf($command);
            if (in_array($file, $casesFiles, true)) {
                $cases[] = isset($checked[$command]) ? ['file' => $file] : ['command' => $command, 'file' => $file];
            } else {
                $uncovered[] = ['path' => $path, 'reason' => 'no cases file for '.$command];
            }
        }
        $named = array_column(array_filter($cases, static fn (array $case): bool => isset($case['command'])), 'file');
        $seen = [];
        $cases = array_values(array_filter($cases, static function (array $case) use ($named, &$seen): bool {
            if (isset($case['command'])) {
                return true;
            }
            if (in_array($case['file'], $named, true) || isset($seen[$case['file']])) {
                return false;
            }

            return $seen[$case['file']] = true;
        }));
        if ($everything !== null || in_array(self::BatchesFile, $paths, true)) {
            foreach (array_diff($casesFiles, array_column($cases, 'file')) as $file) {
                $cases[] = ['file' => $file];
            }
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
     * With `readSpec`, each name is checked against the cases file at the commit that named it. A name every naming commit
     * checked is listed in `checked`; the head then plans its file under the command it declares, so a rename still runs.
     *
     * @param  iterable<array{list:?string,paths:list<string>,readSpec?:callable(string):?array<string,mixed>}>  $commits  each earlier commit's list, its changed paths and its cases file reader (null when the file is absent)
     * @param  list<string>  $present  the paths that differ between the base and the head
     * @return array{commands:array<string,list<string>>,everything:bool,checked:list<string>} command => the paths that selected it
     *
     * @throws ResourceOperationException proof.selection_invalid when a commit names a command its own cases file does not declare
     */
    public static function earlier(iterable $commits, array $present): array
    {
        $commands = [];
        $everything = false;
        $unchecked = [];
        foreach ($commits as $commit) {
            if ($commit['list'] === null) {
                continue;
            }
            try {
                $parsed = ProofSelectionList::parse($commit['list']);
            } catch (ResourceOperationException) {
                continue;
            }
            // Many paths can name one command: read each cases file of this commit once. Read errors propagate.
            $named = [];
            foreach (array_intersect($commit['paths'], $present) as $path) {
                $rule = $parsed->match($path);
                if ($rule?->kind === ProofRuleKind::Everything) {
                    $everything = true;
                } elseif ($rule?->kind === ProofRuleKind::Commands) {
                    foreach ($rule->commands as $command) {
                        $commands[$command][] = $path;
                        $named[$command] = true;
                    }
                }
            }
            // Two names for one cases file are refused before any read, as bin/ci-build-plan does, also when the file is absent.
            self::oneNamePerFile(array_keys($named));
            foreach (array_keys($named) as $command) {
                $spec = isset($commit['readSpec']) ? $commit['readSpec'](self::fileOf($command)) : null;
                if ($spec === null) {
                    $unchecked[$command] = true;
                } else {
                    self::declaredCommand($spec, $command);
                }
            }
        }
        ksort($commands);

        return ['commands' => array_map(static fn (array $paths): array => array_values(array_unique($paths)), $commands), 'everything' => $everything,
            'checked' => array_values(array_diff(array_keys($commands), array_keys($unchecked)))];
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
