<?php

declare(strict_types=1);

use App\Actions\Nodes\RemoveNodeAccessAction;
use App\Domain\Extensions\ExtensionStore;
use App\Domain\Metrics\MetricsAccessRevoker;
use App\Domain\Nodes\NodeAccessAuthorizer;
use App\Domain\Nodes\NodeAccessRemovalHook;
use App\Domain\WebSocket\WebSocketCredentialManager;
use App\Domain\WebSocket\WebSocketCredentials;
use App\Infrastructure\Engine\EngineBus;
use App\Infrastructure\Engine\NatsCredentials;
use App\Models\Node;
use App\Models\NodeAccess;
use App\Models\NodeRole;
use Basis\Nats\Client;
use Basis\Nats\Message\Payload;
use Illuminate\Contracts\Broadcasting\Factory;
use Illuminate\Contracts\Broadcasting\ShouldBroadcast;
use Illuminate\Database\Events\TransactionBeginning;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;
use Illuminate\Support\Carbon;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\Facades\Event;
use Illuminate\Support\Facades\Log;
use Illuminate\Testing\TestResponse;
use Orbit\Extensions\Conn\Actions\ApplyConnProfileSectionsAction;
use Orbit\Extensions\Conn\Actions\BindConnNodeProfileAction;
use Orbit\Extensions\Conn\Domain\ConnAttachedThreads;
use Orbit\Extensions\Conn\Domain\ConnNodeAccessRemoval;
use Orbit\Extensions\Conn\Domain\ConnNodeRemoval;
use Orbit\Extensions\Conn\Domain\ConnProfileEvents;
use Orbit\Extensions\Conn\Models\ConnEnvironment;
use Orbit\Extensions\Conn\Models\ConnProfile;
use Orbit\Extensions\Conn\Models\ConnProfileBinding;
use Tests\Support\NatsTestClient;

uses(LazilyRefreshDatabase::class);

function profile_event_node(string $name, string $ip): Node
{
    return Node::withoutEvents(fn (): Node => Node::query()->create([
        'name' => $name, 'status' => 'active', 'platform' => 'linux', 'public_ssh_host' => $ip, 'wireguard_ip' => $ip, 'user' => 'orbit',
    ]));
}

/** @param array<string, mixed> $body */
function profile_event_call(Node $caller, string $method, string $path, array $body = []): TestResponse
{
    $response = test()->withServerVariables(['REMOTE_ADDR' => $caller->wireguard_ip])->json($method, '/api/v1/'.$path, $body);
    // Each request runs in its own application in production; the test application keeps its terminating callbacks,
    // so without this a later request would send an earlier request's events again.
    new ReflectionProperty(app(), 'terminatingCallbacks')->setValue(app(), []);

    return $response;
}

function profile_event_auth(Node $caller, ?string $channel, string $path = 'conn/broadcasting/auth'): TestResponse
{
    return profile_event_call($caller, 'POST', $path, ['socket_id' => '123.456', 'channel_name' => $channel]);
}

function profile_event_realtime(bool $configured): void
{
    app()->instance(WebSocketCredentialManager::class, new readonly class($configured) implements WebSocketCredentialManager
    {
        public function __construct(private bool $configured) {}

        public function ensure(Node $node): never
        {
            throw new LogicException('Not used.');
        }

        public function current(): ?WebSocketCredentials
        {
            return $this->configured ? new WebSocketCredentials('app', 'reverb-key', 'reverb-secret', '10.44.0.5') : null;
        }

        public function purge(Node $node, bool $runtimeStopped = false): void {}
    });
    app()->forgetScopedInstances();
}

function profile_event_channel(Node $node): ?string
{
    return profile_event_call($node, 'GET', 'conn/me')->assertOk()->json('data.profile_channel');
}

function profile_event_key(Node $node): ?string
{
    return ConnProfileBinding::query()->where('node_id', $node->id)->value('event_key');
}

/** @return list<array{channel: string, subject: string, payload: array<string, mixed>}> */
function profile_events_sent(NatsTestClient $nats): array
{
    $sent = [];

    foreach ($nats->requests as $subject => $payload) {
        if (preg_match('/^orbit\.conn\.profile\.([0-9a-f]{32})\.updated$/', $subject, $match) === 1) {
            $sent[] = [
                'channel' => ConnProfileEvents::ChannelPrefix.$match[1],
                'subject' => $subject,
                'payload' => json_decode((string) $payload, true, flags: JSON_THROW_ON_ERROR),
            ];
        }
    }

    return $sent;
}

