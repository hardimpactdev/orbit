<?php

declare(strict_types=1);

namespace App\Domain\Analytics;

use App\Domain\Operations\RoutePublicationHolds;
use App\Domain\Shared\ResourceOperationException;
use App\Models\Operation;
use App\Support\ValidatedData;

final readonly class AnalyticsPublicationHold
{
    public function __construct(private RoutePublicationHolds $holds) {}

    public function acquire(Operation $operation): void
    {
        if (! $this->holds->holdRun($operation, self::nodes($operation))) {
            throw new ResourceOperationException('route.publication_held', 'A Route write holds a Node that serves the tracking host. Enable analytics again once it ends.', 409);
        }
    }

    public function assertRetained(Operation $operation): void
    {
        $nodes = self::nodes($operation);
        if ($nodes === [] || ! $this->holds->holdsRun($operation, $nodes)) {
            throw new ResourceOperationException('analytics.publication_unconfirmed', 'The Analytics publication no longer holds its admitted Router.', 409);
        }
    }

    /** @return list<int> */
    private static function nodes(Operation $operation): array
    {
        return ValidatedData::integerList(ValidatedData::object($operation->input['tracking'])['caddy_node_ids']);
    }
}
