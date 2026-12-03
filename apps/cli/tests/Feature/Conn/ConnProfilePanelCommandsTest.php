<?php

declare(strict_types=1);

use App\Data\GatewayProfile;
use App\Repositories\GatewayConfigRepository;
use Illuminate\Filesystem\Filesystem;
use Illuminate\Support\Facades\Artisan;
use Illuminate\Support\Str;
use Orbit\Sdk\Requests\Conn\DeleteConnProfilePanelRequest;
use Orbit\Sdk\Requests\Conn\ListConnProfilePanelsRequest;
use Orbit\Sdk\Requests\Conn\UpsertConnProfilePanelRequest;
use Saloon\Http\Faking\MockClient;
use Saloon\Http\Faking\MockResponse;

beforeEach(function (): void {
    MockClient::destroyGlobal();
    $this->orbitHome = sys_get_temp_dir().'/orbit-cli-conn-panels-'.Str::uuid();
    config()->set('orbit.home', $this->orbitHome);
    app(GatewayConfigRepository::class)->add(new GatewayProfile('test', 'https://10.44.0.1', '/unused-ca'));
});

afterEach(function (): void {
    MockClient::destroyGlobal();
    new Filesystem()->deleteDirectory($this->orbitHome);
});

it('sends the selected panel command and renders the list version and original JSON values', function (): void {
    $item = (object) ['id' => 'tasks', 'driver' => 'builtin', 'extra' => (object) [], 'empty' => ''];
    $args = ['profile' => 'Nick', '--json' => true, '--no-interaction' => true];
    $list = ['items' => [$item], 'version' => 7];
    $settings = ['settings' => ['panels' => ['items' => [$item]]], 'sections' => ['panels' => ['version' => 7]]];
    $mock = MockClient::global([
        ListConnProfilePanelsRequest::class => MockResponse::make(['data' => $list]),
        UpsertConnProfilePanelRequest::class => MockResponse::make(['data' => $settings]),
        DeleteConnProfilePanelRequest::class => MockResponse::make(['data' => ['settings' => ['panels' => ['items' => []]], 'sections' => ['panels' => ['version' => 8]]]]),
    ]);
    foreach (['list' => [], 'upsert' => ['item' => json_encode($item)]] as $verb => $inputs) {
        expect(Artisan::call('conn:profile:panel:'.$verb, $args + $inputs))->toBe(0)
            ->and(trim(Artisan::output()))->toBe(json_encode($list));
    }
    expect(Artisan::call('conn:profile:panel:delete', $args + ['panel_id' => 'tasks', '--yes' => true]))->toBe(0)
        ->and(trim(Artisan::output()))->toBe('{"items":[],"version":8}');
    $mock->assertSent(fn ($request): bool => $request instanceof UpsertConnProfilePanelRequest
        && $request->resolveEndpoint() === '/api/v1/conn/profiles/Nick/panels'
        && $request->body()->all()['item'] == $item);
    expect(Artisan::call('conn:profile:panel:list', ['profile' => 'Nick', '--no-interaction' => true]))->toBe(0)
        ->and(Artisan::output())->toContain('tasks', 'builtin', 'Section version: 7');
});

it('refuses malformed item JSON and unconfirmed deletion before sending', function (): void {
    $mock = MockClient::global([]);
    $args = ['profile' => 'Nick', '--json' => true];
    expect(Artisan::call('conn:profile:panel:upsert', $args + ['item' => '[]']))->toBe(1)
        ->and(Artisan::output())->toContain('conn.panel_invalid')
        ->and(Artisan::call('conn:profile:panel:delete', $args + ['panel_id' => 'tasks']))->toBe(1)
        ->and(Artisan::output())->toContain('input.confirmation_required');
    $mock->assertNothingSent();
});
