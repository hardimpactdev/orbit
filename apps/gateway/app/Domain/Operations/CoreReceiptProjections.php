<?php

declare(strict_types=1);

namespace App\Domain\Operations;

use App\Domain\Instances\Environment\NativeInstanceEnvironmentImportProjection;
use App\Domain\Metrics\MetricsExporterOperationProjection;
use App\Domain\Nodes\NodeAgentRekeyProjection;
use App\Domain\Nodes\NodeRoleRemovalProjection;

final readonly class CoreReceiptProjections implements DirectReceiptContribution
{
    public function receiptProjections(): array
    {
        return [
            'instance.env_import' => NativeInstanceEnvironmentImportProjection::class,
            'metrics.exporter_enable' => MetricsExporterOperationProjection::class,
            'node.agent_rekey' => NodeAgentRekeyProjection::class,
            'node.role_remove' => NodeRoleRemovalProjection::class,
        ];
    }
}
