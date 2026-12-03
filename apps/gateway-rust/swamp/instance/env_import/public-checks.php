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

/** @return array<string, mixed> */
function instanceReverbProof(string $base, Operation $operation): array
{
    $accepted = json_decode(file_get_contents($base.'/accepted.json'), true, flags: JSON_THROW_ON_ERROR);
    $request = $accepted['meta']['request_id'];
    $capture = $base.'/capture/frames.jsonl';
    $events = [];
    for ($i = 0; $i < 70; $i++) {
        $events = [];
        foreach (is_file($capture) ? file($capture, FILE_IGNORE_NEW_LINES | FILE_SKIP_EMPTY_LINES) : [] as $line) {
            $frame = json_decode($line, true);
            if (($frame['channel'] ?? null) !== 'private-orbit') {
                continue;
            }
            $record = json_decode($frame['data'], true, flags: JSON_THROW_ON_ERROR);
            $event = $frame['event'];
            $data = $record['data'];
            $selected = ($event === 'operation.created' && $record['id'] === $operation->id)
                || ($event === 'operation.updated' && $record['id'] === $operation->id && $data['status'] === 'succeeded')
                || (str_starts_with($event, 'activity.') && $data['request_id'] === $request);
            if ($selected) {
                $events[$event][] = $data;
            }
        }
        if (count($events) === 4) {
            break;
        }
        usleep(100_000);
    }

    $counts = array_map(count(...), $events);
    sort($counts);
    if ($counts !== [1, 1, 1, 1] || ! is_file($base.'/capture/unauthorized-denied')) {
        $shape = [];
        foreach (['operation.created', 'operation.updated', 'activity.created', 'activity.updated'] as $name) {
            $shape[] = count($events[$name] ?? []);
        }
        fwrite(STDERR, 'fixture-check: reverb_events_'.implode('_', $shape)."\n");
        throw new RuntimeException('Expected one Reverb creation and settlement for the Operation and Activity.');
    }
    $final = $events['operation.updated'][0];
    if ($final['status'] !== 'succeeded' || $final['sequence'] !== $operation->sequence) {
        fwrite(STDERR, "fixture-check: reverb_terminal_sequence\n");
        throw new RuntimeException('The terminal Reverb Operation differs from the public Operation.');
    }

    foreach (['activity.created', 'activity.updated'] as $event) {
        $events[$event][0]['request_id'] = 'admission';
        $events[$event][0]['occurred_at'] = 'timestamp';
        if ($events[$event][0]['duration_ms'] !== null) {
            $events[$event][0]['duration_ms'] = 0;
        }
        // The authorized subscriber makes its own Activity before the admitted request.
        $events[$event][0]['id'] = 'admission';
    }
    ksort($events);

    return $events;
}
