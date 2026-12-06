<?php

declare(strict_types=1);

namespace App\Domain\Operations;

use App\Domain\Nodes\NodeAgentRekeyProjection;
use App\Domain\Nodes\NodeRoleRemovalProjection;

final readonly class CoreReceiptProjections implements DirectReceiptContribution
{
    public function receiptProjections(): array
    {
        return [
            'node.agent_rekey' => NodeAgentRekeyProjection::class,
            'node.role_remove' => NodeRoleRemovalProjection::class,
        ];
    }
}
