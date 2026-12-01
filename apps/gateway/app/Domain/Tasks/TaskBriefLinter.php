<?php

declare(strict_types=1);

namespace App\Domain\Tasks;

use App\Data\Tasks\TaskTodoReadinessWarningData;

/**
 * Advisory, non-blocking brief and deliverable quality checks for `backlog` task groups.
 * Warnings never block `backlog -> todo` and never flip `todo_readiness.ready` to `false`.
 */
final class TaskBriefLinter
{
    public const string CodeJargonHeavy = 'brief.jargon_heavy';

    public const string CodeStandaloneOversized = 'brief.standalone_oversized';

    public const string CodeWeakCommandDeliverable = 'brief.weak_command_deliverable';

    public const string CodeVagueOutcome = 'brief.vague_outcome';

    private const int JargonHitThreshold = 4;

    private const int StandaloneMaxChars = 2500;

    private const int StandaloneMaxNonEmptyLines = 45;

    /**
     * @param  list<array<string, mixed>|TaskDeliverable>|null  $ownDeliverables
     * @param  array<string, array{brief: string, deliverables: list<array<string, mixed>|TaskDeliverable>}>  $subtasks
     * @return list<TaskTodoReadinessWarningData>
     */
    public static function lint(string $groupBrief, ?array $ownDeliverables, array $subtasks): array
    {
        $sections = self::extractProseSections($groupBrief);
        $warnings = [];

        $proseForJargon = trim(($sections['problem'] ?? '')."\n".($sections['expected outcome'] ?? ''));
        if ($proseForJargon !== '' && self::countJargonHits($proseForJargon) >= self::JargonHitThreshold) {
            $warnings[] = new TaskTodoReadinessWarningData(
                code: self::CodeJargonHeavy,
                message: 'Problem or Expected outcome contains heavy code jargon. Move implementation details into Technical notes and describe the problem and outcome in plain English.',
            );
        }

        if ($ownDeliverables !== null && self::isStandaloneOversized($groupBrief, $ownDeliverables)) {
            $warnings[] = new TaskTodoReadinessWarningData(
                code: self::CodeStandaloneOversized,
                message: 'Standalone task brief is very long or mixes unrelated areas. Consider splitting it into smaller PRs or subtasks.',
            );
        }

        array_push($warnings, ...self::commandDeliverableWarnings($ownDeliverables, $subtasks));

        $expectedOutcome = trim($sections['expected outcome'] ?? '');
        if ($expectedOutcome !== '' && self::hasVagueOutcomeHedge($expectedOutcome)) {
            $warnings[] = new TaskTodoReadinessWarningData(
                code: self::CodeVagueOutcome,
                message: 'Expected outcome contains open-ended hedging (such as "etc.", "and so on", "TBD", or "figure out"). Replace hedges with concrete, observable outcomes.',
            );
        }

        return $warnings;
    }