function profile_event_patch(Node $caller, ConnProfile $profile, int $sectionVersion): TestResponse
{
    return profile_event_call($caller, 'PATCH', "conn/profiles/{$profile->id}/settings", [
        'sections' => ['appearance' => ['version' => $sectionVersion, 'value' => ['schema' => 1, 'mode' => 'dark', 'contrast' => 100]]],
    ]);
}

function profile_event_write(ConnProfile $profile): void
{
    app(ApplyConnProfileSectionsAction::class)->execute($profile, null, ['workspaces' => [['id' => 'w-'.bin2hex(random_bytes(3))]]]);
}

beforeEach(function (): void {
    app(ExtensionStore::class)->set('conn', true);
    profile_event_realtime(false);
    $this->beast = profile_event_node('beast', '10.44.0.7');
    $this->mini = profile_event_node('mini', '10.44.0.9');
    $this->phone = profile_event_node('phone', '10.44.0.77');
    $this->desktop = profile_event_node('desktop', '10.44.0.78');
    $this->phone->accessibleNodes()->attach($this->beast->id);
    $this->desktop->accessibleNodes()->attach($this->mini->id);
    $this->profile = ConnProfile::query()->create(['name' => 'Nick', 'settings' => ['workspaces' => []], 'settings_version' => 1]);
    $this->other = ConnProfile::query()->create(['name' => 'Other', 'settings' => ['workspaces' => []], 'settings_version' => 1]);
    profile_event_call($this->phone, 'PUT', 'conn/me/profile', ['profile_id' => $this->profile->id])->assertOk();
    profile_event_call($this->desktop, 'PUT', 'conn/me/profile', ['profile_id' => $this->profile->id])->assertOk();
});

describe('subscription', function (): void {
    beforeEach(fn () => profile_event_realtime(true));

    it('removes the legacy Conn Reverb broadcasting auth route', function (): void {
        $channel = profile_event_channel($this->phone);
        expect($channel)->toMatch('/^private-conn-profile\.[0-9a-f]{32}$/');

        profile_event_auth($this->phone, $channel)->assertNotFound();
    });

    it('refuses a Node without collection access and a switched-off extension on GET /api/v1/conn/realtime', function (): void {
        $taskVm = profile_event_node('beast-tvm-1', '10.44.0.120');

        profile_event_call($taskVm, 'GET', 'conn/realtime')->assertForbidden()->assertJsonPath('error.code', 'node_access.required');

        app(ExtensionStore::class)->set('conn', false);
        profile_event_call($this->phone, 'GET', 'conn/realtime')->assertStatus(409)->assertJsonPath('error.code', 'extension.disabled');
    });

    it('keeps every Conn profile channel out of the Gateway\'s own auth route', function (): void {
        $gateway = profile_event_node('gateway', '10.44.0.2');
        NodeRole::withoutEvents(fn () => $gateway->roles()->create(['role' => 'gateway', 'status' => 'active']));
        $operator = profile_event_node('orbit-ops', '10.44.0.5');
        $operator->accessibleNodes()->attach($gateway->id);
        profile_event_call($operator, 'PUT', 'conn/me/profile', ['profile_id' => $this->profile->id])->assertOk();

        profile_event_auth($operator, profile_event_channel($operator), 'broadcasting/auth')
            ->assertForbidden()->assertJsonPath('error.code', 'broadcast.channel_forbidden');
        profile_event_auth($operator, profile_event_channel($this->phone), 'broadcasting/auth')
            ->assertForbidden()->assertJsonPath('error.code', 'broadcast.channel_forbidden');
    });

    it('discovers only nats_url on GET /api/v1/conn/realtime', function (): void {
        config(['orbit.engine.nats.seed' => '', 'orbit.engine.nats.ws_cert' => '', 'orbit.engine.nats.ws_key' => '']);
        profile_event_call($this->phone, 'GET', 'conn/realtime')->assertOk()
            ->assertJsonPath('data', ['nats_url' => null]);

        $gateway = profile_event_node('gateway-ws', '10.44.0.1');
        NodeRole::withoutEvents(fn () => $gateway->roles()->create(['role' => 'gateway', 'status' => 'active']));
        config([
            'orbit.engine.nats.seed' => NatsCredentials::newSeed(),
            'orbit.engine.nats.ws_port' => 4223,
            'orbit.engine.nats.ws_cert' => '/etc/nats/cert.pem',
            'orbit.engine.nats.ws_key' => '/etc/nats/key.pem',
        ]);

        profile_event_call($this->phone, 'GET', 'conn/realtime')->assertOk()
            ->assertJsonPath('data', ['nats_url' => 'wss://10.44.0.1:4223']);
    });
});

