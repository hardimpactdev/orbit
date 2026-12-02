<?php

declare(strict_types=1);

use Tests\Support\NatsTestClient;
use App\Domain\Extensions\ExtensionStore;
use App\Http\Mcp\ToolManifest;
use App\Models\Node;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;
use Illuminate\Support\Facades\Event;
use Illuminate\Testing\TestResponse;
use Orbit\Extensions\Conn\Domain\ConnProfileEvents;
use Orbit\Extensions\Conn\Domain\ConnProfileSections;
use Orbit\Extensions\Conn\Models\ConnProfile;
use Orbit\Extensions\Conn\Models\ConnProfileBinding;

uses(LazilyRefreshDatabase::class);

function panel_test_node(string $name, string $ip): Node
{
    return Node::withoutEvents(fn (): Node => Node::query()->create([
        'name' => $name,
        'status' => 'active',
        'platform' => 'linux',
        'public_ssh_host' => $ip,
        'wireguard_ip' => $ip,
        'user' => 'orbit',
    ]));
}

/** @param array<string, mixed> $body */
function panel_call(Node $caller, string $method, string $path, array $body = []): TestResponse
{
    return test()->withServerVariables(['REMOTE_ADDR' => $caller->wireguard_ip])->json($method, '/api/v1/conn/'.$path, $body);
}

/**
 * @param  list<array<string, mixed>>  $items
 * @return array{schema: int, items: list<array<string, mixed>>}
 */
function panels_value(array $items): array
{
    return ['schema' => 1, 'items' => $items];
}

/** @param array<string, array{version: int, value: mixed}> $sections */
function panels_patch_sections(Node $caller, array $sections, ?ConnProfile $profile = null): TestResponse
{
    return panel_call($caller, 'PATCH', 'profiles/'.($profile ?? test()->profile)->id.'/settings', ['sections' => $sections]);
}

function panels_patch(Node $caller, int $version, mixed $value, ?ConnProfile $profile = null): TestResponse
{
    return panels_patch_sections($caller, [ConnProfileSections::Panels => ['version' => $version, 'value' => $value]], $profile);
}

function panels_patch_raw(Node $caller, string $body): TestResponse
{
    return test()->withServerVariables(['REMOTE_ADDR' => $caller->wireguard_ip])->call(
        'PATCH',
        '/api/v1/conn/profiles/'.test()->profile->id.'/settings',
        server: ['CONTENT_TYPE' => 'application/json', 'HTTP_ACCEPT' => 'application/json'],
        content: $body,
    );
}

/** @return array<string, mixed> */
function panels_read(Node $caller, ?ConnProfile $profile = null): array
{
    return panel_call($caller, 'GET', 'profiles/'.($profile ?? test()->profile)->id.'/settings')->assertOk()->json('data');
}

