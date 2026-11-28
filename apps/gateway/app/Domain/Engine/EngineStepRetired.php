<?php

declare(strict_types=1);

namespace App\Domain\Engine;

use RuntimeException;

/**
 * A Node step bound to an action this release no longer sends: the engine signs and publishes nothing for it, on its first send or
 * on a retry, and fails it with `errorCode`, so the Operation ends as that step's failure.
 */
final class EngineStepRetired extends RuntimeException
{
    public function __construct(public readonly string $errorCode, string $message)
    {
        parent::__construct($message);
    }
}
