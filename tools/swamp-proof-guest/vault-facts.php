<?php

declare(strict_types=1);

// Test support only. Runs inside the nested Gateway as orbit, never installed in a release (swamp/proof/runner/steps.py `vault_facts`).
//
// Reads what vault:setup left in the Gateway's own store. One JSON document on stdin, every key optional:
//
//   {"operation": <id>}       the Operation: its kind, status, error code, engine owner, local plan, lock key, and whether its
//                             state names a Swamp run
//   {"activity": "latest"}    the newest vault:setup Activity row: its status, error code and the two secret inputs as stored
//   {"wrong": ["<text>"]}     more texts that must not appear anywhere (a wrong password a case sends)
//
// It always answers the stored configuration (its public fields, and whether its two secrets are the fixture account's), the
// verification time, the last error, the count of sealed Vault snapshots, and `leaks`: the tables where a fixture secret or a `wrong`
// text appears in any value, apart from the protected settings rows that keep them encrypted. One JSON line on stdout. No secret
// leaves this program: it prints facts only.
use Illuminate\Contracts\Console\Kernel;
use Illuminate\Support\Facades\Crypt;
use Illuminate\Support\Facades\DB;

require __DIR__.'/../../apps/gateway/vendor/autoload.php';
$app = require __DIR__.'/../../apps/gateway/bootstrap/app.php';
$app->make(Kernel::class)->bootstrap();
$input = json_decode(stream_get_contents(STDIN), true, flags: JSON_THROW_ON_ERROR);

const CREDENTIALS = '/var/lib/orbit-proof/vault/fixture.json';

$fixture = json_decode((string) file_get_contents(CREDENTIALS), true, flags: JSON_THROW_ON_ERROR);
$secrets = array_values(array_filter([$fixture['client_secret'] ?? null, $fixture['master_password'] ?? null, ...($input['wrong'] ?? [])],
    static fn (mixed $value): bool => is_string($value) && strlen($value) >= 8));

$facts = [
    'configuration' => configuration($fixture),
    'last_verified_at' => setting('vault.last_verified_at'),
    'last_error' => json_decode((string) setting('vault.last_error'), true),
    'snapshots' => DB::table('settings')->where('scope_type', 'gateway')->where('scope_id', 0)->where('key', 'like', 'vault.operation.%')->count(),
    'leaks' => leaks($secrets),
];
if (isset($input['operation'])) {
    $facts['operation'] = operation((int) $input['operation']);
}
if (($input['activity'] ?? null) === 'latest') {
    $facts['activity'] = activity();
}
echo json_encode($facts, JSON_THROW_ON_ERROR), "\n";

function setting(string $key): ?string
{
    $value = DB::table('settings')->where('scope_type', 'gateway')->where('scope_id', 0)->where('key', $key)->value('value');

    return is_string($value) ? $value : null;
}

/** @param array<string,mixed> $fixture */
function configuration(array $fixture): ?array
{
    $row = DB::table('settings')->where('scope_type', 'gateway')->where('scope_id', 0)->where('key', 'vault.configuration')->first(['value', 'is_secret']);
    if ($row === null || $row->value === null) {
        return null;
    }
    $stored = json_decode($row->is_secret ? Crypt::decryptString((string) $row->value) : (string) $row->value, true) ?: [];
    $public = array_intersect_key($stored, array_flip(['url', 'client_id', 'email', 'organization_id', 'organization_name', 'collection_id', 'collection_name']));

    return [...$public, 'encrypted' => (bool) $row->is_secret, 'keys' => count($stored),
        'device_identifier' => is_string($stored['device_identifier'] ?? null) && $stored['device_identifier'] !== '',
        'client_secret_matches' => ($stored['client_secret'] ?? null) === $fixture['client_secret'],
        'master_password_matches' => ($stored['master_password'] ?? null) === $fixture['master_password']];
}

function operation(int $id): array
{
    $row = DB::table('operations')->where('id', $id)->first(['kind', 'status', 'error_code', 'state', 'lock_key']);
    if ($row === null) {
        return ['recorded' => false];
    }
    $state = json_decode((string) $row->state, true) ?: [];

    return ['recorded' => true, 'kind' => $row->kind, 'status' => $row->status, 'error_code' => $row->error_code,
        'engine_owner' => $state['engine']['owner'] ?? null, 'local_plan' => $state['engine']['local_plan'] ?? null,
        'swamp_run' => isset($state['swamp_run_id']) && ! str_starts_with((string) $state['swamp_run_id'], 'engine-'),
        'lock_key' => $row->lock_key];
}

function activity(): ?array
{
    $row = DB::table('activity_log')->where('command', 'vault:setup')->orderByDesc('id')->first(['status', 'error_code', 'properties']);
    if ($row === null) {
        return null;
    }
    $input = (json_decode((string) $row->properties, true) ?: [])['input'] ?? [];

    return ['status' => $row->status, 'error_code' => $row->error_code,
        'client_secret' => $input['client_secret'] ?? null, 'master_password' => $input['master_password'] ?? null];
}

/** @param list<string> $secrets
 * @return list<string> */
function leaks(array $secrets): array
{
    $found = [];
    $tables = DB::select("SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite\\_%' ESCAPE '\\'");
    foreach ($tables as $table) {
        $query = DB::table($table->name);
        if ($table->name === 'settings') {
            $query->where('is_secret', false);
        }
        foreach ($query->cursor() as $row) {
            foreach ((array) $row as $value) {
                if (is_string($value) && array_any($secrets, static fn (string $secret): bool => str_contains($value, $secret))) {
                    $found[$table->name] = true;
                    continue 3;
                }
            }
        }
    }

    return array_keys($found);
}
