<?php

declare(strict_types=1);

namespace App\Infrastructure\Engine;

use App\Domain\Operations\DirectOperation;
use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\Swamp\SwampSshExecutionInput;
use App\Jobs\Operations\StartAdmittedSwampRun;
use App\Models\Node;
use App\Support\ValidatedData;
use Illuminate\Support\Facades\Bus;
use Illuminate\Support\Facades\DB;

final readonly class RustFirewallStarts
{
    /** Only the PHP front door supplies this public SSH material over the private socket. */
    public static function context(Node $node, string $kind): string
    {
        try {
            $definition = app(DirectOperation::class)->definition($kind, 1);
            if ($definition === null) {
                throw new ResourceOperationException('operation.version_unavailable', 'This Gateway does not have the pinned Operation handler.', 503);
            }
            $context = ['workflow' => $definition['workflow'], 'ssh' => app(SwampSshExecutionInput::class)->forNode($node)];
        } catch (ResourceOperationException $exception) {
            // Rust applies this error only where the validated intent actually needs Swamp.
            $context = ['status' => $exception->status, 'error' => ['code' => $exception->errorCode,
                'message' => $exception->getMessage(), 'details' => (object) $exception->details]];
        }

        return base64_encode(json_encode($context, JSON_THROW_ON_ERROR));
    }

    /** The queued job locks its Operation before starting it. A lost enqueue confirmation can safely retry the same ID. */
    public function dispatch(): void
    {
        foreach (DB::table('rust_firewall_starts')->orderBy('operation_id')->limit(16)->pluck('operation_id') as $id) {
            Bus::dispatch(new StartAdmittedSwampRun(ValidatedData::integer($id)));
            DB::table('rust_firewall_starts')->where('operation_id', $id)->delete();
        }
    }
}
