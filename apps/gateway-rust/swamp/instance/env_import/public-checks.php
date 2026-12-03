<?php

declare(strict_types=1);

use App\Models\Operation;
use Illuminate\Support\Facades\DB;

/** @return array<string, bool> */
function publicInstanceChecks(string $base, Operation $operation, string $kind, string $suffix, string $invalidCode): array
{
    $checks = [];
    $accepted = json_decode(file_get_contents($base.'/accepted.json'), true, flags: JSON_THROW_ON_ERROR);
    $rpc = json_decode(file_get_contents($base.'/mcp-replay.json'), true, flags: JSON_THROW_ON_ERROR);
    $mcp = json_decode($rpc['result']['content'][0]['text'], true, flags: JSON_THROW_ON_ERROR);
    $checks['mcp_replays_same_operation'] = ($mcp['poll']['tool'] ?? null) === 'operation-show'
        && ($mcp['operation']['id'] ?? null) === $operation->id
        && ($mcp['operation']['kind'] ?? null) === $kind;
    $requests = [$accepted['meta']['request_id'], $mcp['meta']['request_id'] ?? ''];
    foreach (['unknown', 'inactive', 'no-access', 'invalid', 'outage', 'rollback'] as $name) {
        $response = json_decode(file_get_contents($base.'/'.$name.'.json'), true, flags: JSON_THROW_ON_ERROR);
        $headers = file_get_contents($base.'/'.$name.'.headers');
        $found = preg_match('/^X-Orbit-Request-Id: ([-a-z0-9]+)\r?$/im', $headers, $matches) === 1;
        $checks['request_id_'.str_replace('-', '_', $name)] = $found;
        $requests[] = $matches[1] ?? '';
        if ($name === 'rollback') {
            $checks['php_switchback_replays_same_operation'] = $response['data']['id'] === $operation->id;
        } else {
            $code = match ($name) {
                'unknown', 'inactive' => 'peer.identity_unknown',
                'no-access' => 'node_access.required',
                'invalid' => $invalidCode,
                'outage' => 'instance.gateway_unavailable',
            };
            $checks[str_replace('-', '_', $name).'_error'] = $response['error']['code'] === $code;
        }
    }
    $checks['one_activity_per_request'] = count(array_unique($requests)) === count($requests)
        && array_all($requests, static fn (string $id): bool => DB::table('activity_log')->where('request_id', $id)->count() === 1);
    $checks['rust_served_http_and_mcp'] = substr_count(
        file_get_contents($base.'/instance.log'),
        'family-ingress '.json_encode(['POST', '/api/v1/instances/1/'.$suffix, '127.0.0.1', 202], JSON_THROW_ON_ERROR | JSON_UNESCAPED_SLASHES),
    ) === 3;
    return $checks;
}
