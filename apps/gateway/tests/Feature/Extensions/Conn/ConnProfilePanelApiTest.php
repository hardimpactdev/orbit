<?php

declare(strict_types=1);

use App\Domain\Engine\NatsProfileAuthenticator;
use App\Domain\Extensions\ExtensionStore;
use App\Domain\Nodes\RoleName;
use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\Engine\EngineBus;
use App\Infrastructure\Engine\NatsCredentials;
use App\Models\Activity;
use App\Models\Node;
use App\Models\NodeRole;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;
use Illuminate\Support\Carbon;
use Illuminate\Support\Facades\Log;
use Illuminate\Testing\TestResponse;
use Orbit\Extensions\Conn\Domain\ConnProfileEvents;
use Orbit\Extensions\Conn\Domain\ConnProfileSections;
use Orbit\Extensions\Conn\Models\ConnProfile;
use Orbit\Extensions\Conn\Models\ConnProfileBinding;
use Tests\Support\NatsTestClient;

uses(LazilyRefreshDatabase::class);

function panel_api_node(string $name, string $ip): Node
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
function panel_api_call(Node $caller, string $method, string $path, array $body = []): TestResponse
{
    return test()->withServerVariables(['REMOTE_ADDR' => $caller->wireguard_ip])->json($method, '/api/v1/conn/'.$path, $body);
}

