<?php

declare(strict_types=1);

use App\Commands\Gateway\GatewayStatusCommand;
use App\Data\GatewayProfile;
use App\Repositories\GatewayConfigRepository;
use Illuminate\Filesystem\Filesystem;
use Illuminate\Support\Facades\Artisan;
use Illuminate\Support\Str;
use Orbit\Sdk\Requests\Gateway\ShowGatewayStatusRequest;
use Saloon\Exceptions\Request\FatalRequestException;
use Saloon\Http\Faking\MockClient;
use Saloon\Http\Faking\MockResponse;
use Saloon\Http\PendingRequest;

beforeEach(function (): void {
    $this->orbitHome = sys_get_temp_dir().'/orbit-cli-'.Str::uuid();
    config()->set('orbit.home', $this->orbitHome);
});

afterEach(function (): void {
    MockClient::destroyGlobal();
    new Filesystem()->deleteDirectory($this->orbitHome);
});

describe(GatewayStatusCommand::class, function (): void {
    it('reports the active gateway through the SDK', function (): void {
        expect(class_exists(GatewayStatusCommand::class))->toBeTrue();

        app(GatewayConfigRepository::class)->add(new GatewayProfile(
            name: 'test',
            url: 'https://10.70.0.1',
            caPath: '/home/orbit/.orbit/ca/root.pem',
        ));
        $mockClient = MockClient::global([
            ShowGatewayStatusRequest::class => MockResponse::make([
                'data' => [
                    'name' => 'orbit-gateway',
                    'status' => 'ok',
                    'version' => '0.1.0',
                    'php_version' => '8.5.8',
                    'laravel_version' => '13.26.1',
                ],
                'meta' => [
                    'request_id' => '0198e15c-bf97-7c23-8f1f-61b8fe67a844',
                ],
            ]),
        ]);

        $expectedOutput = json_encode([
            'gateway' => 'test',
            'url' => 'https://10.70.0.1',
            'name' => 'orbit-gateway',
            'status' => 'ok',
            'version' => '0.1.0',
            'php_version' => '8.5.8',
            'laravel_version' => '13.26.1',
            'desired_fleet_state' => null,
            'release' => null,
            'release_sha' => null,
            'auto_release' => null,
            'doctor' => null,
            'reconcile' => null,
            'forge_overrides' => null,
            'request_id' => '0198e15c-bf97-7c23-8f1f-61b8fe67a844',
        ], JSON_THROW_ON_ERROR | JSON_UNESCAPED_SLASHES);

        $this
            ->artisan('gateway:status', ['--json' => true])
            ->expectsOutput($expectedOutput)
            ->assertExitCode(0);

        $pendingRequest = $mockClient->getLastPendingRequest();
        $requestId = $pendingRequest?->headers()->get('X-Orbit-Request-Id');

        expect($pendingRequest?->getUrl())
            ->toBe('https://10.70.0.1/api/v1/gateway/status')
            ->and($requestId)
            ->toBeString()
            ->and(Str::isUuid($requestId))
            ->toBeTrue();
    });

    it('does not invent values for malformed gateway status fields', function (): void {
        app(GatewayConfigRepository::class)->add(new GatewayProfile(
            name: 'test',
            url: 'https://10.70.0.1',
            caPath: '/home/orbit/.orbit/ca/root.pem',
        ));
        MockClient::global([
            ShowGatewayStatusRequest::class => MockResponse::make([
                'data' => [
                    'name' => ['invalid'],
                    'status' => null,
                    'version' => 1,
                    'php_version' => false,
                    'laravel_version' => new stdClass,
                ],
                'meta' => ['request_id' => '0198e15c-bf97-7c23-8f1f-61b8fe67a844'],
            ]),
        ]);
        $expected = json_encode([
            'gateway' => 'test',
            'url' => 'https://10.70.0.1',
            'name' => '',
            'status' => '',
            'version' => '',
            'php_version' => '',
            'laravel_version' => '',
            'desired_fleet_state' => null,
            'release' => null,
            'release_sha' => null,
            'auto_release' => null,
            'doctor' => null,
            'reconcile' => null,
            'forge_overrides' => null,
            'request_id' => '0198e15c-bf97-7c23-8f1f-61b8fe67a844',
        ], JSON_THROW_ON_ERROR | JSON_UNESCAPED_SLASHES);

        $this
            ->artisan('gateway:status', ['--json' => true])
            ->expectsOutput($expected)
            ->assertExitCode(0);
    });

    it('renders malformed gateway status fields safely for humans', function (): void {
        app(GatewayConfigRepository::class)->add(new GatewayProfile(
            name: 'test',
            url: 'https://10.70.0.1',
            caPath: '/home/orbit/.orbit/ca/root.pem',
        ));
        MockClient::global([
            ShowGatewayStatusRequest::class => MockResponse::make([
                'data' => [],
                'meta' => ['request_id' => '0198e15c-bf97-7c23-8f1f-61b8fe67a844'],
            ]),
        ]);

        $this
            ->artisan('gateway:status')
            ->expectsOutputToContain('Gateway: test')
            ->expectsOutputToContain('URL                  https://10.70.0.1')
            ->expectsOutputToContain('Status               —')
            ->expectsOutputToContain('Version              —')
            ->expectsOutputToContain('Release              —')
            ->expectsOutputToContain('Automatic releases   —')
            ->expectsOutputToContain('Request ID           0198e15c-bf97-7c23-8f1f-61b8fe67a844')
            ->assertExitCode(0);
    });

    it('shows the current release and the automatic release state', function (): void {
        app(GatewayConfigRepository::class)->add(new GatewayProfile(
            name: 'test',
            url: 'https://10.70.0.1',
            caPath: '/home/orbit/.orbit/ca/root.pem',
        ));
        MockClient::global([
            ShowGatewayStatusRequest::class => MockResponse::make([
                'data' => [
                    'name' => 'orbit-gateway',
                    'status' => 'ok',
                    'version' => '0123456789ab0123456789ab0123456789ab0123',
                    'php_version' => '8.5.8',
                    'laravel_version' => '13.26.1',
                    'release' => '0123456789ab',
                    'release_sha' => '0123456789ab0123456789ab0123456789ab0123',
                    'auto_release' => ['enabled' => true, 'paused' => false, 'last_checked_at' => '2026-10-07T12:00:00Z', 'last_result' => 'up_to_date'],
                ],
                'meta' => ['request_id' => '0198e15c-bf97-7c23-8f1f-61b8fe67a844'],
            ]),
        ]);

        $this
            ->artisan('gateway:status')
            ->expectsOutputToContain('Release              0123456789ab')
            ->expectsOutputToContain('Automatic releases   enabled, last check 2026-10-07T12:00:00Z: up_to_date')
            ->assertExitCode(0);
    });

    it('fails clearly when no gateway profile is active', function (): void {
        expect(class_exists(GatewayStatusCommand::class))->toBeTrue();

        $this
            ->artisan('gateway:status')
            ->expectsOutputToContain('No active gateway profile.')
            ->assertExitCode(1);
    });

    it('renders a json failure when no gateway profile is active', function (): void {
        $expected = json_encode([
            'error' => [
                'code' => 'gateway.profile_missing',
                'message' => 'No active gateway profile.',
                'request_id' => null,
            ],
        ], JSON_THROW_ON_ERROR | JSON_UNESCAPED_SLASHES);

        $exitCode = Artisan::call('gateway:status', ['--json' => true]);

        expect($exitCode)
            ->toBe(1)
            ->and(trim(Artisan::output()))
            ->toBe($expected);
    });

    it('prints the request ID for gateway API errors', function (): void {
        app(GatewayConfigRepository::class)->add(new GatewayProfile(
            name: 'test',
            url: 'https://10.70.0.1',
            caPath: '/home/orbit/.orbit/ca/root.pem',
        ));
        MockClient::global([
            ShowGatewayStatusRequest::class => MockResponse::make(
                [
                    'error' => [
                        'code' => 'gateway.unavailable',
                        'message' => 'Gateway is unavailable.',
                        'details' => [],
                    ],
                ],
                503,
                [
                    'X-Orbit-Request-Id' => '0198e15c-bf97-7c23-8f1f-61b8fe67a844',
                ],
            ),
        ]);

        $this
            ->artisan('gateway:status')
            ->expectsOutputToContain('Gateway is unavailable.')
            ->expectsOutput('Request ID: 0198e15c-bf97-7c23-8f1f-61b8fe67a844')
            ->assertExitCode(1);
    });

    it('uses the shared json boundary for fatal transport errors', function (): void {
        app(GatewayConfigRepository::class)->add(new GatewayProfile(
            name: 'test',
            url: 'https://10.70.0.1',
        ));
        MockClient::global([
            ShowGatewayStatusRequest::class => static function (PendingRequest $pendingRequest): never {
                throw new FatalRequestException(
                    new RuntimeException('Authorization: Bearer transport-secret'),
                    $pendingRequest,
                );
            },
        ]);
        $expected = json_encode([
            'error' => [
                'code' => 'gateway.unreachable',
                'message' => 'Could not reach the gateway.',
                'request_id' => null,
            ],
        ], JSON_THROW_ON_ERROR | JSON_UNESCAPED_SLASHES);

        $exitCode = Artisan::call('gateway:status', ['--json' => true]);
        $output = trim(Artisan::output());

        expect($exitCode)->toBe(1);
        expect($output)
            ->toBe($expected)
            ->not->toContain('transport-secret');
    });
});

