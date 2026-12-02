<?php

declare(strict_types=1);

namespace App\Domain\Tasks;

/**
 * Whether Orbit drives a task group automatically or leaves its progression to manual commands (ADR 0276).
 */
enum TaskMode: string
{
    case Automatic = 'automatic';
    case Manual = 'manual';
}
