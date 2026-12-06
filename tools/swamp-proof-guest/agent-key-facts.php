<?php

declare(strict_types=1);

// Test support only. Runs inside the nested Gateway, never installed in a release (swamp/proof/runner/steps.py `agent_key`).
//
// Compares a Node's agent key with the Gateway's record. One JSON document on stdin:
//
//   {"node": <id>, "disk_sha256": "<digest or null>", "secret": "<the key on the Node or null>"}
//
// and answers one JSON line: which recorded verifier the key on the Node matches ("current", "pending", "other" or "missing"),
// whether a pending key and its sealed transfer are recorded, and whether the key itself appears in any Operation of the Node or
// in the Gateway's logs. The digest and the key arrive on stdin only; no verifier or key leaves this program.
use App\Models\Node;
use Illuminate\Contracts\Console\Kernel;
use Illuminate\Support\Facades\DB;

require __DIR__.'/../../apps/gateway/vendor/autoload.php';
$app = require __DIR__.'/../../apps/gateway/bootstrap/app.php';
$app->make(Kernel::class)->bootstrap();
$input = json_decode(stream_get_contents(STDIN), true, flags: JSON_THROW_ON_ERROR);

// {"node": <id>, "settle_seconds": <n>} only waits, up to n seconds, until the Node has no pending key, and answers whether it settled.
if (isset($input['settle_seconds'])) {
    $deadline = microtime(true) + max(0, min(600, (int) $input['settle_seconds']));
    $settled = false;
    while (! $settled && microtime(true) < $deadline) {
        $settled = DB::table('nodes')->where('id', (int) $input['node'])->whereNull('agent_secret_pending_hash')->exists();
        $settled || usleep(500_000);
    }
    echo json_encode(['settled' => $settled], JSON_THROW_ON_ERROR)."\n";

    exit(0);
}

$node = Node::query()->findOrFail((int) $input['node']);
$disk = is_string($input['disk_sha256'] ?? null) ? $input['disk_sha256'] : null;
$current = $node->agent_secret_hash;
$pending = $node->agent_secret_pending_hash;
$matches = static fn (?string $recorded): bool => is_string($recorded) && $disk !== null && hash_equals($recorded, $disk);

$secret = is_string($input['secret'] ?? null) && $input['secret'] !== '' ? $input['secret'] : null;
$leaked = false;
if ($secret !== null) {
    foreach (DB::table('operations')->where('target_type', 'node')->where('target_id', $node->id)->get(['input', 'state', 'result']) as $row) {
        $leaked = $leaked || str_contains((string) $row->input.(string) $row->state.(string) $row->result, $secret);
    }
    foreach (glob(storage_path('logs').'/*.log') ?: [] as $log) {
        $leaked = $leaked || str_contains((string) file_get_contents($log), $secret);
    }
}

echo json_encode([
    'disk' => match (true) {
        $disk === null => 'missing',
        $matches($current) => 'current',
        $matches($pending) => 'pending',
        default => 'other',
    },
    'pending' => $pending !== null,
    // A one-way tag of the pending verifier, so a case can tell the same pending key from a new one without seeing it.
    'pending_tag' => $pending === null ? null : substr(hash('sha256', 'orbit-proof-pending:'.$pending), 0, 12),
    'transfer' => DB::table('node_agent_rekey_transfers')->where('node_id', $node->id)->exists(),
    'leaked_gateway' => $leaked,
], JSON_THROW_ON_ERROR)."\n";
