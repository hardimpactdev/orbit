<?php

declare(strict_types=1);

namespace App\Domain\Engine;

use App\Models\Node;

interface NatsProfileAuthenticator
{
    /**
     * Refuses unless this active peer has collection access and holds a current binding with the given event key.
     * Returns the remaining valid lifetime in seconds (positive, capped at {@see NodeBusAccess::LifetimeSeconds}).
     */
    public function authorizeProfileNats(Node $peer, string $eventKey): int;
}
