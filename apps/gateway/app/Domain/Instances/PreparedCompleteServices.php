<?php

declare(strict_types=1);

namespace App\Domain\Instances;

/** The signed observations captured while the ordinary Create still owns its Instance fence. */
final readonly class PreparedCompleteServices
{
    /**
     * @param  array<string, mixed>  $provisioning
     * @param  array<string, array<string, mixed>>  $steps
     */
    public function __construct(
        public int $create,
        public int $runtime,
        public int $node,
        public int $instance,
        public string $caller,
        public float $expires,
        public array $provisioning,
        public array $steps,
    ) {}
}
