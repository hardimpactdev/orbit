<?php

declare(strict_types=1);

use App\Domain\Extensions\ExtensionStore;
use App\Http\Mcp\ToolManifest;
use App\Models\Node;
use App\Models\Project;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;
use Illuminate\Testing\TestResponse;
use Orbit\Extensions\Conn\Domain\ConnProfileEvents;
use Orbit\Extensions\Conn\Domain\ConnProfileSections;
use Orbit\Extensions\Conn\Models\ConnProfile;
use Orbit\Extensions\Conn\Models\ConnProfileBinding;
use Tests\Support\NatsTestClient;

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
    return ['schema' => 2, 'items' => $items];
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

        Project::query()->create(['name' => 'Radar', 'slug' => 'radar']);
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
                'driver' => 'orbit',
                'id' => 'orbit',
                'name' => 'Orbit',
                'url' => 'https://default.radar.test',
                'previewUrl' => 'https://feature.radar.test',
                'dev' => ['node' => 'desktop', 'path' => '/Users/dev/Radar Panel', 'url' => 'http://localhost:5173'],
                'orbitProject' => 'radar',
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
                'driver' => 'orbit',
                'orbitProject' => 'radar',
                'id' => 'metrics',
                'name' => 'Metrics',
                'url' => 'https://feature.radar.test',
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
            ['id' => 'orbit', 'driver' => 'builtin'],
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
            ['id' => 'orbit', 'driver' => 'builtin'],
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

    it('upserts an Orbit panel before the Project has an Instance', function (array $urls): void {
        $item = ['id' => 'radar', 'driver' => 'orbit', 'name' => 'Radar', 'orbitProject' => 'radar', ...$urls];
        $panels = "profiles/{$this->profile->name}/panels";
        panel_call($this->beast, 'PUT', $panels, ['item' => $item])->assertOk();
        panel_call($this->phone, 'GET', $panels)->assertOk()->assertJsonPath('data.items.0', $item);
    })->with([
        'loopback URL' => [['url' => 'http://127.0.0.1:5201']],
        'development service URL' => [['url' => 'http://radar_dev:5201/panel?mode=dev']],
        'preview only' => [['previewUrl' => 'https://preview.example.com']],
        'dev only' => [['dev' => ['node' => 'desktop', 'path' => '/Users/dev/Radar Panel', 'url' => 'http://[::1]:65535/panel']]],
        'dev and preview' => [[
            'dev' => ['node' => 'desktop', 'path' => '/Users/dev/Radar Panel', 'url' => 'http://localhost:80'],
            'previewUrl' => 'http://preview.example.com:8080/preview',
        ]],
    ]);

    it('rejects a non-URL in a panel upsert', function (): void {
        $item = ['id' => 'radar', 'driver' => 'orbit', 'name' => 'Radar', 'orbitProject' => 'radar', 'url' => 'not a URL'];
        panel_call($this->beast, 'PUT', "profiles/{$this->profile->name}/panels", ['item' => $item])
            ->assertUnprocessable()->assertJsonStructure(['error' => ['details' => ['item.url']]]);
    });

    it('refuses invalid panel fields without changing the section', function (array $item, string $field): void {
        panels_patch($this->desktop, 0, panels_value([$item]))->assertUnprocessable()
            ->assertJsonStructure(['error' => ['details' => ["sections.panels.value.items.0.{$field}"]]]);
        expect(panels_read($this->phone)['version'])->toBe(1);
    })->with(function (): array {
        $builtin = ['id' => 'a', 'driver' => 'builtin'];
        $orbit = ['id' => 'a', 'driver' => 'orbit', 'name' => 'Radar', 'orbitProject' => 'radar', 'url' => 'https://default.radar.test'];
        $dev = ['node' => 'desktop', 'path' => '/Users/dev/radar', 'url' => 'http://localhost:5173'];
        $cases = [
            'unknown driver' => [['id' => 'a', 'driver' => 'oribt'], 'driver'],
            'missing driver' => [['id' => 'a'], 'driver'],
            'blank driver' => [['id' => 'a', 'driver' => ''], 'driver'],
            'missing id' => [['driver' => 'builtin'], 'id'],
            'invalid id' => [[...$builtin, 'id' => 'A'], 'id'],
            'overlong id' => [[...$builtin, 'id' => str_repeat('a', 65)], 'id'],
            'missing orbit name' => [array_diff_key($orbit, ['name' => true]), 'name'],
            'missing project' => [array_diff_key($orbit, ['orbitProject' => true]), 'orbitProject'],
            'missing URL' => [array_diff_key($orbit, ['url' => true]), 'url'],
            'unknown project' => [[...$orbit, 'orbitProject' => 'absent'], 'orbitProject'],
            'dev null' => [[...$orbit, 'dev' => null], 'dev'],
            'dev list' => [[...$orbit, 'dev' => []], 'dev'],
            'unknown dev node' => [[...$orbit, 'dev' => [...$dev, 'node' => 'absent']], 'dev.node'],
            'dev node ID' => [[...$orbit, 'dev' => [...$dev, 'node' => 1]], 'dev.node'],
            'relative dev path' => [[...$orbit, 'dev' => [...$dev, 'path' => 'radar/app']], 'dev.path'],
            'dev path with NUL' => [[...$orbit, 'dev' => [...$dev, 'path' => "/tmp/\0"]], 'dev.path'],
            'dev URL without port' => [[...$orbit, 'dev' => [...$dev, 'url' => 'http://localhost/app']], 'dev.url'],
            'HTTPS dev URL' => [[...$orbit, 'dev' => [...$dev, 'url' => 'https://default.radar.test:5173']], 'dev.url'],
            'blank URL alongside dev' => [[...$orbit, 'url' => '', 'dev' => $dev], 'url'],
            'name type' => [[...$builtin, 'name' => 7], 'name'],
            'icon type' => [[...$builtin, 'icon' => false], 'icon'],
            'enabled type' => [[...$builtin, 'enabled' => 1], 'enabled'],
            'needsProject type' => [[...$orbit, 'needsProject' => '1'], 'needsProject'],
            'order type' => [[...$builtin, 'order' => '1'], 'order'],
            'settings list' => [[...$builtin, 'settings' => []], 'settings'],
            'duplicate tools' => [[...$orbit, 'tools' => [['name' => 'a'], ['name' => 'a']]], 'tools.0.name'],
            'tool missing name' => [[...$orbit, 'tools' => [['description' => 'hi']]], 'tools.0.name'],
            'unknown tool field' => [[...$orbit, 'tools' => [['name' => 'a', 'other' => 1]]], 'tools.0'],
            'blank tool schema' => [[...$orbit, 'tools' => [['name' => 'a', 'inputSchema' => '']]], 'tools.0.inputSchema'],
            'invalid tool name' => [[...$orbit, 'tools' => [['name' => 'a/b']]], 'tools.0.name'],
            'overlong tool description' => [[...$orbit, 'tools' => [['name' => 'a', 'description' => str_repeat('x', 501)]]], 'tools.0.description'],
            'tool schema type' => [[...$orbit, 'tools' => [['name' => 'a', 'inputSchema' => false]]], 'tools.0.inputSchema'],
            'tool overflow' => [[...$orbit, 'tools' => array_fill(0, 33, ['name' => 'x'])], 'tools'],
            'tools object' => [[...$orbit, 'tools' => (object) []], 'tools'],
        ];
        foreach (array_keys($dev) as $field) {
            $cases["missing dev.{$field}"] = [[...$orbit, 'dev' => array_diff_key($dev, [$field => true])], "dev.{$field}"];
        }
        foreach (['http://default.radar.test:5173', 'http://127.0.0.2:5173', 'http://[::2]:5173', 'http://localhost.example:5173', 'http://user:pass@localhost:5173', 'http://localhost:5173@other.test', 'http://localhost:0', 'http://localhost:65536', 'http://localhost:1.5', 'http://localhost:'] as $invalidUrl) {
            $cases["dev.url {$invalidUrl}"] = [[...$orbit, 'dev' => [...$dev, 'url' => $invalidUrl]], 'dev.url'];
        }
        foreach (['url', 'previewUrl', 'orbitProject', 'tools', 'dev'] as $field) {
            $cases["builtin {$field}"] = [[...$builtin, $field => null], $field];
        }
        foreach (['url', 'previewUrl'] as $field) {
            foreach (['not a URL', '/relative', '//host/path', 'ftp://host', 'https://', "http://host/path\0", 'https://user@default.radar.test', 'http://localhost:65536'] as $url) {
                $cases["{$field} {$url}"] = [[...$orbit, $field => $url], $field];
            }
        }

        return $cases;
    });

    it('checks schema, JSON list shape, distinct ids, item count and section size', function (): void {
        $item = ['id' => 'same', 'driver' => 'builtin'];
        foreach ([['schema' => 1, 'items' => []], panels_value([$item, $item]), panels_value([['id' => 'big', 'driver' => 'builtin', 'extension' => str_repeat('x', 131072)]])] as $invalid) {
            panels_patch($this->desktop, 0, $invalid)->assertUnprocessable();
        }
        panels_patch_raw($this->desktop, '{"sections":{"panels":{"version":0,"value":{"schema":2,"items":{}}}}}')->assertUnprocessable();
        panels_patch_raw($this->desktop, '{"sections":{"panels":{"version":0,"value":""}}}')->assertUnprocessable();

        $items = array_map(fn (int $id): array => ['id' => (string) $id, 'driver' => 'builtin'], range(1, 64));
        panels_patch($this->desktop, 0, panels_value($items))->assertOk()->assertJsonCount(64, 'data.settings.panels.items');
        panels_patch($this->desktop, 1, panels_value([...$items, $item]))->assertUnprocessable();
    });

    it('round-trips extension fields across patch, settings replace and a fresh list', function (): void {
        $items = [
            ['id' => str_repeat('-', 64), 'driver' => 'builtin', 'settings' => (object) [], 'enabled' => true, 'order' => 0, 'needsProject' => false, 'icon' => 'star', 'extension' => ['empty' => '', 'object' => (object) [], 'list' => []]],
            ['id' => 'tasks', 'driver' => 'builtin', 'extra' => (object) ['0' => '  ']],
        ];
        panels_patch($this->desktop, 0, panels_value($items))->assertOk();
        panel_call($this->phone, 'PUT', "profiles/{$this->profile->name}/settings", ['version' => 2, 'settings' => ['workspaces' => []]])->assertOk();
        $response = panel_call($this->phone, 'GET', "profiles/{$this->profile->name}/panels")->assertOk();
        expect(json_decode($response->getContent())->data->items)->toEqual(json_decode(json_encode($items)));
        expect($response->json('data.version'))->toBe(1);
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
            [$builtin, $orbit] = $value['properties']['items']['items']['oneOf'];
            expect($null)->toBe(['type' => 'null'], $source)
                ->and($builtin['properties']['dev'])->toBeFalse()
                ->and($orbit['properties']['dev']['required'])->toBe(['node', 'path', 'url'])
                ->and($orbit['required'])->toBe(['name', 'orbitProject'])
                ->and($orbit['anyOf'])->toBe([['required' => ['url']], ['required' => ['previewUrl']], ['required' => ['dev']]])
                ->and($orbit['properties']['previewUrl'])->toBe($orbit['properties']['url'])
                ->and('http://127.0.0.1:5201')->toMatch('~'.$orbit['properties']['url']['pattern'].'~')
                ->and($value['required'])->toBe(['schema', 'items'], $source)
                ->and($value['properties']['items']['maxItems'])->toBe(ConnProfileSections::MaxPanels, $source)
                ->and($value['properties']['schema']['const'])->toBe(2)
                ->and($value['properties']['items']['items']['required'])->toBe(['id', 'driver'])
                ->and($value['properties']['items']['items']['properties']['driver']['enum'])->toBe(['builtin', 'orbit'], $source);
        }
    });
});
