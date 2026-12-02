<?php

declare(strict_types=1);

namespace Orbit\Extensions\Conn\Jobs;

use App\Domain\Gateway\GatewayQueue;
use Illuminate\Contracts\Queue\ShouldQueue;
use Illuminate\Foundation\Queue\Queueable;
use Orbit\Extensions\Conn\Domain\RustConnOperations;

final class RunRustConnOperation implements ShouldQueue
{
    use Queueable;

    public int $tries = 90;

    public int $backoff = 15;

    public int $timeout = 80;

    public function __construct(public int $operationId)
    {
        $this->onConnection(GatewayQueue::Connection)->onQueue(GatewayQueue::OperationStarts->value);
    }

    public function handle(RustConnOperations $rust): void
    {
        $rust->run($this->operationId);
    }
}
