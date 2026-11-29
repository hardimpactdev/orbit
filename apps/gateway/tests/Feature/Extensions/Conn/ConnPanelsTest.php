<?php

declare(strict_types=1);

use App\Domain\Extensions\ExtensionStore;
use App\Domain\Shared\LifecycleStatus;
use App\Models\Node;

const CONN_PANELS_PHONE = '10.44.0.77';

beforeEach(function (): void {
    $this->phone = Node::query()->create([
        'name' => 'phone',
        'status' => LifecycleStatus::Active,
        'platform' => 'ios',
        'public_ssh_host' => CONN_PANELS_PHONE,
        'wireguard_ip' => CONN_PANELS_PHONE,
    ]);
    $this->withServerVariables(['REMOTE_ADDR' => CONN_PANELS_PHONE]);
});

describe('GET /api/v1/conn/panels', function (): void {
    it('returns the built-in Orbit management panel with its navigate tool schema', function (): void {
        config([
            'orbit.web_url' => 'https://gateway.orbit/',
            'orbit.conn_panels' => [],
        ]);

        $response = $this->getJson('/api/v1/conn/panels');
        $requestId = $response->json('meta.request_id');

        expect($requestId)->toBeString()->not->toBeEmpty();

        $response
            ->assertOk()
            ->assertExactJson([
                'data' => [
                    'panels' => [
                        [
                            'id' => 'orbit',
                            'name' => 'Orbit',
                            'icon' => 'server',
                            'url' => 'https://gateway.orbit',
                            'needsProject' => false,
                            'tools' => [
                                [
                                    'name' => 'orbit_navigate',
                                    'description' => 'Navigate the Orbit management panel to a route path (e.g. /, /nodes, /projects, /tasks, /instances).',
                                    'inputSchema' => [
                                        'type' => 'object',
                                        'properties' => [
                                            'path' => [
                                                'type' => 'string',
                                                'description' => 'Target route path inside Orbit Web (must start with /)',
                                            ],
                                        ],
                                        'required' => ['path'],
                                    ],
                                ],
                            ],
                        ],
                    ],
                ],
                'meta' => [
                    'request_id' => $requestId,
                ],
            ]);
    });

    it('falls back to app.url when orbit.web_url is empty', function (): void {
        config([
            'orbit.web_url' => '',
            'app.url' => 'https://orbit.internal:8443/',
            'orbit.conn_panels' => [],
        ]);

        $this->getJson('/api/v1/conn/panels')
            ->assertOk()
            ->assertJsonPath('data.panels.0.url', 'https://orbit.internal:8443');
    });

    it('merges configured custom panels alongside the built-in Orbit panel', function (): void {
        config([
            'orbit.web_url' => 'https://gateway.orbit',
            'orbit.conn_panels' => [
                [
                    'id' => 'grafana',
                    'name' => 'Grafana',
                    'icon' => 'chart',
                    'url' => 'https://grafana.orbit/',
                    'needsProject' => true,
                    'tools' => [
                        [
                            'name' => 'grafana_open_dashboard',
                            'description' => 'Open a Grafana dashboard by UID.',
                            'inputSchema' => [
                                'type' => 'object',
                                'properties' => [
                                    'uid' => ['type' => 'string'],
                                ],
                                'required' => ['uid'],
                            ],
                        ],
                    ],
                ],
                ['id' => '', 'name' => 'Invalid', 'url' => 'https://invalid.orbit'],
            ],
        ]);

        $this->getJson('/api/v1/conn/panels')
            ->assertOk()
            ->assertJsonCount(2, 'data.panels')
            ->assertJsonPath('data.panels.0.id', 'orbit')
            ->assertJsonPath('data.panels.1', [
                'id' => 'grafana',
                'name' => 'Grafana',
                'icon' => 'chart',
                'url' => 'https://grafana.orbit',
                'needsProject' => true,
                'tools' => [
                    [
                        'name' => 'grafana_open_dashboard',
                        'description' => 'Open a Grafana dashboard by UID.',
                        'inputSchema' => [
                            'type' => 'object',
                            'properties' => [
                                'uid' => ['type' => 'string'],
                            ],
                            'required' => ['uid'],
                        ],
                    ],
                ],
            ]);
    });

    it('accepts custom panels configured as a JSON string', function (): void {
        config([
            'orbit.web_url' => 'https://gateway.orbit',
            'orbit.conn_panels' => json_encode([
                [
                    'id' => 'horizon',
                    'name' => 'Horizon',
                    'url' => 'https://horizon.orbit/',
                ],
            ], JSON_THROW_ON_ERROR),
        ]);

        $this->getJson('/api/v1/conn/panels')
            ->assertOk()
            ->assertJsonCount(2, 'data.panels')
            ->assertJsonPath('data.panels.1', [
                'id' => 'horizon',
                'name' => 'Horizon',
                'icon' => 'globe',
                'url' => 'https://horizon.orbit',
                'needsProject' => false,
                'tools' => [],
            ]);
    });

    it('refuses a caller that is not an active WireGuard peer', function (): void {
        $this->withServerVariables(['REMOTE_ADDR' => '203.0.113.9'])
            ->getJson('/api/v1/conn/panels')
            ->assertForbidden()
            ->assertJsonPath('error.code', 'peer.identity_unknown');
    });

    it('refuses requests when the conn extension is disabled', function (): void {
        app(ExtensionStore::class)->set('conn', false);

        $this->getJson('/api/v1/conn/panels')
            ->assertStatus(409)
            ->assertJsonPath('error.code', 'extension.disabled');
    });
});
