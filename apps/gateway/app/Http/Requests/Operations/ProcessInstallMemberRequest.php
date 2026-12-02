<?php

declare(strict_types=1);

namespace App\Http\Requests\Operations;

use App\Domain\Nodes\SwampNode;
use App\Domain\Processes\RustProcessInstallMember;
use App\Domain\Shared\ResourceOperationException;
use App\Models\Operation;

final class ProcessInstallMemberRequest extends OperationPeerRequest
{
    /** @return array<string,list<string>> */
    public function rules(): array
    {
        return ['run_id' => ['required', 'uuid'], 'process_id' => ['required', 'integer:strict', 'min:1']];
    }

    public function authorize(): bool
    {
        $operation = $this->route('operation');
        if (! $operation instanceof Operation || ! RustProcessInstallMember::selected($operation)
            || $this->peerNodeId() !== SwampNode::idOrNull()) {
            throw new ResourceOperationException('operation.execution_forbidden', 'Only the native Swamp worker may install a captured Process member.', 403);
        }

        return true;
    }
}
