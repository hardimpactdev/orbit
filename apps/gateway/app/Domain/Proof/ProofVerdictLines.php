<?php

declare(strict_types=1);

namespace App\Domain\Proof;

/**
 * The verdict lines of one proof run: a JSON object a line, at most 1 KB each, from `runner case` or from the report step
 * of the workflow. See docs/reference/verification-cases#the-run.
 */
final class ProofVerdictLines
{
    private const array Verdicts = ['passed', 'failed', 'unrun'];

    /**
     * A failed case also keeps its failed CLI calls (`calls`): the command, exit code, error code and stderr tail of each call that did not
     * do what the case expects. A call without a command name and an integer exit code is dropped.
     *
     * @return list<array{id:string,verdict:string,seconds:int|float,cause?:string,failed?:list<string>,calls?:list<array{run:string,exit:int,code:string|null,stderr:string}>}> every line with a case id, a known verdict and a duration; any other line is dropped
     */
    public static function parse(string $report): array
    {
        $rows = [];
        foreach (explode("\n", $report) as $text) {
            $line = json_decode(trim($text), true);
            if (! is_array($line) || ! is_string($line['id'] ?? null) || $line['id'] === '' || ! in_array($line['verdict'] ?? null, self::Verdicts, true)
                || ! (is_int($line['secs'] ?? null) || is_float($line['secs'] ?? null))) {
                continue;
            }
            $failed = is_array($line['failed'] ?? null) ? array_values(array_filter($line['failed'], is_string(...))) : [];
            $calls = self::calls($line['calls'] ?? null);
            $rows[] = ['id' => $line['id'], 'verdict' => $line['verdict'], 'seconds' => $line['secs'],
                ...(is_string($line['cause'] ?? null) ? ['cause' => $line['cause']] : []), ...($failed !== [] ? ['failed' => $failed] : []),
                ...($calls !== [] ? ['calls' => $calls] : [])];
        }

        return $rows;
    }

    /** @return list<array{run:string,exit:int,code:string|null,stderr:string}> */
    private static function calls(mixed $calls): array
    {
        $kept = [];
        foreach (is_array($calls) ? $calls : [] as $call) {
            if (is_array($call) && is_string($call['run'] ?? null) && $call['run'] !== '' && is_int($call['exit'] ?? null)) {
                $kept[] = ['run' => $call['run'], 'exit' => $call['exit'], 'code' => is_string($call['code'] ?? null) ? $call['code'] : null,
                    'stderr' => is_string($call['stderr'] ?? null) ? $call['stderr'] : ''];
            }
        }

        return $kept;
    }

    /** @return list<array{batch:string,reset_seconds:int|float}> Reset timings are evidence only, separate from case verdicts. */
    public static function batches(string $report): array
    {
        $rows = [];
        foreach (explode("\n", $report) as $text) {
            $line = json_decode(trim($text), true);
            if (! is_array($line) || ! is_string($line['batch'] ?? null) || $line['batch'] === '' || ! is_array($line['reset'] ?? null)) {
                continue;
            }
            $seconds = $line['reset']['reset_seconds'] ?? null;
            if ((is_int($seconds) || is_float($seconds)) && is_finite((float) $seconds) && $seconds >= 0) {
                $rows[] = ['batch' => $line['batch'], 'reset_seconds' => $seconds];
            }
        }

        return $rows;
    }

    /**
     * The executor the nested Nodes ran (docs/cli/proof/proof.mdx#the-agent-under-test): every batch's report carries one
     * `{"batch", "agent"}` line, the delivery its setup installed and verified on the Nodes, or a null `agent` when the setup verified
     * none. `source` is `pin` or `build`; `commit` is the agent source commit and `executor_sha256` the digest that ran.
     * `error` is `absent` when no batch line exists, `unknown` when a batch line is not a recognized delivery, and `conflicting` when
     * two batches name different executors. Separate from case verdicts; the projection decides what an error does to the verdict.
     *
     * @return array{executor: array{commit:string,version:string,source:string,executor_sha256:string}|null, error: 'absent'|'unknown'|'conflicting'|null}
     */
    public static function executor(string $report): array
    {
        $found = [];
        foreach (explode("\n", $report) as $text) {
            if (! self::isAgent($text)) {
                continue;
            }
            $line = json_decode(trim($text), true);
            $agent = is_array($line) ? ($line['agent'] ?? null) : null;
            if (! is_array($agent) || ! is_string($agent['commit'] ?? null) || preg_match('/^[0-9a-f]{40}$/', $agent['commit']) !== 1
                || ! is_string($agent['version'] ?? null) || $agent['version'] === '' || ! in_array($agent['source'] ?? null, ['pin', 'build'], true)
                || ! is_string($agent['executor_sha256'] ?? null) || preg_match('/^[0-9a-f]{64}$/', $agent['executor_sha256']) !== 1) {
                return ['executor' => null, 'error' => 'unknown'];
            }
            $found[] = ['commit' => $agent['commit'], 'version' => $agent['version'], 'source' => $agent['source'], 'executor_sha256' => $agent['executor_sha256']];
        }
        if ($found === []) {
            return ['executor' => null, 'error' => 'absent'];
        }
        foreach ($found as $agent) {
            if ($agent !== $found[0]) {
                return ['executor' => null, 'error' => 'conflicting'];
            }
        }

        return ['executor' => $found[0], 'error' => null];
    }

    /** Whether the line is a batch's executor line (`{"batch", "agent"}`), recognized or not: never a verdict. */
    public static function isAgent(string $line): bool
    {
        $decoded = json_decode(trim($line), true);

        return is_array($decoded) && is_string($decoded['batch'] ?? null) && array_key_exists('agent', $decoded) && ! array_key_exists('id', $decoded);
    }
}