describe('keys', function (): void {
    it('replaces the key on every bind, also A to B to A in the same second', function (): void {
        Carbon::setTestNow(Carbon::parse('2026-11-18 12:00:00'));
        $keys = [profile_event_key($this->phone)];

        foreach ([$this->other, $this->profile, $this->profile] as $profile) {
            $channel = profile_event_call($this->phone, 'PUT', 'conn/me/profile', ['profile_id' => $profile->id])->assertOk()
                ->assertJsonPath('data.profile.id', $profile->id)->json('data.profile_channel');
            $keys[] = profile_event_key($this->phone);
            expect($channel)->toBe('private-conn-profile.'.end($keys));
        }

        expect(array_unique($keys))->toHaveCount(4);
    });

    it('renews a key older than 5 minutes on GET /me and keeps a younger one', function (): void {
        $first = profile_event_channel($this->phone);
        Carbon::setTestNow(Carbon::now()->addMinutes(4));
        expect(profile_event_channel($this->phone))->toBe($first);
        Carbon::setTestNow(Carbon::now()->addMinutes(1));
        $second = profile_event_channel($this->phone);
        expect($second)->not->toBe($first);

        ConnProfileBinding::query()->where('node_id', $this->phone->id)->delete();
        expect(profile_event_channel($this->phone))->toBeNull();
    });

    it('commits the key with the edge removal before a failing Metrics revoker, and rolls both back together', function (): void {
        $gateway = profile_event_node('gateway', '10.44.0.2');
        NodeRole::withoutEvents(fn () => $gateway->roles()->create(['role' => 'gateway', 'status' => 'active']));
        $this->phone->accessibleNodes()->attach($gateway->id);
        $before = profile_event_key($this->phone);
        $failing = new class implements NodeAccessRemovalHook
        {
            public function removed(Node $consumer, Node $serving): void
            {
                throw new RuntimeException('a later hook fails');
            }
        };
        $remove = fn (array $hooks, MetricsAccessRevoker $metrics) => new RemoveNodeAccessAction(app(NodeAccessAuthorizer::class), $metrics, $hooks)
            ->execute($this->phone, $gateway, $this->phone);
        $metrics = new class implements MetricsAccessRevoker
        {
            public bool $fails = false;

            public int $calls = 0;

            public function revoke(): void
            {
                $this->calls++;

                if ($this->fails) {
                    throw new RuntimeException('Metrics is unreachable');
                }
            }
        };

        expect(fn () => $remove([app(ConnNodeAccessRemoval::class), $failing], $metrics))->toThrow(RuntimeException::class, 'a later hook fails');
        expect($metrics->calls)->toBe(1)
            ->and(profile_event_key($this->phone))->toBe($before)
            ->and(NodeAccess::query()->where('consumer_node_id', $this->phone->id)->where('serving_node_id', $gateway->id)->exists())->toBeTrue();

        $metrics->fails = true;
        expect(fn () => $remove([app(ConnNodeAccessRemoval::class)], $metrics))->toThrow(RuntimeException::class, 'Metrics is unreachable');
        expect(profile_event_key($this->phone))->not->toBe($before)
            ->and(NodeAccess::query()->where('consumer_node_id', $this->phone->id)->where('serving_node_id', $gateway->id)->exists())->toBeFalse();
    });

    it('reports the rollback, not a failing Metrics revoke, when the removal rolls back', function (): void {
        $gateway = profile_event_node('gateway', '10.44.0.2');
        NodeRole::withoutEvents(fn () => $gateway->roles()->create(['role' => 'gateway', 'status' => 'active']));
        $this->phone->accessibleNodes()->attach($gateway->id);
        $before = profile_event_key($this->phone);
        $failing = new class implements NodeAccessRemovalHook
        {
            public function removed(Node $consumer, Node $serving): void
            {
                throw new RuntimeException('the key update fails');
            }
        };
        $metrics = new class implements MetricsAccessRevoker
        {
            public int $calls = 0;

            public function revoke(): void
            {
                $this->calls++;

                throw new RuntimeException('Caddy does not reload');
            }
        };
        Log::spy();

        expect(fn () => new RemoveNodeAccessAction(app(NodeAccessAuthorizer::class), $metrics, [app(ConnNodeAccessRemoval::class), $failing])
            ->execute($this->phone, $gateway, $this->phone))->toThrow(RuntimeException::class, 'the key update fails');

        expect($metrics->calls)->toBe(1)
            ->and(profile_event_key($this->phone))->toBe($before)
            ->and(NodeAccess::query()->where('consumer_node_id', $this->phone->id)->where('serving_node_id', $gateway->id)->exists())->toBeTrue();
        Log::shouldHaveReceived('warning')->with('node_access.metrics_revoke_failed', Mockery::on(
            fn (array $context): bool => $context['consumer_node_id'] === $this->phone->id && $context['exception'] === 'Caddy does not reload',
        ))->once();
    });

    it('still revokes Metrics access when a hook\'s after-commit work fails after the deletion committed', function (): void {
        $gateway = profile_event_node('gateway', '10.44.0.2');
        NodeRole::withoutEvents(fn () => $gateway->roles()->create(['role' => 'gateway', 'status' => 'active']));
        $this->phone->accessibleNodes()->attach($gateway->id);
        $afterCommit = new class implements NodeAccessRemovalHook
        {
            public function removed(Node $consumer, Node $serving): void
            {
                DB::afterCommit(static fn () => throw new RuntimeException('the revoke admission fails'));
            }
        };
        $metrics = new class implements MetricsAccessRevoker
        {
            public int $calls = 0;

            public function revoke(): void
            {
                $this->calls++;
            }
        };

        expect(fn () => new RemoveNodeAccessAction(app(NodeAccessAuthorizer::class), $metrics, [app(ConnNodeAccessRemoval::class), $afterCommit])
            ->execute($this->phone, $gateway, $this->phone))->toThrow(RuntimeException::class, 'the revoke admission fails');

        expect($metrics->calls)->toBe(1)
            ->and(NodeAccess::query()->where('consumer_node_id', $this->phone->id)->where('serving_node_id', $gateway->id)->exists())->toBeFalse();
    });

    it('reads a current key on GET /me without starting a write transaction', function (): void {
        $transactions = 0;
        Event::listen(TransactionBeginning::class, function () use (&$transactions): void {
            $transactions++;
        });

        $binding = app(ConnProfileEvents::class)->renew($this->phone);
        expect($transactions)->toBe(0)->and($binding?->event_key)->toBe(profile_event_key($this->phone));

        Carbon::setTestNow(Carbon::now()->addMinutes(5));
        $renewed = app(ConnProfileEvents::class)->renew($this->phone);
        expect($transactions)->toBe(1)->and($renewed?->event_key)->not->toBe($binding?->event_key);
    });

    it('replaces the key on node:access:remove even when access remains', function (): void {
        $this->phone->accessibleNodes()->attach($this->mini->id);
        $before = profile_event_key($this->phone);

        app(RemoveNodeAccessAction::class)->execute($this->phone, $this->mini, $this->phone);

        expect(profile_event_key($this->phone))->not->toBe($before);
    });

    it('replaces the key of every Node with an edge to a removed serving Node', function (): void {
        $phone = profile_event_key($this->phone);
        $desktop = profile_event_key($this->desktop);

        DB::transaction(fn () => app(ConnNodeRemoval::class)->removing($this->beast));

        expect(profile_event_key($this->phone))->not->toBe($phone)->and(profile_event_key($this->desktop))->toBe($desktop);
    });
});

