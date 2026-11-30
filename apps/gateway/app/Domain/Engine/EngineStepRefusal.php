<?php

declare(strict_types=1);

namespace App\Domain\Engine;

use RuntimeException;
use Throwable;

/**
 * A Gateway step that refuses by design records its own error code, not `engine.<step>_failed`, and is not reported. Its `detail`
 * is the step's public failure detail, which the step records and the Operation shows as `error.detail`: a fixed sentence with
 * only numeric IDs, step names and fixed codes or kinds. It never holds a string taken from a file, a Node's reply, an exception
 * or user input; such a string goes only in the message, which nothing records. The message is the detail when none is given.
 */
final class EngineStepRefusal extends RuntimeException
{
    public function __construct(public readonly string $errorCode, public readonly string $detail, ?string $message = null, ?Throwable $previous = null)
    {
        parent::__construct($message ?? $detail, 0, $previous);
    }
}