it('renders the recorded Doctor groups and transports the same JSON through the SDK', function (): void {
    app(GatewayConfigRepository::class)->add(new GatewayProfile(name: 'test', url: 'https://10.70.0.1'));
    run_contract('gateway/gateway-status/doctor', 'gateway:status', [], 'gateway/gateway-status/doctor.human.txt', 0);
    run_contract('gateway/gateway-status/doctor', 'gateway:status', ['--json' => true], 'gateway/gateway-status/doctor.json', 0);
});

it('prints only the Doctor health and collection time for an empty list', function (?string $at, string $line): void {
    app(GatewayConfigRepository::class)->add(new GatewayProfile(name: 'test', url: 'https://10.70.0.1'));
    MockClient::global([ShowGatewayStatusRequest::class => MockResponse::make([
        'data' => ['doctor' => ['collected_at' => $at, 'last_run_ms' => null, 'hidden_nodes' => 0, 'issues' => []]],
        'meta' => ['request_id' => '0198e15c-bf97-7c23-8f1f-61b8fe67a844'],
    ])]);
    Artisan::call('gateway:status');
    expect(Artisan::output())->toContain($line)->not->toContain('×')->not->toContain('since ');
})->with([
    ['2026-11-12T12:00:00Z', 'Doctor: healthy, collected 2026-11-12T12:00:00Z'],
    [null, 'Doctor: not collected yet'],
]);

