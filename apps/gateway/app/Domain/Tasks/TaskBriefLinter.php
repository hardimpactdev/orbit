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

    /** @var list<string> */
    private const array TopLevelSectionNames = [
        'problem',
        'expected outcome',
        'guardrails',
        'proof',
        'technical notes',
        'slice',
    ];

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
     * and Markdown ATX (`## Heading`) headings, while skipping fenced code blocks (including inside
     * blockquotes and list items) and `Technical notes` (including nested headings and bold sub-labels).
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
        $fenceQuoteDepth = 0;

        foreach ($lines as $line) {
            if ($fenceChar !== null) {
                $quoted = self::stripBlockquotePrefixes($line);
                if ($quoted['quoteDepth'] === $fenceQuoteDepth
                    && preg_match('/^[ \t]*'.preg_quote($fenceChar, '/').'{'.$fenceLength.',}[ \t]*$/u', $quoted['body']) === 1) {
                    $fenceChar = null;
                    $fenceLength = 0;
                    $fenceQuoteDepth = 0;
                }

                continue;
            }

            $container = self::stripContainerPrefixes($line);
            if (preg_match('/^[ \t]*(`{3,}|~{3,})/u', $container['body'], $fenceMatch) === 1) {
                $fenceChar = $fenceMatch[1][0];
                $fenceLength = strlen($fenceMatch[1]);
                $fenceQuoteDepth = $container['quoteDepth'];

                continue;
            }

            $heading = self::matchHeading($line);
            if ($heading !== null) {
                if ($heading['level'] === 0) {
                    if (in_array($heading['name'], self::TopLevelSectionNames, true)) {
                        $stack = [];
                        $stack[] = ['name' => $heading['name'], 'level' => 0];
                    } else {
                        // Bold sub-label (e.g. **Example:**): keep the enclosing section on the stack.
                        if (! self::isInTechnicalNotes($stack) && $heading['inline'] !== '') {
                            foreach ($stack as $active) {
                                $buffers[$active['name']][] = $heading['inline'];
                            }
                        }

                        continue;
                    }
                } else {
                    while ($stack !== [] && ($stack[array_key_last($stack)]['level'] === 0 || $stack[array_key_last($stack)]['level'] >= $heading['level'])) {
                        array_pop($stack);
                    }
                    $stack[] = ['name' => $heading['name'], 'level' => $heading['level']];
                }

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

    /**
     * Strips only blockquote (`>`) prefixes for closing-fence checks so list-like literal lines
     * inside an active fenced code block (e.g. `- ````) never close the fence.
     *
     * @return array{body: string, quoteDepth: int}
     */
    private static function stripBlockquotePrefixes(string $line): array
    {
        $rest = $line;
        $quoteDepth = 0;

        while (preg_match('/^[ \t]*>[ \t]?(.*)$/u', $rest, $match) === 1) {
            $quoteDepth++;
            $rest = $match[1];
        }

        return ['body' => $rest, 'quoteDepth' => $quoteDepth];
    }

    /**
     * Strips nested Markdown container prefixes (blockquotes `>` and list markers `-`, `*`, `+`, `1.`, `1)`)
     * while tracking blockquote depth so quoted fences inside unquoted samples do not close outer fences early.
     *
     * @return array{body: string, quoteDepth: int}
     */
    private static function stripContainerPrefixes(string $line): array
    {
        $rest = $line;
        $quoteDepth = 0;

        while (true) {
            if (preg_match('/^[ \t]*>[ \t]?(.*)$/u', $rest, $match) === 1) {
                $quoteDepth++;
                $rest = $match[1];

                continue;
            }
            if (preg_match('/^[ \t]*(?:[-*+]|\d+[.)])[ \t]+(.*)$/u', $rest, $match) === 1) {
                $rest = $match[1];

                continue;
            }
            break;
        }

        return ['body' => $rest, 'quoteDepth' => $quoteDepth];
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
            // Backticked function/method calls (e.g. `fetchTasks()`, `obj.render()`).
            '/`[^`\r\n]*[A-Za-z_][A-Za-z0-9_]*\([^`\r\n]*\)`/u',
            // Backticked snake_case or camelCase code fields/identifiers.
            '/`(?:[a-z][a-z0-9]*_[a-z0-9_]+|[a-z][a-z0-9]*[A-Z][A-Za-z0-9]*)`/u',
            // Multi-word PascalCase class/DTO names (3+ humps, e.g. TaskTodoReadinessData).
            '/\b(?:[A-Z][a-z0-9]+){3,}\b/u',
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

        // Ignore `Out of scope:` clauses and their indented child bullets when computing touched areas.
        $scopedBrief = self::stripOutOfScope($groupBrief);

        $corpusParts = [$scopedBrief];
        foreach ($ownDeliverables as $deliverable) {
            $corpusParts[] = self::deliverableField($deliverable, 'path');
            $corpusParts[] = self::deliverableField($deliverable, 'directory');
            $corpusParts[] = self::deliverableField($deliverable, 'command');
            $corpusParts[] = self::deliverableField($deliverable, 'description');
            foreach (self::deliverablePaths($deliverable) as $path) {
                $corpusParts[] = $path;
            }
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
     * Removes `Out of scope:` clauses (preserving any preceding in-scope text on the same line)
     * and any indented child bullets underneath an `Out of scope:` line.
     */
    private static function stripOutOfScope(string $brief): string
    {
        $lines = preg_split('/\R/u', $brief);
        if ($lines === false) {
            return $brief;
        }

        $kept = [];
        $skipChildIndent = null;

        foreach ($lines as $line) {
            $trimmed = trim($line);
            $indent = strlen($line) - strlen(ltrim($line, " \t"));

            if ($skipChildIndent !== null) {
                if ($trimmed === '') {
                    continue;
                }
                if ($indent > $skipChildIndent) {
                    continue;
                }
                $skipChildIndent = null;
            }

            if (preg_match('/\bout\s+of\s+scope\s*:/i', $line, $match, PREG_OFFSET_CAPTURE) === 1) {
                $prefix = substr($line, 0, $match[0][1]);
                if (trim(preg_replace('/^[ \t]*(?:[-*+]|\d+[.)])[ \t]*[`*]*$/u', '', $prefix) ?? '') !== '') {
                    $kept[] = rtrim($prefix);
                }
                $skipChildIndent = $indent;

                continue;
            }

            $kept[] = $line;
        }

        return implode("\n", $kept);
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

        $simpleCommands = self::expandLauncherCommands(self::splitShellCommands($command));

        if (self::hasMultiPathPestParallel($simpleCommands)) {
            $warnings[] = new TaskTodoReadinessWarningData(
                code: self::CodeWeakCommandDeliverable,
                message: "{$label} passes multiple paths to pest --parallel, which fails in ParaTest. Run one path or drop --parallel.",
            );
        }

        if (self::isGrepOrTestOnlyCommand($simpleCommands)) {
            $warnings[] = new TaskTodoReadinessWarningData(
                code: self::CodeWeakCommandDeliverable,
                message: "{$label} only runs grep/test without a real test or check runner. Pair it with a test suite or check command.",
            );
        }
    }

    /**
     * Tokenizes a shell command line into simple commands split on `&&`, `||`, `;`, `|`, `&`, and newlines,
     * respecting single/double quotes and backslash escapes, and stripping I/O redirections.
     *
     * @return list<list<string>>
     */
    private static function splitShellCommands(string $command): array
    {
        $commands = [];
        $current = [];
        $token = '';
        $inToken = false;
        $quote = null;
        $skipRedirectTarget = false;
        $len = strlen($command);

        $flushToken = static function (array &$current, string &$token, bool &$inToken, bool &$skipRedirectTarget): void {
            if (! $inToken) {
                return;
            }
            if ($skipRedirectTarget) {
                $skipRedirectTarget = false;
            } else {
                $current[] = $token;
            }
            $token = '';
            $inToken = false;
        };

        $flushCommand = static function (array &$commands, array &$current, string &$token, bool &$inToken, bool &$skipRedirectTarget) use ($flushToken): void {
            $flushToken($current, $token, $inToken, $skipRedirectTarget);
            $skipRedirectTarget = false;
            if ($current !== []) {
                $commands[] = $current;
                $current = [];
            }
        };

        for ($i = 0; $i < $len; $i++) {
            $ch = $command[$i];

            if ($quote !== null) {
                if ($quote === '"' && $ch === '\\' && $i + 1 < $len) {
                    $token .= $command[++$i];
                } elseif ($ch === $quote) {
                    $quote = null;
                } else {
                    $token .= $ch;
                }

                continue;
            }

            if ($ch === '\\' && $i + 1 < $len) {
                $next = $command[++$i];
                if ($next !== "\n") {
                    $token .= $next;
                    $inToken = true;
                }

                continue;
            }

            if ($ch === '\'' || $ch === '"') {
                $quote = $ch;
                $inToken = true;

                continue;
            }

            if ($ch === '#' && ! $inToken) {
                $skipRedirectTarget = false;
                if ($current !== []) {
                    $commands[] = $current;
                    $current = [];
                }
                while ($i + 1 < $len && $command[$i + 1] !== "\n") {
                    $i++;
                }

                continue;
            }

            if ($ch === "\n" || $ch === ';') {
                $flushCommand($commands, $current, $token, $inToken, $skipRedirectTarget);

                continue;
            }

            if ($ch === '&' || $ch === '|') {
                if ($i + 1 < $len && $command[$i + 1] === $ch) {
                    $i++;
                }
                $flushCommand($commands, $current, $token, $inToken, $skipRedirectTarget);

                continue;
            }

            // Redirections like `>`, `>>`, `2>`, `2>&1`, `<`.
            if ($ch === '>' || $ch === '<') {
                if ($inToken && ctype_digit($token)) {
                    $token = '';
                    $inToken = false;
                } else {
                    $flushToken($current, $token, $inToken, $skipRedirectTarget);
                }
                if ($i + 1 < $len && $command[$i + 1] === $ch) {
                    $i++;
                }
                if ($i + 1 < $len && $command[$i + 1] === '&') {
                    $i++;
                    while ($i + 1 < $len && ! ctype_space($command[$i + 1]) && ! in_array($command[$i + 1], [';', '&', '|', "\n"], true)) {
                        $i++;
                    }
                } else {
                    $skipRedirectTarget = true;
                }

                continue;
            }

            if (ctype_space($ch)) {
                $flushToken($current, $token, $inToken, $skipRedirectTarget);

                continue;
            }

            $token .= $ch;
            $inToken = true;
        }

        $flushCommand($commands, $current, $token, $inToken, $skipRedirectTarget);

        return $commands;
    }

    /**
     * Expands shell command strings passed via `npx` / `npm exec` `-c` / `--call` / `--call=...`
     * into their inner simple commands so both weak-command and multi-path `pest --parallel` checks inspect them.
     *
     * @param  list<list<string>>  $simpleCommands
     * @return list<list<string>>
     */
    private static function expandLauncherCommands(array $simpleCommands, int $depth = 0): array
    {
        if ($depth >= 4) {
            return $simpleCommands;
        }

        $launcherValueFlags = ['-p', '--package', '-w', '--workspace', '--prefix', '--cwd', '--shell', '--registry'];
        $expanded = [];

        foreach ($simpleCommands as $rawTokens) {
            $i = 0;
            $count = count($rawTokens);
            while ($i < $count) {
                $t = $rawTokens[$i];
                $base = basename($t);
                if ($t === '!' || in_array($base, ['env', 'sudo', 'command', 'exec', 'time', 'nice', 'pest-plain'], true)
                    || preg_match('/^[A-Za-z_][A-Za-z0-9_]*=/', $t) === 1) {
                    $i++;

                    continue;
                }
                break;
            }

            $callScript = null;
            if ($i < $count) {
                $base = basename($rawTokens[$i]);
                $optStart = null;
                if ($base === 'npx') {
                    $optStart = $i + 1;
                } elseif ($base === 'npm' && ($rawTokens[$i + 1] ?? '') === 'exec') {
                    $optStart = $i + 2;
                }

                if ($optStart !== null) {
                    $j = $optStart;
                    while ($j < $count) {
                        $opt = $rawTokens[$j];
                        if ($opt === '--') {
                            break;
                        }
                        if (($opt === '-c' || $opt === '--call') && isset($rawTokens[$j + 1])) {
                            $callScript = $rawTokens[$j + 1];
                            break;
                        }
                        if (str_starts_with($opt, '--call=')) {
                            $callScript = substr($opt, 7);
                            break;
                        }
                        if (str_starts_with($opt, '-c=')) {
                            $callScript = substr($opt, 3);
                            break;
                        }
                        if (in_array($opt, $launcherValueFlags, true)) {
                            $j += 2;

                            continue;
                        }
                        if (str_starts_with($opt, '-')) {
                            $j++;

                            continue;
                        }
                        break;
                    }
                }
            }

            if ($callScript !== null) {
                array_push($expanded, ...self::expandLauncherCommands(self::splitShellCommands($callScript), $depth + 1));
            } else {
                $expanded[] = $rawTokens;
            }
        }

        return $expanded;
    }

    /**
     * Strips leading env assignments (`FOO=bar`) and wrapper/launcher prefixes
     * (`!`, `env`, `sudo`, `command`, `exec`, `time`, `nice`, `npx`, `bunx`, `pnpm exec`, `yarn exec`, `npm exec`, `bun x`, `bin/pest-plain`).
     *
     * @param  list<string>  $tokens
     * @return list<string>
     */
    private static function normalizeCommandTokens(array $tokens): array
    {
        $launcherValueFlags = ['-p', '--package', '-w', '--workspace', '--prefix', '--cwd', '--shell', '--registry'];
        $i = 0;
        $count = count($tokens);
        while ($i < $count) {
            $t = $tokens[$i];
            $base = basename($t);
            if ($t === '!' || in_array($base, ['env', 'sudo', 'command', 'exec', 'time', 'nice', 'pest-plain'], true)) {
                $i++;

                continue;
            }
            $isLauncher = false;
            if (in_array($base, ['npx', 'bunx'], true)) {
                $i++;
                $isLauncher = true;
            } elseif (in_array($base, ['pnpm', 'yarn', 'npm'], true) && ($tokens[$i + 1] ?? '') === 'exec') {
                $i += 2;
                $isLauncher = true;
            } elseif ($base === 'bun' && ($tokens[$i + 1] ?? '') === 'x') {
                $i += 2;
                $isLauncher = true;
            }
            if ($isLauncher) {
                while ($i < $count) {
                    if ($tokens[$i] === '--') {
                        $i++;
                        break;
                    }
                    if (in_array($tokens[$i], $launcherValueFlags, true)) {
                        $i += 2;

                        continue;
                    }
                    if (str_starts_with($tokens[$i], '-')) {
                        $i++;

                        continue;
                    }
                    break;
                }

                continue;
            }
            if (preg_match('/^[A-Za-z_][A-Za-z0-9_]*=/', $t) === 1) {
                $i++;

                continue;
            }
            break;
        }

        return array_slice($tokens, $i);
    }

    /** @param  list<list<string>>  $simpleCommands */
    private static function hasMultiPathPestParallel(array $simpleCommands): bool
    {
        $valueFlags = [
            '--max-batch-size', '-m', '--passthru', '--passthru-php',
            '--processes', '-p', '--max-processes', '--runner', '--tmp-dir',
            '--shard', '--shard-test-distribution', '--shard-test-distribution-seed',
            '--bootstrap', '--configuration', '-c', '--cache-directory', '--cache-result-file',
            '--testsuite', '--exclude-testsuite', '--group', '--exclude-group',
            '--filter', '--exclude-filter', '--default-time-limit', '--diff-context',
            '--order-by', '--random-order-seed', '--repeat', '--retry', '--timeout',
            '--log-junit', '--log-otr', '--log-teamcity', '--log-events-text', '--log-events-verbose-text',
            '--testdox-text', '--testdox-html', '--testdox-xml',
            '--coverage-clover', '--coverage-openclover', '--coverage-cobertura', '--coverage-crap4j',
            '--coverage-html', '--coverage-jsonl', '--coverage-php', '--coverage-text', '--coverage-xml', '--coverage-filter',
            '--generate-baseline', '--use-baseline', '--covers', '--uses', '--requires-php-extension',
            '--include-path', '--list-tests-xml', '--test-suffix', '--test-files-file', '--test-id-filter-file',
            '--run-test-id', '--extension', '--atleast-version', '--printer', '--min', '--memory-limit', '-d',
            '--colors', '--columns',
        ];

        foreach ($simpleCommands as $rawTokens) {
            $tokens = self::normalizeCommandTokens($rawTokens);
            if ($tokens === []) {
                continue;
            }

            $startIndex = null;
            if (basename($tokens[0]) === 'pest') {
                $startIndex = 1;
            } elseif (basename($tokens[0]) === 'php' && isset($tokens[1]) && basename($tokens[1]) === 'pest') {
                $startIndex = 2;
            }

            if ($startIndex === null) {
                continue;
            }

            $args = array_slice($tokens, $startIndex);
            $hasParallel = false;
            foreach ($args as $arg) {
                if ($arg === '--parallel' || str_starts_with($arg, '--parallel=')) {
                    $hasParallel = true;
                    break;
                }
            }
            if (! $hasParallel) {
                continue;
            }

            $paths = 0;
            $skipNext = false;
            foreach ($args as $arg) {
                if ($skipNext) {
                    $skipNext = false;

                    continue;
                }
                if ($arg === '--') {
                    continue;
                }
                if (in_array($arg, $valueFlags, true)) {
                    $skipNext = true;

                    continue;
                }
                if (str_starts_with($arg, '-')) {
                    continue;
                }
                if ($arg !== '') {
                    $paths++;
                }
            }

            if ($paths >= 2) {
                return true;
            }
        }

        return false;
    }

    /** @param  list<list<string>>  $simpleCommands */
    private static function isGrepOrTestOnlyCommand(array $simpleCommands): bool
    {
        $hasWeakCheck = false;
        $hasRealRunner = false;

        foreach ($simpleCommands as $rawTokens) {
            $tokens = self::normalizeCommandTokens($rawTokens);
            if ($tokens === []) {
                continue;
            }

            $head = $tokens[0];
            $base = basename($head);
            $sub = $tokens[1] ?? '';
            $sub2 = $tokens[2] ?? '';

            if (in_array($base, ['grep', 'egrep', 'fgrep', 'rg', 'test', '[', '[['], true)) {
                $hasWeakCheck = true;

                continue;
            }

            if (self::isRealRunnerCommand($head, $base, $sub, $sub2, $tokens)) {
                $hasRealRunner = true;
            }
        }

        return $hasWeakCheck && ! $hasRealRunner;
    }

    /** @param  list<string>  $tokens */
    private static function isRealRunnerCommand(string $head, string $base, string $sub, string $sub2, array $tokens): bool
    {
        if (in_array($base, [
            'pest', 'phpunit', 'vitest', 'jest', 'tsc', 'phpstan', 'pint',
            'eslint', 'prettier', 'swamp', 'pytest', 'rspec', 'mocha', 'playwright',
            'check-crates', 'task-check',
        ], true)) {
            return true;
        }

        if (preg_match('/^(?:check|build|swamp)-[a-z0-9-]+$/', $base) === 1) {
            return true;
        }

        if ($base === 'composer' && $sub !== '') {
            return true;
        }

        if ($base === 'artisan' && $sub === 'test') {
            return true;
        }

        if ($base === 'php' && (
            ($sub === 'artisan' && $sub2 === 'test')
            || in_array(basename($sub), ['pest', 'phpunit', 'phpstan', 'pint'], true)
        )) {
            return true;
        }

        if (in_array($base, ['bun', 'npm', 'pnpm', 'yarn'], true)) {
            if (in_array($sub, ['test', 'types', 'lint', 'check', 'build'], true)) {
                return true;
            }
            if ($sub === 'run' && preg_match('/^(?:test|types|typecheck|lint|check|build)/i', $sub2) === 1) {
                return true;
            }
        }

        if ($base === 'cargo' && in_array($sub, ['test', 'clippy', 'check', 'nextest'], true)) {
            return true;
        }

        if ($base === 'deno' && in_array($sub, ['test', 'check', 'lint'], true)) {
            return true;
        }

        if ($base === 'go' && in_array($sub, ['test', 'vet'], true)) {
            return true;
        }

        if ($base === 'node' && in_array('--test', $tokens, true)) {
            return true;
        }

        if (in_array($base, ['python', 'python3'], true) && $sub === '-m' && in_array($sub2, ['pytest', 'unittest'], true)) {
            return true;
        }

        return false;
    }

    private static function hasVagueOutcomeHedge(string $expectedOutcome): bool
    {
        return preg_match('/(?<![\/\w])(?:etc\.?(?![\/\w])|and\s+so\s+on\b|tbd\b|figure\s+out\b)/i', $expectedOutcome) === 1;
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

    /**
     * @param  array<string, mixed>|TaskDeliverable  $deliverable
     * @return list<string>
     */
    private static function deliverablePaths(array|TaskDeliverable $deliverable): array
    {
        if ($deliverable instanceof TaskDeliverable) {
            return $deliverable->paths;
        }

        $raw = $deliverable['paths'] ?? null;
        if (! is_array($raw)) {
            return [];
        }

        return array_values(array_filter($raw, is_string(...)));
    }
}
