<?php

declare(strict_types=1);

namespace App\Console\Commands;

use App\Domain\Processes\ProcessRemovalGuards;
use App\Domain\Shared\ResourceOperationException;
use App\Http\Responses\ApiErrorResponse;
use App\Models\Process;
use Illuminate\Console\Command;
use Illuminate\Http\Request;

/** Private provider for the Rust Process destroy admission. */
final class EngineProcessRemovalGuardCommand extends Command
{
    protected $signature = 'orbit:engine-process-removal-guard {process}';

    protected $hidden = true;

    public function handle(ProcessRemovalGuards $guards): int
    {
        $argument = $this->argument('process');
        $id = filter_var($argument, FILTER_VALIDATE_INT, ['options' => ['min_range' => 1]]);
        if ($id === false) {
            return self::INVALID;
        }

        $request = Request::create('/api/v1/processes/'.$id, 'DELETE');
        $process = Process::query()->find($id);
        try {
            if ($process instanceof Process) {
                $guards->check($process);
                $this->line('{"allowed":true}');

                return self::SUCCESS;
            }
            $response = ApiErrorResponse::make($request, 'http.404', 'Resource not found.', [], 404);
        } catch (ResourceOperationException $exception) {
            $response = $exception->render($request);
        }

        $this->line(json_encode([
            'allowed' => false,
            'status' => $response->getStatusCode(),
            'body' => $response->getData(assoc: true),
        ], JSON_THROW_ON_ERROR));

        return self::SUCCESS;
    }
}
