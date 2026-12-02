<?php

declare(strict_types=1);

use App\Domain\Broadcasting\NamedBroadcast;
use App\Domain\Engine\NatsProfileAuthenticator;
use App\Domain\Extensions\ExtensionStore;
use App\Domain\Nodes\RoleName;
use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\Engine\NatsCredentials;
use App\Models\Activity;
use App\Models\Node;
use App\Models\NodeRole;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;
use Illuminate\Support\Carbon;
use Illuminate\Support\Facades\Event;
use Illuminate\Testing\TestResponse;
use Orbit\Extensions\Conn\Domain\ConnProfileEvents;
use Orbit\Extensions\Conn\Domain\ConnProfileSections;
use Orbit\Extensions\Conn\Models\ConnProfile;
use Orbit\Extensions\Conn\Models\ConnProfileBinding;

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
        Event::fake([NamedBroadcast::class]);

        // 1. Upsert first panel (without id in body; defaults from path).
        $first = panel_api_call($this->beast, 'PUT', "profiles/{$this->profile->id}/panels/orbit", [
            'name' => 'Orbit',
            'url' => 'https://orbit-panel.orbit',
            'platforms' => ['desktop', 'mobile'],
        ])->assertOk();

        expect($first->json('data.version'))->toBe(2)
            ->and($first->json('data.settings.panels.schema'))->toBe(1)
            ->and($first->json('data.settings.panels.items'))->toHaveCount(1)
            ->and($first->json('data.settings.panels.items.0.id'))->toBe('orbit')
            ->and($first->json('data.settings.panels.items.0.name'))->toBe('Orbit');

        Event::assertDispatched(NamedBroadcast::class, 1);

        // 2. Append second panel.
        $second = panel_api_call($this->beast, 'PUT', "profiles/{$this->profile->id}/panels/logs", [
            'id' => 'logs',
            'name' => 'Logs',
            'url' => 'https://logs.orbit',
        ])->assertOk();

        expect($second->json('data.version'))->toBe(3)
            ->and(array_column($second->json('data.settings.panels.items'), 'id'))->toBe(['orbit', 'logs']);

        // 3. Update first panel in place (order preserved).
        $updated = panel_api_call($this->beast, 'PUT', "profiles/{$this->profile->id}/panels/orbit", [
            'id' => 'orbit',
            'name' => 'Orbit Control',
            'url' => 'https://orbit-panel.orbit',
        ])->assertOk();

        expect($updated->json('data.version'))->toBe(4)
            ->and(array_column($updated->json('data.settings.panels.items'), 'id'))->toBe(['orbit', 'logs'])
            ->and($updated->json('data.settings.panels.items.0.name'))->toBe('Orbit Control');

        // 4. Delete first panel.
        $deleted = panel_api_call($this->beast, 'DELETE', "profiles/{$this->profile->id}/panels/orbit")->assertOk();

        expect($deleted->json('data.version'))->toBe(5)
            ->and(array_column($deleted->json('data.settings.panels.items'), 'id'))->toBe(['logs']);

        // 5. Deleting nonexistent panel returns 404 conn.panel_not_found.
        panel_api_call($this->beast, 'DELETE', "profiles/{$this->profile->id}/panels/missing")
            ->assertNotFound()
            ->assertJsonPath('error.code', 'conn.panel_not_found');

        // 6. Activity records redacted input (panel_id + action, no url/name dump).
        $upsertActivity = Activity::query()->where('command', 'conn:profile:panel:upsert')->latest('id')->firstOrFail();
        $deleteActivity = Activity::query()->where('command', 'conn:profile:panel:delete')->latest('id')->firstOrFail();
        expect($upsertActivity->properties['input'])->toBe(['panel_id' => 'orbit', 'action' => 'upsert'])
            ->and($deleteActivity->properties['input'])->toBe(['panel_id' => 'missing', 'action' => 'delete']);
    });

    it('rejects mismatched panel id, unknown keys, and MaxPanels overflow', function (): void {
        panel_api_call($this->beast, 'PUT', "profiles/{$this->profile->id}/panels/orbit", [
            'id' => 'other',
            'name' => 'Orbit',
            'url' => 'https://orbit-panel.orbit',
        ])->assertUnprocessable();

        panel_api_call($this->beast, 'PUT', "profiles/{$this->profile->id}/panels/orbit", [
            'id' => 'orbit',
            'name' => 'Orbit',
            'url' => 'https://orbit-panel.orbit',
            'unknownKey' => true,
        ])->assertUnprocessable();

        // Fill up to MaxPanels
        $items = [];
        for ($i = 1; $i <= ConnProfileSections::MaxPanels; $i++) {
            $items[] = ['id' => "panel-{$i}", 'name' => "Panel {$i}", 'url' => "https://panel-{$i}.orbit"];
        }
        $this->profile->forceFill([
            'settings' => ['workspaces' => [], 'panels' => ['schema' => 1, 'items' => $items]],
        ])->save();

        panel_api_call($this->beast, 'PUT', "profiles/{$this->profile->id}/panels/panel-overflow", [
            'id' => 'panel-overflow',
            'name' => 'Overflow',
            'url' => 'https://overflow.orbit',
        ])->assertUnprocessable();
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

    it('includes nats_url in GET /api/v1/conn/realtime when GatewayBus websocket is configured', function (): void {
        // Without NATS ws configured, nats_url is omitted.
        config(['orbit.engine.nats.seed' => '', 'orbit.engine.nats.ws_cert' => '', 'orbit.engine.nats.ws_key' => '']);
        $without = panel_api_call($this->desktop, 'GET', 'realtime')->assertOk()->json('data');
        expect($without)->toHaveKeys(['url', 'key'])
            ->and($without)->not->toHaveKey('nats_url');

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
        expect($with['nats_url'])->toBe('wss://10.44.0.1:4223');
    });
});