    /**
     * Extracts plain prose by normalized heading name, supporting both bold (`**Heading:**` / `**Heading**:`)
     * and Markdown ATX (`## Heading`) headings, while skipping fenced code blocks and `Technical notes`.
     *
     * @return array<string, string>
     */
    private static function extractProseSections(string $brief): array
    {
        $lines = preg_split('/\R/u', $brief);
        if ($lines === false) {
            return [];
        }

        $buffers = [];
        $stack = [];
        $fenceChar = null;
        $fenceLength = 0;

        foreach ($lines as $line) {
            if ($fenceChar !== null) {
                if (preg_match('/^[ \t]*'.preg_quote($fenceChar, '/').'{'.$fenceLength.',}[ \t]*$/u', $line) === 1) {
                    $fenceChar = null;
                    $fenceLength = 0;
                }

                continue;
            }

            if (preg_match('/^[ \t]*(`{3,}|~{3,})/u', $line, $fenceMatch) === 1) {
                $fenceChar = $fenceMatch[1][0];
                $fenceLength = strlen($fenceMatch[1]);

                continue;
            }

            $heading = self::matchHeading($line);
            if ($heading !== null) {
                if ($heading['level'] === 0) {
                    $stack = [];
                } else {
                    while ($stack !== [] && ($stack[array_key_last($stack)]['level'] === 0 || $stack[array_key_last($stack)]['level'] >= $heading['level'])) {
                        array_pop($stack);
                    }
                }
                $stack[] = ['name' => $heading['name'], 'level' => $heading['level']];
                if ($heading['inline'] !== '' && ! self::isInTechnicalNotes($stack)) {
                    foreach ($stack as $active) {
                        $buffers[$active['name']][] = $heading['inline'];
                    }
                }

                continue;
            }

            if ($stack === [] || self::isInTechnicalNotes($stack)) {
                continue;
            }

            if (trim($line) !== '') {
                foreach ($stack as $active) {
                    $buffers[$active['name']][] = $line;
                }
            }
        }

        $sections = [];
        foreach ($buffers as $name => $collected) {
            $sections[$name] = implode("\n", $collected);
        }

        return $sections;
    }

    /** @param  list<array{name: string, level: int}>  $stack */
    private static function isInTechnicalNotes(array $stack): bool
    {
        foreach ($stack as $active) {
            if ($active['name'] === 'technical notes') {
                return true;
            }
        }

        return false;
    }

    /** @return array{name: string, inline: string, level: int}|null */
    private static function matchHeading(string $line): ?array
    {
        if (preg_match('/^[ \t]*(#{1,6})[ \t]+(.+?)[ \t]*$/u', $line, $match) === 1) {
            $level = strlen($match[1]);
            $raw = trim((string) preg_replace('/[ \t]+#+$/u', '', $match[2]));
            if ($raw === '') {
                return null;
            }
            $colon = strpos($raw, ':');
            if ($colon !== false) {
                $name = self::normalizeHeadingName(substr($raw, 0, $colon));
                $inline = trim(substr($raw, $colon + 1));
            } else {
                $name = self::normalizeHeadingName($raw);
                $inline = '';
            }

            return $name === '' ? null : ['name' => $name, 'inline' => $inline, 'level' => $level];
        }

        if (preg_match('/^[ \t]*\*\*([^*\r\n]+?)(?::\*\*|\*\*:)(?:[ \t]+(.*))?[ \t]*$/u', $line, $match) === 1) {
            $name = self::normalizeHeadingName($match[1]);
            $inline = trim($match[2] ?? '');

            return $name === '' ? null : ['name' => $name, 'inline' => $inline, 'level' => 0];
        }

        return null;
    }

    private static function normalizeHeadingName(string $name): string
    {
        return strtolower(trim((string) preg_replace('/\s+/u', ' ', $name)));
    }

    private static function countJargonHits(string $prose): int
    {
        $patterns = [
            // File paths with a slash and a code/config extension.
            '/\b[a-zA-Z0-9_.-]+(?:\/[a-zA-Z0-9_.-]+)+\.(?:php|ts|tsx|js|jsx|rs|vue|sql|yaml|yml|json|sh|toml)\b/u',
            // PHP static calls, method calls, namespaces, or variables.
            '/\b[A-Z][A-Za-z0-9_]*::[A-Za-z_][A-Za-z0-9_]*(?:\(\))?/u',
            '/->[A-Za-z_][A-Za-z0-9_]*\(/u',
            '/\$[a-z_][A-Za-z0-9_]*\b/u',
            '/\b[A-Z][A-Za-z0-9_]*\\\\[A-Z][A-Za-z0-9_\\\\]+/u',
        ];

        $hits = 0;
        $scrubbed = $prose;
        foreach ($patterns as $pattern) {
            if (preg_match_all($pattern, $scrubbed, $matches) > 0) {
                $hits += count($matches[0]);
                $scrubbed = (string) preg_replace($pattern, ' ', $scrubbed);
            }
        }

        return $hits;
    }

