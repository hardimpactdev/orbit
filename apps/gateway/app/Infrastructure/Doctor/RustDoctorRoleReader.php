<?php

declare(strict_types=1);

namespace App\Infrastructure\Doctor;

use App\Data\Doctor\DoctorFamilyReportData;
use App\Data\Doctor\DoctorIssueData;
use App\Domain\Doctor\DoctorFamily;
use App\Domain\Doctor\DoctorFamilyInspection;
use App\Domain\Doctor\DoctorIssueKind;
use App\Domain\NodeFacts\NodeFactKind;
use App\Domain\Shared\LifecycleStatus;
use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\Nodes\NodeRoleServiceCatalog;
use App\Infrastructure\Processes\CommandDeadline;
use App\Models\NodeRole;
use Illuminate\Database\Eloquent\Collection;
use Illuminate\Http\Client\ConnectionException;
use Illuminate\Http\Request;
use Illuminate\Support\Facades\Http;
use stdClass;
use UnexpectedValueException;

final readonly class RustDoctorRoleReader
{
    public function __construct(private NodeRoleServiceCatalog $services, private CommandDeadline $deadline) {}

    public function enabled(): bool
    {
        return config()->string('orbit.rust_doctor_role_socket') !== '';
    }

    /** @param Collection<int, NodeRole> $roles */
    public function read(Request $request, DoctorFamilyInspection $check, Collection $roles): DoctorFamilyReportData
    {
        $rows = [];
        foreach ($roles as $index => $role) {
            $status = $role->status;
            $rows[$index] = [
                'id' => $role->id,
                'status' => $status->value,
                'role' => $status === LifecycleStatus::Active ? null : $role->role->value,
                'services' => [],
            ];
        }

        $units = null;
        foreach ($roles->where('status', LifecycleStatus::Active) as $index => $role) {
            $name = $role->role;
            $services = $this->services->forRole($name, $check->node);
            $rows[$index]['role'] = $name->value;
            $rows[$index]['services'] = $services;
            if ($services !== [] && $units === null) {
                // Stock validates the Units object after deriving the first catalog with a service.
                $units = self::units($check);
            }
        }

        try {
            $reply = Http::withoutRedirecting()->connectTimeout(1)->timeout($this->deadline->cap(15))
                ->withOptions(['proxy' => '', 'curl' => [CURLOPT_UNIX_SOCKET_PATH => config()->string('orbit.rust_doctor_role_socket')]])
                ->withHeaders([
                    'X-Orbit-Ingress-Peer' => $request->server->getString('REMOTE_ADDR'),
                    'X-Orbit-Request-Id' => $request->attributes->getString('orbit.request_id'),
                ])
                ->acceptJson()->post('http://127.0.0.1/api/v1/private/doctor/role', [
                    'node' => ['id' => $check->node->id, 'name' => $check->node->name],
                    'agent' => $check->agent?->toArray(),
                    'roles' => array_values($rows),
                    'units' => $units ?? [],
                ]);
        } catch (ConnectionException) {
            throw self::failed();
        }

        $answer = $reply->object();
        if (! $reply->ok() || ! $answer instanceof stdClass || ($answer->kind ?? null) !== 'report'
            || count(get_object_vars($answer)) !== 3 || ! is_int($answer->checked ?? null) || $answer->checked < 0
            || ! is_array($answer->findings ?? null)) {
            throw self::failed();
        }

        $issues = [];
        foreach ($answer->findings as $finding) {
            $issues[] = self::issue($check, $finding);
        }

        return DoctorFamilyReportData::fromIssues(DoctorFamily::Role, $answer->checked, $issues);
    }

    /** @return list<mixed> */
    private static function units(DoctorFamilyInspection $check): array
    {
        try {
            $units = $check->fact(NodeFactKind::Units)['units'] ?? null;
        } catch (UnexpectedValueException) {
            return [];
        }

        return is_array($units) ? array_values($units) : [];
    }

    private static function issue(DoctorFamilyInspection $check, mixed $finding): DoctorIssueData
    {
        if (! $finding instanceof stdClass) {
            throw self::failed();
        }
        if (get_object_vars($finding) === ['kind' => 'inspection_failed']) {
            return DoctorIssueData::fromInternal(DoctorFamily::Role, 'role.inspection_failed', DoctorIssueKind::Unverifiable,
                'node:'.$check->node->id, mb_substr($check->node->name, 0, 255),
                'One or more checks have no usable fact from the Node agent.', 'verifiable', 'unverifiable');
        }
        if (count(get_object_vars($finding)) !== 4 || ! is_int($finding->role_id ?? null) || $finding->role_id <= 0
            || ! is_string($finding->role ?? null) || ! is_string($finding->observed ?? null)) {
            throw self::failed();
        }

        return match ($finding->kind ?? null) {
            'lifecycle_not_active' => DoctorIssueData::fromInternal(DoctorFamily::Role, 'role.lifecycle_not_active', DoctorIssueKind::Drift,
                $finding->role_id, $finding->role, 'Role lifecycle is not active.', 'active', $finding->observed),
            'services_inactive' => DoctorIssueData::fromInternal(DoctorFamily::Role, 'role.services_inactive', DoctorIssueKind::Drift,
                $finding->role_id, $finding->role, 'A role service is not active.', 'active', mb_substr($finding->observed, 0, 255)),
            default => throw self::failed(),
        };
    }

    private static function failed(): ResourceOperationException
    {
        return new ResourceOperationException('doctor.gateway_read_failed', 'The Gateway could not complete the Doctor role inspection.', 503);
    }
}