describe('ConnProfile panels section', function (): void {
    beforeEach(function (): void {
        app(ExtensionStore::class)->set('conn', true);
        $this->beast = panel_test_node('beast', '10.44.0.7');
        $this->phone = panel_test_node('phone', '10.44.0.77');
        $this->desktop = panel_test_node('desktop', '10.44.0.78');
        $this->beast->accessibleNodes()->attach($this->beast->id);
        $this->phone->accessibleNodes()->attach($this->beast->id);
        $this->desktop->accessibleNodes()->attach($this->beast->id);

        $this->profile = ConnProfile::query()->create([
            'name' => 'conn-panels-test',
            'settings' => ['workspaces' => []],
            'settings_version' => 1,
        ]);
        ConnProfileBinding::query()->create(['node_id' => $this->phone->id, 'conn_profile_id' => $this->profile->id]);
        ConnProfileBinding::query()->create(['node_id' => $this->desktop->id, 'conn_profile_id' => $this->profile->id]);
    });

    it('lets an agent on another node patch panels and syncs them to desktop and phone with realtime events', function (): void {
        // Issue profile event channels for both desktop and phone via GET /me.
        $desktopChannel = panel_call($this->desktop, 'GET', 'me')->assertOk()->json('data.profile_channel');
        $phoneChannel = panel_call($this->phone, 'GET', 'me')->assertOk()->json('data.profile_channel');
        expect($desktopChannel)->toStartWith(ConnProfileEvents::ChannelPrefix)
            ->and($phoneChannel)->toStartWith(ConnProfileEvents::ChannelPrefix);

        $client = NatsTestClient::install();

        $panels = panels_value([
            [
                'id' => 'orbit',
                'name' => 'Orbit',
                'url' => 'https://orbit-panel.orbit',
                'previewUrl' => 'https://feat-metrics.orbit-panel.test',
                'orbitProject' => 'orbit-panel',
                'icon' => 'orbit',
                'needsProject' => false,
                'platforms' => ['desktop', 'mobile'],
                'capabilities' => ['orbit.gateway'],
                'tools' => [
                    [
                        'name' => 'orbit_navigate',
                        'description' => 'Switch Orbit panel view.',
                        'inputSchema' => [
                            'type' => 'object',
                            'properties' => ['tab' => ['type' => 'string']],
                        ],
                    ],
                ],
            ],
            [
                'id' => 'metrics',
                'name' => 'Metrics',
                'url' => 'https://metrics.orbit',
                'icon' => 'activity',
                'platforms' => ['desktop', 'mobile'],
                'tools' => [
                    [
                        'name' => 'orbit_navigate',
                        'description' => 'Same tool name in a separate panel is allowed.',
                    ],
                ],
            ],
        ]);

        // An agent on `beast` (not even bound to the profile) patches the profile's `panels` section.
        panels_patch($this->beast, 0, $panels)->assertOk()
            ->assertJsonPath('data.version', 2)
            ->assertJsonPath('data.settings.panels', $panels)
            ->assertJsonPath('data.sections.panels.version', 1)
            ->assertJsonPath('data.sections.panels.updated_by', 'beast');

        // Both desktop and phone read the exact same synced panels.
        expect(panels_read($this->desktop)['settings']['panels'])->toBe($panels)
            ->and(panels_read($this->phone)['settings']['panels'])->toBe($panels)
            ->and(panels_read($this->phone)['sections']['panels']['updated_by'])->toBe('beast');

        // Both desktop and phone bindings received `conn.profile.updated` over NATS PROFILE_NOTICES with version 2.
        $desktopKey = substr((string) $desktopChannel, strlen(ConnProfileEvents::ChannelPrefix));
        $phoneKey = substr((string) $phoneChannel, strlen(ConnProfileEvents::ChannelPrefix));
        $desktopSubject = "orbit.conn.profile.{$desktopKey}.updated";
        $phoneSubject = "orbit.conn.profile.{$phoneKey}.updated";
        expect(array_keys($client->requests))->toContain($desktopSubject, $phoneSubject)
            ->and(json_decode((string) $client->requests[$desktopSubject], true, flags: JSON_THROW_ON_ERROR))
            ->toBe(['profile_id' => $this->profile->id, 'version' => 2])
            ->and(json_decode((string) $client->requests[$phoneSubject], true, flags: JSON_THROW_ON_ERROR))
            ->toBe(['profile_id' => $this->profile->id, 'version' => 2]);
    });

    it('versions panels independently from appearance, refuses stale versions, and removes on null', function (): void {
        $appearance = [
            'schema' => 1,
            'mode' => 'dark',
            'contrast' => 100,
        ];
        panels_patch_sections($this->phone, [
            ConnProfileSections::Appearance => ['version' => 0, 'value' => $appearance],
        ])->assertOk();

        $v1 = panels_value([
            ['id' => 'orbit', 'name' => 'Orbit', 'url' => 'https://orbit-panel.orbit'],
        ]);
        panels_patch($this->desktop, 0, $v1)->assertOk()
            ->assertJsonPath('data.sections.panels.version', 1)
            ->assertJsonPath('data.sections.appearance.version', 1);

        // Stale panels version 0 conflicts with 409 and leaves panels untouched.
        panels_patch($this->phone, 0, panels_value([]))->assertStatus(409)
            ->assertJsonPath('error.code', 'conn.settings_version_conflict')
            ->assertJsonPath('error.details.sections', ['panels' => 1]);

        // Sending null removes the panels section while keeping appearance intact.
        panels_patch($this->desktop, 1, null)->assertOk()
            ->assertJsonPath('data.sections.panels.version', 2);

        $read = panels_read($this->phone);
        expect($read['settings'])->not->toHaveKey('panels')
            ->and($read['settings']['appearance'])->toBe($appearance);
    });

    it('refuses panels in PUT replace while preserving existing panels', function (): void {
        $panels = panels_value([
            ['id' => 'orbit', 'name' => 'Orbit', 'url' => 'http://127.0.0.1:5183'],
        ]);
        panels_patch($this->desktop, 0, $panels)->assertOk();

        // PUT with panels returns 422.
        panel_call($this->desktop, 'PUT', 'profiles/'.$this->profile->id.'/settings', [
            'version' => 2,
            'settings' => [
                'workspaces' => [],
                'panels' => panels_value([]),
            ],
        ])->assertStatus(422);

        // PUT updating workspaces preserves existing panels and section version.
        panel_call($this->desktop, 'PUT', 'profiles/'.$this->profile->id.'/settings', [
            'version' => 2,
            'settings' => [
                'workspaces' => [],
            ],
        ])->assertOk();

        $read = panels_read($this->phone);
        expect($read['settings']['panels'])->toBe($panels)
            ->and($read['sections']['panels']['version'])->toBe(1);
    });

    it('rejects invalid panel definitions, URLs, empty strings, object items, and oversized payloads', function (): void {
        // Invalid URLs
        foreach ([
            'javascript:alert(1)',
            'file:///etc/passwd',
            'data:text/html,hi',
            'http://example.com',
            'https://user:pass@orbit-panel.orbit',
            'https://orbit panel.orbit',
        ] as $badUrl) {
            panels_patch($this->desktop, 0, panels_value([
                ['id' => 'bad', 'name' => 'Bad', 'url' => $badUrl],
            ]))->assertStatus(422)
                ->assertJsonStructure(['error' => ['details' => ['sections.panels.value.items.0.url']]]);

            panels_patch($this->desktop, 0, panels_value([
                ['id' => 'bad', 'name' => 'Bad', 'url' => 'https://orbit-panel.orbit', 'previewUrl' => $badUrl],
            ]))->assertStatus(422)
                ->assertJsonStructure(['error' => ['details' => ['sections.panels.value.items.0.previewUrl']]]);
        }

        // Invalid orbitProject slugs
        foreach (['OrbitPanel', '-leading', 'has space', 'a/b'] as $badSlug) {
            panels_patch($this->desktop, 0, panels_value([
                ['id' => 'orbit', 'name' => 'Orbit', 'url' => 'https://orbit-panel.orbit', 'orbitProject' => $badSlug],
            ]))->assertStatus(422)
                ->assertJsonStructure(['error' => ['details' => ['sections.panels.value.items.0.orbitProject']]]);
        }

        // Duplicate panel ids
        panels_patch($this->desktop, 0, panels_value([
            ['id' => 'orbit', 'name' => 'Orbit 1', 'url' => 'https://a.orbit'],
            ['id' => 'orbit', 'name' => 'Orbit 2', 'url' => 'https://b.orbit'],
        ]))->assertStatus(422);

        // Duplicate platform inside one panel
        panels_patch($this->desktop, 0, panels_value([
            ['id' => 'orbit', 'name' => 'Orbit', 'url' => 'https://a.orbit', 'platforms' => ['desktop', 'desktop']],
        ]))->assertStatus(422);

        // Unsupported or duplicate capabilities inside one panel
        panels_patch($this->desktop, 0, panels_value([
            ['id' => 'orbit', 'name' => 'Orbit', 'url' => 'https://a.orbit', 'capabilities' => ['api.send']],
        ]))->assertStatus(422);
        panels_patch($this->desktop, 0, panels_value([
            ['id' => 'orbit', 'name' => 'Orbit', 'url' => 'https://a.orbit', 'capabilities' => ['orbit.gateway', 'orbit.gateway']],
        ]))->assertStatus(422);

        // Duplicate tool name inside one panel
        panels_patch($this->desktop, 0, panels_value([
            [
                'id' => 'orbit',
                'name' => 'Orbit',
                'url' => 'https://a.orbit',
                'tools' => [['name' => 'refresh'], ['name' => 'refresh']],
            ],
        ]))->assertStatus(422);

        // Empty string and object `items: {}` refused
        panels_patch_raw($this->desktop, '{"sections":{"panels":{"version":0,"value":""}}}')->assertStatus(422);
        panels_patch_raw($this->desktop, '{"sections":{"panels":{"version":0,"value":{"schema":1,"items":{}}}}}')->assertStatus(422);

        // Over 32 panels refused
        $tooMany = array_map(
            static fn (int $i): array => ['id' => "panel-{$i}", 'name' => "Panel {$i}", 'url' => "https://panel-{$i}.orbit"],
            range(1, ConnProfileSections::MaxPanels + 1),
        );
        panels_patch($this->desktop, 0, panels_value($tooMany))->assertStatus(422);

        // Over 128 KB refused
        $hugeTools = array_map(
            static fn (int $i): array => ['name' => "tool_{$i}", 'description' => str_repeat('a', 500)],
            range(1, 32),
        );
        $hugeItems = array_map(
            static fn (int $i): array => [
                'id' => "big-{$i}",
                'name' => "Big {$i}",
                'url' => "https://big-{$i}.orbit",
                'tools' => $hugeTools,
            ],
            range(1, 10),
        );
        expect(ConnProfileSections::encodedSize(panels_value($hugeItems)))->toBeGreaterThan(ConnProfileSections::MaxPanelsBytes);
        panels_patch($this->desktop, 0, panels_value($hugeItems))->assertStatus(422)
            ->assertJsonPath('error.details', ['sections.panels.value' => ['The section is larger than 128 KB.']]);
    });

    it('lets an agent switch previewUrl to a feature instance and reset it to null while preserving url and orbitProject', function (): void {
        $initial = panels_value([
            [
                'id' => 'orbit',
                'name' => 'Orbit',
                'url' => 'https://orbit-panel.orbit',
                'orbitProject' => 'orbit-panel',
            ],
        ]);
        panels_patch($this->desktop, 0, $initial)->assertOk();

        $switched = panels_value([
            [
                'id' => 'orbit',
                'name' => 'Orbit',
                'url' => 'https://orbit-panel.orbit',
                'previewUrl' => 'https://feat-metrics.orbit-panel.test',
                'orbitProject' => 'orbit-panel',
            ],
        ]);
        panels_patch($this->beast, 1, $switched)->assertOk()
            ->assertJsonPath('data.settings.panels.items.0.url', 'https://orbit-panel.orbit')
            ->assertJsonPath('data.settings.panels.items.0.previewUrl', 'https://feat-metrics.orbit-panel.test')
            ->assertJsonPath('data.settings.panels.items.0.orbitProject', 'orbit-panel');

        $reset = panels_value([
            [
                'id' => 'orbit',
                'name' => 'Orbit',
                'url' => 'https://orbit-panel.orbit',
                'previewUrl' => null,
                'orbitProject' => 'orbit-panel',
            ],
        ]);
        panels_patch($this->beast, 2, $reset)->assertOk()
            ->assertJsonPath('data.settings.panels.items.0.url', 'https://orbit-panel.orbit')
            ->assertJsonPath('data.settings.panels.items.0.previewUrl', null)
            ->assertJsonPath('data.settings.panels.items.0.orbitProject', 'orbit-panel');
    });

    it('publishes panels in the OpenAPI schema and conn-profile-settings-patch MCP tool', function (): void {
        $spec = json_decode((string) file_get_contents(base_path('../../docs/openapi.json')), true, flags: JSON_THROW_ON_ERROR);
        $tool = collect(ToolManifest::default()->definitions())->firstWhere('name', 'conn-profile-settings-patch');
        expect($tool)->not->toBeNull();

        foreach ([
            'OpenAPI' => $spec['paths']['/api/v1/conn/profiles/{profile}/settings']['patch']['requestBody']['content']['application/json']['schema']['properties']['sections'],
            'MCP tool' => json_decode((string) json_encode($tool->inputSchema['properties']['sections']), true),
        ] as $source => $sections) {
            expect(array_keys($sections['properties']))->toContain(ConnProfileSections::Panels);
            [$value, $null] = $sections['properties'][ConnProfileSections::Panels]['properties']['value']['oneOf'];
            expect($null)->toBe(['type' => 'null'], $source)
                ->and($value['required'])->toBe(['schema', 'items'], $source)
                ->and($value['properties']['items']['maxItems'])->toBe(ConnProfileSections::MaxPanels, $source)
                ->and(array_keys($value['properties']['items']['items']['properties']))->toContain('previewUrl', 'orbitProject');
        }
    });
});
