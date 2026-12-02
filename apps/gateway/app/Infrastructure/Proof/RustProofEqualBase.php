<?php

declare(strict_types=1);

namespace App\Infrastructure\Proof;

use App\Domain\Proof\ProofCommandProjection;
use App\Domain\Proof\ProofEqualBaseEvidence;
use App\Domain\Proof\ProofSelectionResult;
use App\Domain\Shared\ResourceOperationException;
use App\Models\Operation;
use Symfony\Component\Process\Process;
use Throwable;

/** Evaluates one collected interval through a private, bounded stdin/stdout exchange. */
final readonly class RustProofEqualBase
{
    public const string Binding = 'rust-v1';

    public static function binary(mixed $binding): string
    {
        $binary = is_array($binding) ? ($binding[self::Binding] ?? null) : null;
        if (! is_string($binary) || ! str_starts_with($binary, '/')) {
            throw self::unavailable();
        }

        return $binary;
    }

    /**
     * @param  list<string>  $intervening
     * @param  list<string>  $paths
     */
    public function evaluate(string $binary, Operation $proof, ProofEqualBaseEvidence $evidence, array $intervening, array $paths): ProofSelectionResult
    {
        if (! is_file($binary) || ! is_executable($binary)) {
            throw self::unavailable();
        }
        $input = $proof->input;
        try {
            $process = new Process(['/usr/bin/env', '-i', $binary, 'proof:equal-base'], input: json_encode([
                'operation' => $proof->id,
                'commit' => $input['commit'],
                'base' => $input['base'],
                'all' => $input['all'],
                'branch_head' => $evidence->branchHead,
                'compared_base' => $evidence->identical,
                'commit_tree' => $evidence->commitTree,
                'proof_tree' => $evidence->proofTree,
                'intervening' => $intervening,
                'paths' => $paths,
            ], JSON_THROW_ON_ERROR), timeout: 5);
            $process->run();
            $receipt = $process->isSuccessful() ? json_decode($process->getOutput(), flags: JSON_THROW_ON_ERROR) : null;
        } catch (Throwable) {
            throw self::unavailable();
        }
        if (! $receipt instanceof \stdClass || ($receipt->operation ?? null) !== $proof->id
            || ($receipt->merge_base ?? null) !== $input['commit'] || ($receipt->selected ?? null) !== []
            || ! is_int($receipt->proof_path_count ?? null) || $receipt->proof_path_count < 0 || $receipt->proof_path_count > count($paths)) {
            throw self::unavailable();
        }

        return new ProofSelectionResult($receipt->selected, [], null, $receipt->merge_base);
    }

    private static function unavailable(): ResourceOperationException
    {
        return new ResourceOperationException(ProofCommandProjection::RunFailed, 'The bound proof evaluator could not verify the interval.', 503);
    }
}
