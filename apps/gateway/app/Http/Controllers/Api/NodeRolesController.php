<?php

declare(strict_types=1);

namespace App\Http\Controllers\Api;

use App\Actions\Nodes\AdmitNodeRoleOperationAction;
use App\Actions\Nodes\ListNodeRolesAction;
use App\Data\Nodes\NodeRoleAssignmentData;
use App\Data\Operations\OperationData;
use App\Domain\Nodes\NodeRoleValidationException;
use App\Domain\Nodes\RoleAssignmentException;
use App\Domain\Nodes\RoleName;
use App\Domain\Nodes\RoleRegistry;
use App\Domain\Nodes\RustNodeRoles;
use App\Http\Authorization\RequiresNodeAccess;
use App\Http\Authorization\ServingNode;
use App\Http\Controllers\Controller;
use App\Http\Requests\Nodes\AddNodeRoleRequest;
use App\Http\Requests\Nodes\RelocateNodeRoleRequest;
use App\Http\Requests\Nodes\RemoveNodeRoleRequest;
use App\Http\Requests\Operations\StartsOperation;
use App\Models\Node;
use App\Models\NodeRole;
use Illuminate\Http\JsonResponse;
use Illuminate\Http\Request;

final class NodeRolesController extends Controller
{
    #[RequiresNodeAccess(ServingNode::Target)]
    public function index(Request $request, Node $node, ListNodeRolesAction $action): JsonResponse
    {
        return response()->json([
            'data' => $action
                ->execute($node)
                ->map(
                    static fn (NodeRole $assignment): array => NodeRoleAssignmentData::fromModel(
                        $assignment,
                    )->toArray(),
                )
                ->values()
                ->all(),
            'meta' => $this->meta($request),
        ]);
    }

    #[RequiresNodeAccess(ServingNode::Target)]
    #[StartsOperation('node.role_add', kindWhenTrue: ['converge_existing' => 'node.role_converge'])]
    public function store(
        AddNodeRoleRequest $request,
        Node $node,
        AdmitNodeRoleOperationAction $action,
        RoleRegistry $registry,
        RustNodeRoles $rust,
    ): JsonResponse {
        $role = $request->role();
        $this->guardMutable($role, $registry);
        if (($response = $rust->add($request, $node, $role, $request->convergeExisting(), $request->agentClients())) !== null) {
            return $response;
        }

        try {
            $result = $action->add($node, $role, $request->convergeExisting(), $request->analyticsSettings(),
                requestId: $request->attributes->getString('orbit.request_id'), full: $request->full(), agentClients: $request->agentClients());
        } catch (RoleAssignmentException $exception) {
            throw new NodeRoleValidationException(
                message: $exception->getMessage(),
                details: ['field' => 'role', 'role' => $role->value],
            );
        }

        return response()->json(
            [
                'data' => OperationData::fromModel($result)->toArray(),
                'meta' => $this->meta($request),
            ],
            202,
        );
    }

    #[RequiresNodeAccess(ServingNode::Gateway)]
    #[StartsOperation('node.role_relocate')]
    public function relocate(
        RelocateNodeRoleRequest $request,
        Node $node,
        AdmitNodeRoleOperationAction $action,
    ): JsonResponse {
        $operation = $action->relocate($node, $request->role(), $request->force(), $request->from(),
            requestId: $request->attributes->getString('orbit.request_id'));

        return response()->json(['data' => OperationData::fromModel($operation)->toArray(), 'meta' => $this->meta($request)], 202);
    }

    #[RequiresNodeAccess(ServingNode::RoleMutation)]
    #[StartsOperation('node.role_remove')]
    public function destroy(
        RemoveNodeRoleRequest $request,
        Node $node,
        AdmitNodeRoleOperationAction $action,
        RoleRegistry $registry,
        RustNodeRoles $rust,
    ): JsonResponse {
        $role = $request->role();
        $this->guardMutable($role, $registry, removing: true);
        if (($response = $rust->remove($request, $node, $role, $request->force(), $request->offline(), $request->purgeData())) !== null) {
            return $response;
        }
        $operation = $action->remove($node, $role, $request->force(), $request->purgeData(), $request->offline(),
            requestId: $request->attributes->getString('orbit.request_id'));

        return response()->json(['data' => OperationData::fromModel($operation)->toArray(), 'meta' => $this->meta($request)], 202);
    }

    private function guardMutable(RoleName $role, RoleRegistry $registry, bool $removing = false): void
    {
        if ($removing ? $registry->removable($role) : $registry->definition($role)->mutable) {
            return;
        }

        throw new NodeRoleValidationException(
            message: "Role [{$role->value}] is protected from generic mutation.",
            details: ['field' => 'role', 'role' => $role->value],
        );
    }

    /** @return array{request_id: string} */
    private function meta(Request $request): array
    {
        return ['request_id' => $request->attributes->getString('orbit.request_id')];
    }
}
