<?php

declare(strict_types=1);

namespace App\Domain\RoutedClients;

/** What one client-profile converge did on one agent Node. */
enum RoutedClientOutcome: string
{
    /** Conn took the planned mutations. */
    case Applied = 'applied';
    /** Conn already held the profile: nothing was sent. */
    case Unchanged = 'unchanged';
    /** The Node's Conn Server has no provider-instance route (the Conn route contract of ADR 0274): nothing changed. */
    case ConnUpdateRequired = 'conn_update_required';
    /** The Node's Conn Server refused its authenticated read or answered it in another shape: nothing changed. */
    case ConnUnreadable = 'conn_unreadable';
    /** A user's own instances hold both IDs a provider's managed instance can take: that provider has none, and the rest applied. */
    case InstanceConflict = 'instance_conflict';
    /** The Node has no registered Conn Server, so the Gateway holds no admin session for it: nothing changed. */
    case ConnNotRegistered = 'conn_not_registered';
}
