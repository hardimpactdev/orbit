<?php

declare(strict_types=1);

namespace Orbit\Extensions\Conn\Data;

use Spatie\LaravelData\Data;

/** Descriptor of an Orbit-hosted web panel advertised to Conn. */
final class ConnPanelData extends Data
{
    /**
     * @param  list<ConnPanelToolData>  $tools
     */
    public function __construct(
        public string $id,
        public string $name,
        public string $icon,
        public string $url,
        public bool $needsProject,
        public array $tools,
    ) {}
}
