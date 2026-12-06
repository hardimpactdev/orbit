<?php

declare(strict_types=1);

namespace Orbit\Extensions\AiRouter\Domain;

use App\Models\Node;
use App\Models\Route;

interface AiRouterPublicationManager
{
    /** A Caddy publication still queued or running: the steps after it ran, and it lands from the stored state. */
    public const string PendingCode = 'ai_router.caddy_publication_pending';

    /**
     * Publishes the collector site, certificate, and DNS record. A `$takeover` Route that already serves the
     * collector hostname is withdrawn in the same Caddy reload and then removed.
     */
    public function converge(Node $node, ?Route $takeover = null): void;

    public function remove(Node $node): void;
}