    /** @param  list<array<string, mixed>|TaskDeliverable>  $ownDeliverables */
    private static function isStandaloneOversized(string $groupBrief, array $ownDeliverables): bool
    {
        $trimmed = trim($groupBrief);
        if (mb_strlen($trimmed) >= self::StandaloneMaxChars) {
            return true;
        }

        $lines = preg_split('/\R/u', $trimmed);
        if ($lines !== false) {
            $nonEmpty = count(array_filter($lines, static fn (string $line): bool => trim($line) !== ''));
            if ($nonEmpty >= self::StandaloneMaxNonEmptyLines) {
                return true;
            }
        }

        $corpusParts = [$groupBrief];
        foreach ($ownDeliverables as $deliverable) {
            $corpusParts[] = self::deliverableField($deliverable, 'path');
            $corpusParts[] = self::deliverableField($deliverable, 'command');
            $corpusParts[] = self::deliverableField($deliverable, 'description');
        }
        $corpus = strtolower(implode("\n", $corpusParts));

        $areas = [];
        // Gateway + PHP SDK + CLI form one cohesive API stack, not unrelated areas.
        if (preg_match('/\b(?:apps\/gateway|packages\/php-sdk|apps\/cli)\b/', $corpus) === 1) {
            $areas['api-stack'] = true;
        }
        if (preg_match('/\bapps\/agent\b/', $corpus) === 1) {
            $areas['agent'] = true;
        }
        if (preg_match('/\bapps\/desktop\b/', $corpus) === 1) {
            $areas['desktop'] = true;
        }
        if (preg_match('/\bswamp\//', $corpus) === 1) {
            $areas['swamp'] = true;
        }
        if (preg_match('/\bapps\/web\b/', $corpus) === 1) {
            $areas['web'] = true;
        }

        return count($areas) >= 3;
    }

    /**
     * @param  list<array<string, mixed>|TaskDeliverable>|null  $ownDeliverables
     * @param  array<string, array{brief: string, deliverables: list<array<string, mixed>|TaskDeliverable>}>  $subtasks
     * @return list<TaskTodoReadinessWarningData>
     */
    private static function commandDeliverableWarnings(?array $ownDeliverables, array $subtasks): array
    {
        $warnings = [];

        if ($ownDeliverables !== null) {
            foreach ($ownDeliverables as $index => $deliverable) {
                self::inspectCommandDeliverable($deliverable, self::deliverableLabel($deliverable, $index, null), $warnings);
            }

            return $warnings;
        }

        foreach ($subtasks as $subtaskLabel => $subtask) {
            foreach ($subtask['deliverables'] as $index => $deliverable) {
                self::inspectCommandDeliverable($deliverable, self::deliverableLabel($deliverable, $index, (string) $subtaskLabel), $warnings);
            }
        }

        return $warnings;
    }

    /**
     * @param  array<string, mixed>|TaskDeliverable  $deliverable
     * @param  list<TaskTodoReadinessWarningData>  $warnings
     */
    private static function inspectCommandDeliverable(array|TaskDeliverable $deliverable, string $label, array &$warnings): void
    {
        if (self::deliverableType($deliverable) !== TaskDeliverableType::Command->value) {
            return;
        }

        $command = trim(self::deliverableField($deliverable, 'command'));
        if ($command === '') {
            return;
        }

        if (self::hasMultiPathPestParallel($command)) {
            $warnings[] = new TaskTodoReadinessWarningData(
                code: self::CodeWeakCommandDeliverable,
                message: "{$label} passes multiple paths to pest --parallel, which fails in ParaTest. Run one path or drop --parallel.",
            );
        }

        if (self::isGrepOrTestOnlyCommand($command)) {
            $warnings[] = new TaskTodoReadinessWarningData(
                code: self::CodeWeakCommandDeliverable,
                message: "{$label} only runs grep/test without a real test or check runner. Pair it with a test suite or check command.",
            );
        }
    }

