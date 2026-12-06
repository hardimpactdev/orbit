<?php

declare(strict_types=1);

namespace App\Console\Commands;

use App\Domain\Nodes\ManagedNodeEligibility;
use App\Domain\Nodes\RustNodeAgentRekey;
use App\Domain\Operations\OperationIdempotency;
use App\Domain\Shared\ResourceOperationException;
use App\Models\Node;
use App\Models\Operation;
use Illuminate\Console\Command;
use Throwable;

final class RekeyNodeAgentCommand extends Command
{
    #[\Override]
    protected $signature = 'orbit:node-agent-rekey {node : Node ID} {--attempt=1 : Request number; a higher number asks again, with the pending key if one is unsettled}';

    #[\Override]
    protected $description = 'Write a new Node agent key through the Node executor; only its verifier is recorded.';

    public function handle(OperationIdempotency $identity, RustNodeAgentRekey $rekey): int
    {
        [$nodeId, $attempt] = array_map(static fn ($value) => filter_var($value, FILTER_VALIDATE_INT, ['options' => ['min_range' => 1]]),
            [$this->argument('node'), $this->option('attempt')]);
        $node = $nodeId === false ? null : Node::query()->find($nodeId);
        if ($nodeId === false || $attempt === false || $node === null || ! app(ManagedNodeEligibility::class)->allows($node)) {
            $this->error('A rekey requires a positive attempt and an active, managed Linux Node.');

            return self::FAILURE;
        }
        $key = "node-agent-rekey-{$nodeId}-{$attempt}";
        try {
            $operation = $identity->under(RustNodeAgentRekey::Kind, $key, hash('sha256', json_encode([$nodeId, $attempt], JSON_THROW_ON_ERROR)),
                static fn (): Operation => $identity->replay(RustNodeAgentRekey::Kind) ?? $rekey->admit($node));
        } catch (ResourceOperationException $refusal) {
            $this->error("{$refusal->errorCode}: {$refusal->getMessage()}");

            return self::FAILURE;
        } catch (Throwable) {
            $this->error('The rekey was not admitted. Check the Node and the request number.');

            return self::FAILURE;
        }
        $this->info("Agent rekey Operation #{$operation->id}. Follow it with operation:show.");

        return self::SUCCESS;
    }
}
