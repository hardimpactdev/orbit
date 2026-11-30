<?php

declare(strict_types=1);

namespace App\Domain\Engine;

use App\Domain\Executor\SignedExecutorOrder;
use RuntimeException;

/**
 * A signed read on the machine bus (docs/reference/executor.md#signed-reads): one order sent as a core NATS request to the Node's
 * `orbit.node.<node>.reads`, answered by its executor's result line. A read changes nothing, so it needs no stream, no Operation
 * and no receipt. Every call ends by its `$deadline` (`hrtime` seconds), the read's own request budget, on a connection of its
 * own (`App\\Infrastructure\\Engine\\DeadlineRequest`). `App\Infrastructure\Engine\EngineBus` is the NATS side.
 */
interface NodeReadBus
{
    /**
     * The actions and features the Node's executor last reported; both empty when none is fresh or the bus does not answer by
     * `$deadline`.
     *
     * @return array{actions: list<string>, features: list<string>}
     */
    public function capabilities(int $node, float $deadline): array;

    /**
     * The optional inputs the Node's executor last reported (its `features`); null when no report is readable by `$deadline`: the
     * bus did not answer, or no report is under five minutes old. A readable report without the list answers it empty.
     *
     * @return list<string>|null
     */
    public function features(int $node, float $deadline): ?array;

    /**
     * Content for one read's order, kept under `n<node>.<sha256>` as `MachineBus::putContent` keeps it; null when it went out and
     * no acknowledgement came by `$deadline`.
     *
     * @return array{sha256: string}|null
     *
     * @throws RuntimeException when it was not sent, or the store refused it.
     */
    public function content(int $node, string $content, float $deadline): ?array;

    /**
     * The executor's result line, or null when none came by `$deadline` (a reply after it is dropped).
     *
     * @return array<string, mixed>|null
     *
     * @throws RuntimeException `engine.read_failed` when the order was not sent: nothing reached the bus. A connection that closed
     *                          after the order went out is a missing reply, null.
     */
    public function read(int $node, SignedExecutorOrder $order, float $deadline): ?array;

    /**
     * Several reads sent together on one connection, so the executor answers them at once: each result line in the orders'
     * order, null for one whose reply did not come by `$deadline`.
     *
     * @param  list<SignedExecutorOrder>  $orders
     * @return list<array<string, mixed>|null>
     *
     * @throws RuntimeException `engine.read_failed` when the orders were not sent.
     */
    public function readAll(int $node, array $orders, float $deadline): array;
}
