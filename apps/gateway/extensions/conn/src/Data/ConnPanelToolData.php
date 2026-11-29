<?php

declare(strict_types=1);

namespace Orbit\Extensions\Conn\Data;

use Spatie\LaravelData\Data;

/** One tool exposed by an Orbit-hosted Conn panel. */
final class ConnPanelToolData extends Data
{
    /**
     * @param  array<string, mixed>  $inputSchema
     */
    public function __construct(
        public string $name,
        public string $description,
        public array $inputSchema,
    ) {}
}
