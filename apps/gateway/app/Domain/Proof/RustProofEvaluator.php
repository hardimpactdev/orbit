<?php

declare(strict_types=1);

namespace App\Domain\Proof;

use App\Models\Operation;
use App\Support\ValidatedData;
use Illuminate\Support\Facades\Process;
use RuntimeException;

/** Call the Gateway-local evaluator selected when this Operation was admitted. */
final class RustProofEvaluator
{
    public const string StateKey = 'proof_rust_evaluator_v1';

    /** @return array<string,string> */
    public static function reportBinding(string $kind, int $version, ?Operation $parent): array
    {
        if ($version !== 1) {
            return [];
        }
        $setting = match (true) {
            $kind === 'proof.verify' && $parent === null => 'proof_verify',
            $kind === 'proof.command' && $parent?->kind === 'proof.run' => 'proof_command',
            default => null,
        };
        $path = $setting === null ? null : config("proof.rust_report_evaluators.{$setting}");

        return is_string($path) && str_starts_with($path, '/') ? [self::StateKey => $path] : [];
    }

    /**
     * @param  array<string,mixed>  $fields
     * @return array<string,mixed>
     */
    private static function evaluate(Operation $operation, string $kind, string $command, array $fields): array
    {
        $binary = $operation->state[self::StateKey] ?? null;
        if ($operation->kind !== $kind || $operation->operation_version !== 1 || ! is_string($binary) || ! str_starts_with($binary, '/')) {
            throw new RuntimeException('Invalid Rust proof evaluator binding.');
        }
        $process = Process::timeout(30)->input(json_encode(['operation' => $operation->id, ...$fields], JSON_THROW_ON_ERROR))
            ->run([$binary, $command]);
        if (! $process->successful()) {
            throw new RuntimeException('Rust proof evaluator did not return a verdict.');
        }
        $result = json_decode($process->output(), true, flags: JSON_THROW_ON_ERROR);
        if (! is_array($result) || ($result['operation'] ?? null) !== $operation->id) {
            throw new RuntimeException('Rust proof verdict has a different Operation.');
        }

        return ValidatedData::object($result);
    }

    /** @return array<string,mixed> */
    public static function verify(Operation $operation, string $run, string $status, ?string $error, string $report): array
    {
        $result = self::evaluate($operation, 'proof.verify', 'proof:verify-report', [
            'run' => $run,
            'command' => $operation->input['command'],
            'file' => $operation->input['file'],
            'native_status' => $status,
            'native_error_code' => $error,
            'report_base64' => base64_encode($report),
        ]);

        return self::verdict($result, $run);
    }

    /**
     * @param  list<array<string,mixed>>  $assignments
     * @return array{ran: bool, cases: list<array<string,mixed>>}
     */
    public static function command(Operation $operation, string $run, array $assignments, string $report): array
    {
        $parent = $operation->parent_operation_id;
        if (! is_int($parent) || $parent !== ($operation->input['proof_operation_id'] ?? null)) {
            throw new RuntimeException('Invalid Rust proof command parent.');
        }
        $result = self::evaluate($operation, 'proof.command', 'proof:command-report', [
            'run' => $run,
            'parent' => $parent,
            'assignments' => array_map(static fn (array $assignment): array => array_intersect_key(
                $assignment, array_flip(['command', 'file', 'batch', 'cases']),
            ), $assignments),
            'report_base64' => base64_encode($report),
        ]);
        if (($result['parent'] ?? null) !== $parent || ($result['report_sha256'] ?? null) !== hash('sha256', $report)) {
            throw new RuntimeException('Rust proof command verdict has different report evidence.');
        }

        $verdict = self::verdict($result, $run);
        $cases = $verdict['cases'] ?? null;
        $ran = $verdict['ran'] ?? null;
        if (! is_bool($ran) || ! is_array($cases) || ! array_is_list($cases)) {
            throw new RuntimeException('Invalid Rust proof command verdict.');
        }

        return ['ran' => $ran, 'cases' => array_map(ValidatedData::object(...), $cases)];
    }

    /**
     * @param  array<string,mixed>  $result
     * @return array<string,mixed>
     */
    private static function verdict(array $result, string $run): array
    {
        if (($result['run'] ?? null) !== $run || ! is_array($result['verdict'] ?? null)) {
            throw new RuntimeException('Invalid Rust proof report verdict.');
        }

        return ValidatedData::object($result['verdict']);
    }

    /**
     * Use only after stock commit trust, ancestry and proof tree reads succeeded.
     *
     * @param  array<string,mixed>  $history
     * @param  list<string>  $paths
     */
    public static function equalBase(Operation $operation, string $base, string $commit, array $history, array $paths): ProofSelectionResult
    {
        $result = self::evaluate($operation, 'proof.run', 'proof:equal-base', [
            'commit' => $commit,
            'base' => $base,
            'all' => $operation->input['all'],
            'intervening' => array_keys($history),
            'paths' => $paths,
        ]);
        if (($result['merge_base'] ?? null) !== $base || ($result['selected'] ?? null) !== []
            || ($result['proof_path_count'] ?? null) !== count($paths)) {
            throw new RuntimeException('Invalid Rust proof interval result.');
        }

        return new ProofSelectionResult([], [], null, $base);
    }
}
