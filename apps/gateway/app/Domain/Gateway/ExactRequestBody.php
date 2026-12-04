<?php

declare(strict_types=1);

namespace App\Domain\Gateway;

/**
 * A plug-in point: request paths that keep their exact body and bound its size themselves ([Extensions](/reference/extensions#plug-in-points)).
 *
 * The middleware leaves strings and empty values intact and lets the route enforce its own application limit
 * after authorization. The web server's transport limit applies to every route, including an exact body.
 * The match applies whether or not the extension is enabled.
 */
interface ExactRequestBody
{
    /** Whether the raw request path, without a leading slash, keeps its exact body. */
    public function matches(string $path): bool;
}
