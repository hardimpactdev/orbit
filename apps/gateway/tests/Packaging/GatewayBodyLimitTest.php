<?php

declare(strict_types=1);

use Illuminate\Foundation\Testing\LazilyRefreshDatabase;
use Symfony\Component\Process\Process;
use Tests\Support\MigratedDatabaseCopy;
use Tests\TestCase;

uses(TestCase::class, LazilyRefreshDatabase::class);

it('serves declared and chunked 65 MiB refusals through the packaged FrankenPHP Gateway', function (): void {
    $binary = getenv('ORBIT_FRANKENPHP') ?: '/opt/orbit-runtime/current/php/8.5/bin/frankenphp';
    expect(is_executable($binary))->toBeTrue('This packaging test needs the Orbit FrankenPHP binary.');

    $dir = sys_get_temp_dir().'/body-'.bin2hex(random_bytes(4));
    mkdir($dir, 0700);
    $database = "$dir/gateway.sqlite";
    MigratedDatabaseCopy::write($database);
    $db = new PDO("sqlite:$database");
    $db->exec("INSERT INTO nodes (name,status,platform,user,public_ssh_host,wireguard_ip) VALUES ('peer','active','linux','orbit','192.0.2.1','192.0.2.1')");
    $db->exec('INSERT INTO node_access (consumer_node_id,serving_node_id) VALUES (1,1)');

    $socket = stream_socket_server('tcp://127.0.0.1:0');
    $address = stream_socket_get_name($socket, false);
    fclose($socket);
    $server = new Process([$binary, 'run', '--config', base_path('../../swamp/ansible/files/gateway-web/Caddyfile')], cwd: $dir, env: [
        'DB_DATABASE' => $database, 'GATEWAY_APP_ROOT' => base_path(),
        'GATEWAY_PORT' => explode(':', $address)[1], 'GATEWAY_BIND_ADDRESS' => '127.0.0.1',
        'GATEWAY_TRUSTED_PROXY' => '127.0.0.1', 'GATEWAY_ADMIN_SOCKET' => 'admin.sock',
        'APP_ENV' => 'testing', 'APP_KEY' => config('app.key'), 'CACHE_STORE' => 'array',
        'GATEWAY_FAST_WORKERS' => '1', 'GATEWAY_API_WORKERS' => '1', 'XDG_CONFIG_HOME' => $dir, 'XDG_DATA_HOME' => $dir,
    ]);
    $curl = ['curl', '--noproxy', '*', '--silent', '--show-error', '--max-time', '3', '-H', 'X-Forwarded-For: 192.0.2.1',
        '-H', 'Content-Type: application/problem+JSON', '--write-out', "\n%{http_code}"];
    $server->start();
    try {
        retry(100, static function () use ($address, $server): void {
            $socket = @stream_socket_client("tcp://$address", timeout: 0.1);
            if ($socket === false) {
                throw new RuntimeException($server->isRunning() ? 'Waiting for FrankenPHP.' : 'FrankenPHP failed to start.');
            }
            fclose($socket);
        }, 20);
        $body = fopen("$dir/body.json", 'wb');
        $chunk = str_repeat(' ', 1024 * 1024);
        fwrite($body, '[]'.substr($chunk, 2));
        for ($i = 1; $i < 65; $i++) {
            fwrite($body, $chunk);
        }
        fclose($body);
        foreach ([
            // No upload: receiving the final response proves admission used only the headers.
            ['-X', 'POST', '-H', 'Content-Length: 68157440', "http://$address/api/v1/doctor"],
            ['-X', 'PATCH', '-H', 'Transfer-Encoding: chunked', '-T', "$dir/body.json", "http://$address/api/v1/projects/1"],
            ['-X', 'POST', '-H', 'Transfer-Encoding: chunked', '-T', "$dir/body.json", "http://$address/api/v1/doctor"],
        ] as $args) {
            $response = (new Process([...$curl, ...$args]))->mustRun()->getOutput();
            expect($response)->toBe("{\"error\":{\"code\":\"http.413\",\"message\":\"The request body is too large.\",\"details\":{}}}\n413");
        }
        // The granted peer passes doctor's access check; Project 1 does not exist, so its update records the 404 binding failure.
        expect($db->query("SELECT command || ' ' || error_code FROM activity_log WHERE status = 'failed' ORDER BY id")->fetchAll(PDO::FETCH_COLUMN))
            ->toBe(['doctor http.413', 'project:update http.404', 'doctor http.413'])
            ->and($db->query('SELECT COUNT(*) FROM activity_log')->fetchColumn())->toBe(3);

        // The same worker must still expose the JSON of the next, admitted chunked request.
        (new Process([...$curl, '-H', 'Transfer-Encoding: chunked', '-d', '{"families":["role"]}', "http://$address/api/v1/doctor"]))->mustRun();
        expect($db->query("SELECT json_extract(properties, '$.input.families[0]') FROM activity_log ORDER BY id DESC LIMIT 1")->fetchColumn())->toBe('role')
            ->and($server->getErrorOutput())->not->toContain('unexpected termination');
    } finally {
        $server->stop();
    }
});