describe('ConnProfile atomic panel API and NATS profile auth', function (): void {
    beforeEach(function (): void {
        app(ExtensionStore::class)->set('conn', true);
        $this->beast = panel_api_node('beast', '10.44.0.7');
        $this->desktop = panel_api_node('desktop', '10.44.0.78');
        $this->beast->accessibleNodes()->attach($this->beast->id);
        $this->desktop->accessibleNodes()->attach($this->beast->id);

        $this->profile = ConnProfile::query()->create([
            'name' => 'atomic-panels-test',
            'settings' => ['workspaces' => []],
            'settings_version' => 1,
        ]);
        ConnProfileBinding::query()->create([
            'node_id' => $this->desktop->id,
            'conn_profile_id' => $this->profile->id,
        ]);
    });

    it('atomically upserts, updates in place, and deletes panels while publishing profile events and redacting activity', function (): void {
        // Issue profile event key for desktop.
        panel_api_call($this->desktop, 'GET', 'me')->assertOk();
        $client = NatsTestClient::install();
        $binding = ConnProfileBinding::query()->where('node_id', $this->desktop->id)->firstOrFail();
        $subject = "orbit.conn.profile.{$binding->event_key}.updated";
        $assertNotice = function (int $version) use ($client, $subject): void {
            expect(json_decode((string) $client->requests[$subject], true, flags: JSON_THROW_ON_ERROR))
                ->toBe(['profile_id' => $this->profile->id, 'version' => $version]);
        };

        $base = "profiles/{$this->profile->name}";
        panel_api_call($this->beast, 'GET', "{$base}/panels")->assertOk()->assertExactJsonStructure(['data' => ['items', 'version'], 'meta' => ['request_id']])
            ->assertJsonPath('data.items', [])->assertJsonPath('data.version', null);
        $items = [
            ['id' => 'orbit', 'driver' => 'builtin', 'name' => 'Orbit', 'settings' => (object) []],
            ['id' => 'logs', 'driver' => 'builtin', 'extra' => (object) [], 'empty' => ''],
        ];
        foreach ($items as $index => $item) {
            panel_api_call($this->beast, 'PUT', "{$base}/panels", ['item' => $item])->assertOk()
                ->assertJsonPath('data.settings.panels.schema', 2);
            $assertNotice($index + 2);
        }
        $items[0] = ['id' => 'orbit', 'driver' => 'builtin', 'enabled' => false];
        $updated = panel_api_call($this->beast, 'PUT', "{$base}/panels", ['item' => $items[0]])->assertOk()
            ->assertJsonPath('data.version', 4);
        expect(json_decode($updated->getContent())->data->settings->panels->items)->toEqual(json_decode(json_encode($items)));
        $assertNotice(4);

        panel_api_call($this->beast, 'DELETE', "{$base}/panels/orbit")->assertOk()->assertJsonPath('data.sections.panels.version', 4);
        $assertNotice(5);
        panel_api_call($this->beast, 'GET', "{$base}/panels")->assertOk()->assertJsonCount(1, 'data.items')
            ->assertJsonPath('data.version', 4)->assertJsonPath('data.items.0.id', 'logs');
        panel_api_call($this->beast, 'DELETE', "{$base}/panels/missing")->assertNotFound()->assertJsonPath('error.code', 'conn.panel_not_found');

        $upsertActivity = Activity::query()->where('command', 'conn:profile:panel:upsert')->latest('id')->firstOrFail();
        $deleteActivity = Activity::query()->where('command', 'conn:profile:panel:delete')->latest('id')->firstOrFail();
        expect($upsertActivity->properties['input'])->toBe(['panel_id' => 'orbit', 'action' => 'upsert'])
            ->and($deleteActivity->properties['input'])->toBe(['panel_id' => 'missing', 'action' => 'delete']);
    });

    it('rejects an upsert with an unknown driver', function (): void {
        panel_api_call($this->beast, 'PUT', "profiles/{$this->profile->name}/panels", ['item' => ['id' => 'radar', 'driver' => 'oribt']])
            ->assertUnprocessable()
            ->assertJsonPath('error.code', 'validation.failed')
            ->assertJsonStructure(['error' => ['details' => ['item.driver']]]);
    });

    it('reads stored driverless descriptors as Orbit panels and enforces the cap on insert only', function (): void {
        $base = "profiles/{$this->profile->id}";
        $old = ['id' => 'original', 'name' => 'Original', 'url' => 'https://old.test', 'extension' => (object) []];
        $this->profile->update(['settings' => ['panels' => ['schema' => 1, 'items' => [$old]]]]);
        panel_api_call($this->beast, 'GET', "{$base}/settings")->assertOk()->assertJsonPath('data.settings.panels.schema', 2);
        $read = panel_api_call($this->beast, 'GET', "{$base}/panels")->assertOk();
        expect(json_decode($read->getContent())->data->items[0])->toEqual((object) ($old + ['driver' => 'orbit']));

        $items = array_map(fn (int $id): array => ['id' => "panel-{$id}", 'driver' => 'builtin'], range(1, 64));
        $this->profile->update(['settings' => ['panels' => ['schema' => 2, 'items' => $items]]]);
        panel_api_call($this->beast, 'PUT', "{$base}/panels", ['item' => ['id' => 'overflow', 'driver' => 'builtin']])->assertUnprocessable();
        panel_api_call($this->beast, 'PUT', "{$base}/panels", ['item' => [...$items[0], 'name' => 'Updated']])->assertOk()
            ->assertJsonPath('data.settings.panels.items.0.name', 'Updated');
    });

    it('looks up names with path characters and gives numeric IDs precedence', function (): void {
        $other = ConnProfile::query()->create(['name' => (string) $this->profile->id, 'settings' => ['workspaces' => []], 'settings_version' => 1]);
        panel_api_call($this->beast, 'GET', 'profiles/'.$this->profile->id.'/settings')->assertOk()->assertJsonPath('data.profile_id', $this->profile->id);
        $other->update(['name' => 'Nick / Desktop']);
        panel_api_call($this->beast, 'GET', 'profiles/'.rawurlencode($other->name).'/settings')->assertOk()->assertJsonPath('data.profile_id', $other->id);
        panel_api_call($this->beast, 'GET', 'profiles/missing/panels')->assertNotFound();
    });

    it('preserves panel item JSON through the generated MCP tools', function (): void {
        $rpc = fn (string $tool, array $args) => $this->withServerVariables(['REMOTE_ADDR' => $this->beast->wireguard_ip])->postJson('/mcp', [
            'jsonrpc' => '2.0', 'id' => 1, 'method' => 'tools/call', 'params' => ['name' => $tool, 'arguments' => $args],
        ])->assertOk()->json('result.content.0.text');
        $item = (object) ['id' => 'tasks', 'driver' => 'builtin', 'field' => (object) ['0' => (object) []], 'empty' => '', 'profile' => 'local'];
        $profile = ['profile' => $this->profile->name];
        $saved = json_decode($rpc('conn-profile-panel-upsert', $profile + ['item' => $item]));
        expect($saved->data->settings->panels->items)->toEqual([$item]);
        $list = json_decode($rpc('conn-profile-panel-list', $profile));
        expect($list->data->items)->toEqual([$item])->and($list->data->version)->toBe(1);

        $changed = json_decode($rpc('conn-profile-settings-patch', $profile + ['sections' => ['panels' => ['version' => 1, 'value' => ['schema' => 2, 'items' => [$item]]]]]));
        expect($changed->data->settings->panels->items)->toEqual([$item]);
        $removed = json_decode($rpc('conn-profile-panel-delete', $profile + ['panel_id' => 'tasks']));
        expect($removed->data->settings->panels->items)->toBe([]);
    });

    it('authorizes NATS profile event keys with remaining lifetime and refuses expired or wrong keys', function (): void {
        Carbon::setTestNow(Carbon::parse('2026-12-02 12:00:00'));

        panel_api_call($this->desktop, 'GET', 'me')->assertOk();
        $binding = ConnProfileBinding::query()->where('node_id', $this->desktop->id)->firstOrFail();
        $key = (string) $binding->event_key;

        $auth = app(NatsProfileAuthenticator::class);
        expect($auth->authorizeProfileNats($this->desktop, $key))->toBe(ConnProfileEvents::LifetimeMinutes * 60);

        Carbon::setTestNow(Carbon::parse('2026-12-02 12:05:00'));
        expect($auth->authorizeProfileNats($this->desktop, $key))->toBe((ConnProfileEvents::LifetimeMinutes - 5) * 60);

        // Wrong key refused
        expect(fn () => $auth->authorizeProfileNats($this->desktop, str_repeat('00', 16)))
            ->toThrow(ResourceOperationException::class);

        // Expired key refused
        Carbon::setTestNow(Carbon::parse('2026-12-02 12:15:00'));
        expect(fn () => $auth->authorizeProfileNats($this->desktop, $key))
            ->toThrow(ResourceOperationException::class);

        Carbon::setTestNow();
    });

    it('returns nats_url in GET /api/v1/conn/realtime without Reverb fields', function (): void {
        // Without NATS ws configured, nats_url is null and no Reverb fields are returned.
        config(['orbit.engine.nats.seed' => '', 'orbit.engine.nats.ws_cert' => '', 'orbit.engine.nats.ws_key' => '']);
        $without = panel_api_call($this->desktop, 'GET', 'realtime')->assertOk()->json('data');
        expect($without)->toBe(['nats_url' => null]);

        // With NATS ws configured and a Gateway node, nats_url is present.
        $gateway = panel_api_node('gateway', '10.44.0.1');
        NodeRole::query()->create(['node_id' => $gateway->id, 'role' => RoleName::Gateway->value]);
        config([
            'orbit.engine.nats.seed' => NatsCredentials::newSeed(),
            'orbit.engine.nats.ws_port' => 4223,
            'orbit.engine.nats.ws_cert' => '/etc/nats/cert.pem',
            'orbit.engine.nats.ws_key' => '/etc/nats/key.pem',
        ]);

        $with = panel_api_call($this->desktop, 'GET', 'realtime')->assertOk()->json('data');
        expect($with)->toBe(['nats_url' => 'wss://10.44.0.1:4223']);
    });

    it('isolates realtime publish cooldown per stream and redacts live profile event key from warning logs', function (): void {
        config(['orbit.engine.nats.seed' => NatsCredentials::newSeed()]);
        $eventKey = str_repeat('ef', 16);
        $calls = 0;
        $healthy = new NatsTestClient;

        $bus = new EngineBus(static function () use (&$calls, $healthy) {
            $calls++;
            if ($calls === 1) {
                $failing = new NatsTestClient;
                $failing->unreachable = true;

                return $failing;
            }

            return $healthy;
        });

        Log::spy();

        expect($bus->publishProfileUpdated($eventKey, 1, 2))->toBeFalse()
            ->and($bus->publishTargetRevocation('env-1', 1, 2, [10]))->toBeTrue()
            ->and($healthy->requests)->toHaveCount(1);

        Log::shouldHaveReceived('warning')
            ->once()
            ->withArgs(static fn (string $message, array $context): bool => $message === 'engine.realtime_publish_failed'
                && ($context['stream'] ?? null) === 'PROFILE_NOTICES'
                && ! array_key_exists('subject', $context)
                && ! str_contains(json_encode($context, JSON_THROW_ON_ERROR), $eventKey));
    });

    it('treats numeric-looking panel ids 1 and 01 as distinct across PUT and PATCH', function (): void {
        foreach (['1', '01'] as $id) {
            panel_api_call($this->beast, 'PUT', "profiles/{$this->profile->id}/panels", ['item' => ['id' => $id, 'driver' => 'builtin']])->assertOk();
        }

        $settings = panel_api_call($this->beast, 'GET', "profiles/{$this->profile->id}/settings")->assertOk()->json('data');
        $panelsVersion = (int) $settings['sections']['panels']['version'];

        panel_api_call($this->beast, 'PATCH', "profiles/{$this->profile->id}/settings", [
            'sections' => [
                ConnProfileSections::Panels => [
                    'version' => $panelsVersion,
                    'value' => $settings['settings']['panels'],
                ],
            ],
        ])->assertOk();
    });

    it('records only validated route panel_id in Activity and ignores query or body id', function (): void {
        panel_api_call($this->beast, 'PUT', "profiles/{$this->profile->id}/panels", ['item' => ['id' => 'logs', 'driver' => 'builtin']])->assertOk();

        panel_api_call($this->beast, 'DELETE', "profiles/{$this->profile->id}/panels/logs?id=dashboard")->assertOk();
        $deleteActivity = Activity::query()->where('command', 'conn:profile:panel:delete')->latest('id')->firstOrFail();
        expect($deleteActivity->properties['input'])->toBe(['panel_id' => 'logs', 'action' => 'delete']);

        panel_api_call($this->beast, 'PUT', "profiles/{$this->profile->id}/panels", ['item' => ['id' => 'INVALID_ID', 'driver' => 'builtin']])->assertUnprocessable();
        $failedActivity = Activity::query()->where('command', 'conn:profile:panel:upsert')->latest('id')->firstOrFail();
        expect($failedActivity->properties['input'])->toBe(['action' => 'upsert']);
    });
});