    private static function hasMultiPathPestParallel(string $command): bool
    {
        $segments = preg_split('/\s*(?:&&|\|\||;)\s*/', $command);
        if ($segments === false) {
            return false;
        }

        foreach ($segments as $segment) {
            if (preg_match('/\bpest\b/', $segment) !== 1 || preg_match('/(?:^|\s)--parallel(?:\s|=|$)/', $segment) !== 1) {
                continue;
            }

            $tokens = preg_split('/\s+/', trim($segment));
            if ($tokens === false) {
                continue;
            }

            $afterPest = false;
            $paths = 0;
            $skipNext = false;
            foreach ($tokens as $token) {
                if (! $afterPest) {
                    if (preg_match('/(?:^|\/)pest$/', $token) === 1) {
                        $afterPest = true;
                    }

                    continue;
                }
                if ($skipNext) {
                    $skipNext = false;

                    continue;
                }
                if (in_array($token, ['--filter', '--group', '--exclude-group', '--processes', '-p', '--configuration', '-c', '--testsuite'], true)) {
                    $skipNext = true;

                    continue;
                }
                if (str_starts_with($token, '-')) {
                    continue;
                }
                if ($token !== '') {
                    $paths++;
                }
            }

            if ($paths >= 2) {
                return true;
            }
        }

        return false;
    }

    private static function isGrepOrTestOnlyCommand(string $command): bool
    {
        $hasGrepOrTest = preg_match('/(?:^|[;&|]\s*)(?:!\s*)?(?:grep|egrep|fgrep|rg|test|\[|\[\[)\b/', $command) === 1;
        if (! $hasGrepOrTest) {
            return false;
        }

        $hasRunner = preg_match(
            '/\b(?:pest|phpunit|vitest|jest|tsc|phpstan|pint|eslint|prettier|swamp)\b|\b(?:bun|npm|pnpm|yarn)\s+(?:run\s+)?(?:test|types|lint|check|build)\b|\bcargo\s+(?:test|clippy|check)\b|\bdeno\s+test\b|\bcomposer\s+\S+|\b(?:php\s+)?artisan\s+test\b|\bbin\/(?:task-check|check-[a-z0-9-]+|build-[a-z0-9-]+|swamp-[a-z0-9-]+)\b/i',
            $command,
        ) === 1;

        return ! $hasRunner;
    }

    private static function hasVagueOutcomeHedge(string $expectedOutcome): bool
    {
        return preg_match('/\b(?:etc\.?|and\s+so\s+on|tbd|figure\s+out)\b/i', $expectedOutcome) === 1;
    }

    /** @param  array<string, mixed>|TaskDeliverable  $deliverable */
    private static function deliverableLabel(array|TaskDeliverable $deliverable, int $index, ?string $subtaskLabel): string
    {
        $id = trim(self::deliverableField($deliverable, 'id'));
        $part = $id !== '' ? "deliverable \"{$id}\"" : 'deliverable #'.($index + 1);

        return $subtaskLabel === null ? ucfirst($part) : "Subtask {$subtaskLabel} {$part}";
    }

    /** @param  array<string, mixed>|TaskDeliverable  $deliverable */
    private static function deliverableType(array|TaskDeliverable $deliverable): string
    {
        if ($deliverable instanceof TaskDeliverable) {
            return $deliverable->type->value;
        }

        return is_string($deliverable['type'] ?? null) ? $deliverable['type'] : '';
    }

    /** @param  array<string, mixed>|TaskDeliverable  $deliverable */
    private static function deliverableField(array|TaskDeliverable $deliverable, string $field): string
    {
        if ($deliverable instanceof TaskDeliverable) {
            $value = $deliverable->{$field} ?? '';

            return is_string($value) ? $value : '';
        }

        return is_string($deliverable[$field] ?? null) ? $deliverable[$field] : '';
    }
}
