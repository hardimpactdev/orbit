<?php

declare(strict_types=1);

namespace App\Infrastructure\Proof;

use stdClass;
use Symfony\Component\Process\Process;
use Throwable;

/** A bounded private exchange without inherited credentials or report content in argv. */
final class PrivateProofEvaluator
{
    /** @param array<string,mixed> $input */
    public static function exchange(string $binary, string $command, array $input): ?stdClass
    {
        if (! is_file($binary) || ! is_executable($binary)) {
            return null;
        }
        try {
            $process = new Process(['/usr/bin/env', '-i', $binary, $command], input: json_encode($input, JSON_THROW_ON_ERROR), timeout: 5);
            $process->run();
            $receipt = $process->isSuccessful() ? json_decode($process->getOutput(), flags: JSON_THROW_ON_ERROR) : null;

            return $receipt instanceof stdClass ? $receipt : null;
        } catch (Throwable) {
            return null;
        }
    }
}
