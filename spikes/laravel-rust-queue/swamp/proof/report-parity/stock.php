<?php

declare(strict_types=1);

use App\Domain\Proof\ProofShardVerdicts;
use App\Domain\Proof\ProofVerdictLines;
use App\Domain\Proof\ProofVerdicts;

require __DIR__.'/ProofVerdictLines.php';
require __DIR__.'/ProofVerdicts.php';
require __DIR__.'/ProofShardVerdicts.php';

$request = json_decode(stream_get_contents(STDIN), true, flags: JSON_THROW_ON_ERROR);
$report = base64_decode($request['report_base64'], true);
if ($argv[1] === 'proof:command-report') {
    $result = ProofShardVerdicts::rows($request['assignments'], $report);
} else {
    $rows = ProofVerdicts::rows($request['command'], $request['file'], $report);
    $executor = ProofVerdictLines::executor($report);
    $status = $request['native_status'];
    $error = $request['native_error_code'] ?? null;
    if (in_array($status, ['succeeded', 'failed'], true)) {
        $allPassed = ProofVerdicts::passed($rows['cases']);
        $known = ! $rows['ran'] || $executor['error'] === null;
        $passed = $status === 'succeeded' && $allPassed && $known;
        $status = $passed ? 'succeeded' : 'failed';
        $error = $passed ? null : match (true) {
            ! $rows['ran'] => 'proof.run_failed',
            $allPassed && ! $known => 'proof.executor_unknown',
            $allPassed => 'proof.restore_failed',
            default => 'proof.cases_failed',
        };
    }
    $result = ['status' => $status, 'error_code' => $error, 'cases' => $rows['cases'],
        'batches' => ProofVerdictLines::batches($report),
        'executor' => $executor['executor'], 'executor_error' => $executor['error']];
}

echo json_encode($result, JSON_THROW_ON_ERROR);
