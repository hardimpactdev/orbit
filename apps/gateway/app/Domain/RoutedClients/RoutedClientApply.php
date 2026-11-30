<?php

declare(strict_types=1);

namespace App\Domain\RoutedClients;

use App\Models\Node;
use SensitiveParameter;

/**
 * Applies an agent Node's client profile to its Conn Server live (docs/decisions/0274-provision-routed-agent-clients-on-agent-nodes.md#r6-live-apply).
 * The conn extension binds it.
 */
interface RoutedClientApply
{
    /**
     * Whether the Node's managed Conn Server takes the live apply: null when it does, else why not (no registration, no provider-instance
     * route). It writes nothing, so the converge asks it before any write of its own.
     */
    public function ready(Node $node): ?RoutedClientOutcome;

    /** The identity of the Node's host Conn Server registrations, so a new or replaced one wakes the converge. */
    public function registration(Node $node): string;

    /** `$key` replaces the profile's placeholder key in the instances sent to Conn. */
    public function apply(Node $node, RoutedClientProfile $profile, #[SensitiveParameter] string $key): RoutedClientOutcome;
}
