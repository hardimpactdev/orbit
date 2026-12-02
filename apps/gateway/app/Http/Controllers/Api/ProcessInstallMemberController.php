<?php

declare(strict_types=1);

namespace App\Http\Controllers\Api;

use App\Domain\Processes\RustProcessInstallMember;
use App\Http\Controllers\Controller;
use App\Http\Requests\Operations\ProcessInstallMemberRequest;
use App\Models\Operation;
use App\Support\ValidatedData;
use Illuminate\Http\JsonResponse;

final class ProcessInstallMemberController extends Controller
{
    public function advance(ProcessInstallMemberRequest $request, Operation $operation, RustProcessInstallMember $install): JsonResponse
    {
        $result = $install->advance($operation, ValidatedData::string($request->validated('run_id')), ValidatedData::integer($request->validated('process_id')));

        return response()->json(['data' => $result])->header('Cache-Control', 'private, no-store');
    }
}