it('shows only the hidden-Node notice and the run duration when no groups are visible', function (int $hidden, string $notice): void {
    app(GatewayConfigRepository::class)->add(new GatewayProfile(name: 'test', url: 'https://10.70.0.1'));
    MockClient::global([ShowGatewayStatusRequest::class => MockResponse::make([
        'data' => ['doctor' => ['collected_at' => '2026-11-12T12:00:00Z', 'last_run_ms' => 650, 'hidden_nodes' => $hidden, 'issues' => []]],
        'meta' => ['request_id' => '0198e15c-bf97-7c23-8f1f-61b8fe67a844'],
    ])]);
    Artisan::call('gateway:status');
    $output = Artisan::output();
    expect($output)->toContain('last run 650 ms')->not->toContain('×');
    if ($hidden > 0) {
        expect(substr_count($output, $notice))->toBe(1);
    } else {
        expect($output)->not->toContain('issues you cannot see');
    }
})->with([[0, ''], [1, '1 more Node has issues you cannot see'], [2, '2 more Nodes have issues you cannot see']]);

it('renders one reconcile line with the same facts as JSON', function (?array $reconcile, ?string $line): void {
    app(GatewayConfigRepository::class)->add(new GatewayProfile(name: 'test', url: 'https://10.70.0.1'));
    MockClient::global([ShowGatewayStatusRequest::class => MockResponse::make([
        'data' => ['reconcile' => $reconcile],
        'meta' => ['request_id' => '0198e15c-bf97-7c23-8f1f-61b8fe67a844'],
    ])]);

    Artisan::call('gateway:status');
    $output = Artisan::output();
    if ($line === null) {
        expect($output)->not->toContain('Reconcile:');
    } else {
        expect($output)->toContain($line)->and(substr_count($output, 'Reconcile:'))->toBe(1);
    }
    Artisan::call('gateway:status', ['--json' => true]);
    expect(json_decode(Artisan::output(), true, flags: JSON_THROW_ON_ERROR)['reconcile'])->toBe($reconcile);
})->with([
    'not visible' => [null, null],
    'not run' => [['finished_at' => null, 'last_pass_ms' => null, 'unsettled_count' => 0], 'Reconcile: not run yet, unsettled 0'],
    'recorded' => [['finished_at' => '2026-11-12T12:00:00Z', 'last_pass_ms' => 6.125, 'unsettled_count' => 2], 'Reconcile: finished 2026-11-12T12:00:00Z, last pass 6.125 ms, unsettled 2'],
    'zero duration' => [['finished_at' => '2026-11-12T12:00:00Z', 'last_pass_ms' => 0, 'unsettled_count' => 0], 'Reconcile: finished 2026-11-12T12:00:00Z, last pass 0 ms, unsettled 0'],
]);

it('names forge origins only when one differs from its default, and keeps {} in JSON', function (mixed $overrides, ?string $line, string $json): void {
    app(GatewayConfigRepository::class)->add(new GatewayProfile(name: 'test', url: 'https://10.70.0.1'));
    MockClient::global([ShowGatewayStatusRequest::class => MockResponse::make([
        'data' => ['forge_overrides' => $overrides],
        'meta' => ['request_id' => '0198e15c-bf97-7c23-8f1f-61b8fe67a844'],
    ])]);

    Artisan::call('gateway:status');
    $output = Artisan::output();
    if ($line === null) {
        expect($output)->not->toContain('Forge origins:');
    } else {
        expect($output)->toContain($line);
    }
    Artisan::call('gateway:status', ['--json' => true]);
    expect(Artisan::output())->toContain('"forge_overrides":'.$json.',');
})->with([
    'not visible' => [null, null, 'null'],
    'all defaults' => [new stdClass, null, '{}'],
    'overridden' => [['ORBIT_GITHUB_API_URL' => 'http://127.0.0.1:18080'], 'Forge origins: ORBIT_GITHUB_API_URL=http://127.0.0.1:18080', '{"ORBIT_GITHUB_API_URL":"http://127.0.0.1:18080"}'],
]);