describe('publication', function (): void {
    beforeEach(function (): void {
        $this->nats = NatsTestClient::install();
        // A write outside a request, as in a job or a console command, sends at once after its commit.
        request()->setRouteResolver(static fn (): null => null);
    });

    it('sends a PATCH\'s committed version, with exactly the profile id and version, once to each bound Node over NATS', function (): void {
        $phone = profile_event_channel($this->phone);
        profile_event_call($this->desktop, 'PUT', 'conn/me/profile', ['profile_id' => $this->other->id])->assertOk();
        profile_event_call($this->desktop, 'PUT', 'conn/me/profile', ['profile_id' => $this->profile->id])->assertOk();
        $desktop = profile_event_channel($this->desktop);
        $phoneKey = substr((string) $phone, strlen(ConnProfileEvents::ChannelPrefix));
        $desktopKey = substr((string) $desktop, strlen(ConnProfileEvents::ChannelPrefix));

        $version = profile_event_patch($this->phone, $this->profile, 0)->assertOk()->json('data.version');

        expect($version)->toBe(2)
            ->and(profile_event_call($this->phone, 'GET', "conn/profiles/{$this->profile->id}/settings")->json('data.version'))->toBe($version)
            ->and(profile_event_sent_sorted($this->nats))->toBe(collect([
                ['channel' => $phone, 'subject' => "orbit.conn.profile.{$phoneKey}.updated", 'payload' => ['profile_id' => $this->profile->id, 'version' => 2]],
                ['channel' => $desktop, 'subject' => "orbit.conn.profile.{$desktopKey}.updated", 'payload' => ['profile_id' => $this->profile->id, 'version' => 2]],
            ])->sortBy('channel')->values()->all())
            ->and(json_encode(profile_events_sent($this->nats)[0]['payload']))->toBe('{"profile_id":'.$this->profile->id.',"version":2}');
    });

    it('does not dual-publish profile updates to Reverb even when Reverb is configured', function (): void {
        profile_event_realtime(true);
        $broadcastFactory = Mockery::spy(Factory::class);
        app()->instance(Factory::class, $broadcastFactory);

        profile_event_patch($this->phone, $this->profile, 0)->assertOk()->assertJsonPath('data.version', 2);

        $broadcastFactory->shouldNotHaveReceived('queue', [Mockery::on(
            static fn (mixed $event): bool => $event instanceof ShouldBroadcast
                && (
                    (method_exists($event, 'broadcastAs') && $event->broadcastAs() === ConnProfileEvents::Event)
                    || collect($event->broadcastOn())->contains(static fn (mixed $channel): bool => str_contains((string) $channel, 'conn-profile.'))
                ),
        )]);
        expect(profile_events_sent($this->nats))->toHaveCount(2);
    });

    it('sends a PUT\'s committed version and nothing for a conflict or a refused body', function (): void {
        profile_event_call($this->phone, 'PUT', "conn/profiles/{$this->profile->id}/settings", ['version' => 1, 'settings' => ['workspaces' => []]])->assertOk();
        expect(collect(profile_events_sent($this->nats))->pluck('payload.version')->unique()->all())->toBe([2])
            ->and(profile_events_sent($this->nats))->toHaveCount(2);

        $this->nats->requests = [];
        profile_event_call($this->phone, 'PUT', "conn/profiles/{$this->profile->id}/settings", ['version' => 1, 'settings' => ['workspaces' => []]])->assertStatus(409);
        profile_event_patch($this->phone, $this->profile, 7)->assertStatus(409);
        profile_event_call($this->phone, 'PUT', "conn/profiles/{$this->profile->id}/settings", ['version' => 2, 'settings' => ['attachedThreads' => []]])->assertUnprocessable();

        expect(profile_events_sent($this->nats))->toHaveCount(0);
    });

    it('sends only after the outermost transaction commits, and nothing for a rolled-back write', function (): void {
        DB::transaction(function (): void {
            DB::transaction(fn () => profile_event_write($this->profile));
            expect(profile_events_sent($this->nats))->toBe([]);
        });
        expect(profile_events_sent($this->nats))->toHaveCount(2)->and(profile_events_sent($this->nats)[0]['payload']['version'])->toBe(2);

        $this->nats->requests = [];
        try {
            DB::transaction(function (): void {
                profile_event_write($this->profile);
                throw new RuntimeException('roll back');
            });
        } catch (RuntimeException) {
        }

        DB::transaction(function (): void {
            try {
                DB::transaction(function (): void {
                    profile_event_write($this->profile);
                    throw new RuntimeException('roll back the inner write');
                });
            } catch (RuntimeException) {
            }
        });

        expect(profile_events_sent($this->nats))->toHaveCount(0)->and($this->profile->fresh()->settings_version)->toBe(2);
    });

    it('sends nothing to a key replaced before the send, A then B then A', function (): void {
        DB::transaction(function (): void {
            profile_event_write($this->profile);
            app(BindConnNodeProfileAction::class)->execute($this->phone, $this->other);
            app(BindConnNodeProfileAction::class)->execute($this->phone, $this->profile);
        });

        expect(collect(profile_events_sent($this->nats))->pluck('channel')->all())->toBe([profile_event_channel($this->desktop)]);
    });

    it('sends nothing to an ended key, nor while the extension is off', function (): void {
        Carbon::setTestNow(Carbon::now()->addMinutes(16));
        profile_event_write($this->profile);
        expect(profile_events_sent($this->nats))->toBe([]);

        profile_event_channel($this->phone);
        app(ExtensionStore::class)->set('conn', false);
        profile_event_write($this->profile);
        expect(profile_events_sent($this->nats))->toBe([]);
    });

    it('replaces the key of a Node it finds inactive or without collection access, and sends it nothing', function (): void {
        $phone = profile_event_key($this->phone);
        $desktop = profile_event_key($this->desktop);
        Node::withoutEvents(fn () => $this->phone->forceFill(['status' => 'removing'])->save());
        $this->desktop->accessibleNodes()->detach();

        profile_event_write($this->profile);

        expect(profile_events_sent($this->nats))->toBe([])
            ->and(profile_event_key($this->phone))->not->toBe($phone)
            ->and(profile_event_key($this->desktop))->not->toBe($desktop);
    });

    it('sends the launch attachment write and the drop of a destroyed Instance\'s threads once each', function (): void {
        $server = ConnEnvironment::query()->create([
            'environment_id' => 'env-gone', 'label' => 'env-gone', 'url' => 'http://10.44.0.30:3773', 'node_id' => $this->beast->id,
            'admin_session' => 'admin-token', 'admin_session_expires_at' => Carbon::now()->addDays(30), 'registered_at' => Carbon::now(),
        ]);
        app(ApplyConnProfileSectionsAction::class)->execute($this->profile, null,
            ['attachedThreads' => ['schema' => 1, 'threads' => [['environmentId' => 'env-gone', 'threadId' => 't-1']]]], launchEnvironment: $server);
        expect(collect(profile_events_sent($this->nats))->pluck('payload.version')->all())->toBe([2, 2]);

        $this->nats->requests = [];
        DB::transaction(fn () => app(ConnAttachedThreads::class)->drop(['env-gone']));

        expect($this->profile->fresh()->settings_version)->toBe(3)
            ->and(collect(profile_events_sent($this->nats))->pluck('payload.version')->all())->toBe([3, 3]);
    });

    it('stops the sends that have not started when the extension is switched off during a delivery', function (): void {
        $state = (object) ['sent' => []];
        $client = new class($state) extends Client
        {
            public function __construct(private object $state)
            {
                parent::__construct();
            }

            public function ping(): bool
            {
                return true;
            }

            public function dispatch(string $name, mixed $payload, ?float $timeout = null): mixed
            {
                if (str_starts_with($name, 'orbit.conn.profile.')) {
                    $this->state->sent[] = $name;
                    app(ExtensionStore::class)->set('conn', false);
                }

                return new Payload('{"seq":1}');
            }
        };
        app()->instance(EngineBus::class, new EngineBus(static fn (): Client => $client));

        profile_event_write($this->profile);

        expect($state->sent)->toHaveCount(1);
    });

    it('treats a Node deleted during the final check as ineligible and still notifies the next recipient', function (): void {
        // The write's audience capture reads both bindings; the final check then reads the phone's binding first.
        $reads = 0;
        $phone = $this->phone->id;
        ConnProfileBinding::retrieved(static function (ConnProfileBinding $binding) use (&$reads, $phone): void {
            if (++$reads === 3 && $binding->node_id === $phone) {
                Node::query()->whereKey($phone)->delete();
            }
        });

        profile_event_write($this->profile);
        $desktopKey = (string) profile_event_key($this->desktop);

        expect($this->profile->fresh()->settings_version)->toBe(2)
            ->and(Node::query()->find($phone))->toBeNull()
            ->and(profile_events_sent($this->nats))->toBe([[
                'channel' => ConnProfileEvents::ChannelPrefix.$desktopKey,
                'subject' => "orbit.conn.profile.{$desktopKey}.updated",
                'payload' => ['profile_id' => $this->profile->id, 'version' => 2],
            ]]);
    });

    it('logs a failed NATS publish and keeps the accepted write', function (): void {
        $bus = new EngineBus(static function (): never {
            throw new RuntimeException('NATS is down');
        });
        app()->instance(EngineBus::class, $bus);
        Log::spy();

        profile_event_patch($this->phone, $this->profile, 0)->assertOk()->assertJsonPath('data.version', 2);

        expect(profile_event_call($this->phone, 'GET', "conn/profiles/{$this->profile->id}/settings")->json('data.version'))->toBe(2);
        Log::shouldHaveReceived('warning')->with('engine.realtime_publish_failed', Mockery::on(
            fn (array $context): bool => $context['stream'] === 'PROFILE_NOTICES' && $context['reason'] === 'NATS is down',
        ))->once();
    });
});

/** @return list<array{channel: string, subject: string, payload: array<string, mixed>}> */
function profile_event_sent_sorted(NatsTestClient $nats): array
{
    return collect(profile_events_sent($nats))->sortBy('channel')->values()->all();
}
