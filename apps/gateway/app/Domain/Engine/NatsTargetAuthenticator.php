<?php

declare(strict_types=1);

namespace App\Domain\Engine;

use App\Models\Node;
use SensitiveParameter;

interface NatsTargetAuthenticator
{
    /** Refuses unless this peer holds the current generation's credential. */
    public function authorizeNats(Node $peer, string $environment, int $generation, #[SensitiveParameter] string $credential): void;
}
