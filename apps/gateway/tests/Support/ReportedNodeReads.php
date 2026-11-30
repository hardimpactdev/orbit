<?php

declare(strict_types=1);

namespace Tests\Support;

use App\Domain\Engine\MachineBus;
use App\Domain\Engine\NodeReadBus;
use App\Domain\Executor\SignedExecutorOrder;

/**
 * A Node's reads for a test without a bus: each executor report is readable and holds what the bound MachineBus reports, so a
 * Gateway step that branches on a feature takes the path the test's bus chose, and never waits for a report. It answers no read.
 */
final class ReportedNodeReads implements NodeReadBus
{
    public function capabilities(int $node, float $deadline): array
    {
        return ['actions' => app(MachineBus::class)->nodeActions($node), 'features' => app(MachineBus::class)->nodeFeatures($node)];
    }

    public function features(int $node, float $deadline): ?array
    {
        return app(MachineBus::class)->nodeFeatures($node);
    }

    public function content(int $node, string $content, float $deadline): ?array
    {
        return null;
    }

    public function read(int $node, SignedExecutorOrder $order, float $deadline): ?array
    {
        return null;
    }

    public function readAll(int $node, array $orders, float $deadline): array
    {
        return array_fill(0, count($orders), null);
    }
}
