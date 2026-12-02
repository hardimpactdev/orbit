<?php

declare(strict_types=1);

use App\Domain\GitHub\GitHubAppCredentials;
use App\Domain\GitHub\GitHubAppRegistration;
use App\Domain\GitHub\GitHubAppStore;
use App\Domain\Settings\SettingRepository;
use App\Domain\Settings\SettingScope;
use App\Domain\Settings\SettingScopeType;
use App\Models\Node;
use Carbon\CarbonImmutable;
use Carbon\Exceptions\InvalidFormatException;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;
use Illuminate\Http\Client\Request;
use Illuminate\Support\Facades\Http;

uses(LazilyRefreshDatabase::class);

const GITHUB_SHOW_URL = '/api/v1/github/app';

const GITHUB_SHOW_PRIVATE_URL = 'http://127.0.0.1/api/v1/github/app/show';

/** @param array<array-key, mixed> $observation */
function putGitHubShowObservation(array $observation): void
{
    app(SettingRepository::class)->put(new SettingScope(SettingScopeType::Gateway), 'github.app.installations',
        json_encode($observation, JSON_THROW_ON_ERROR | JSON_PRESERVE_ZERO_FRACTION));
}

function registerGitHubShowApp(): void
{
    app(GitHubAppStore::class)->put(new GitHubAppCredentials(17, 'show app/?', 'Show fixture', 'owned space/?', 'organization',
        'https://example.invalid/apps/show', 'synthetic-protected-key'));
}

/** @return array<string, mixed> */
function fixtureGitHubShowResponse(Request $request, string $freshness): array
{
    return ['status' => 'registered', ...$request['app'], 'installations' => $request['installations'],
        'installations_status' => $freshness, 'observed_at' => $request['time']['literal'] ?? null];
}

beforeEach(function (): void {
    $node = static fn (string $name, string $ip): Node => Node::withoutEvents(fn (): Node => Node::query()->create([
        'name' => $name, 'platform' => 'linux', 'status' => 'active', 'wireguard_ip' => $ip, 'public_ssh_host' => $ip, 'user' => 'orbit',
    ]));
    $gateway = $node('gateway', '10.44.0.1');
    $gateway->roles()->create(['role' => 'gateway', 'status' => 'active']);
    $this->caller = $node('caller', '10.44.0.2');
    $this->caller->accessibleNodes()->attach($gateway);
    $this->withServerVariables(['REMOTE_ADDR' => $this->caller->wireguard_ip]);
    $this->travelTo(CarbonImmutable::parse('2026-12-02T12:05:00.123000Z'));
    config(['orbit.rust_github_app_show_socket' => '/test/github-app-show.sock']);
});

it('sends one server-attributed redacted observation and preserves stock order and microseconds', function (): void {
    registerGitHubShowApp();
    $literal = '2026-12-02T12:00:00.123001Z';
    $rows = [
        ['id' => 28, 'account' => 'first', 'type' => 'organization', 'repositories' => 'selected', 'suspended' => true],
        ['id' => 3, 'account' => 'second', 'type' => 'user', 'repositories' => 'all', 'suspended' => false],
    ];
    putGitHubShowObservation(['app_id' => 17, 'observed_at' => $literal, 'installations' => ['a' => $rows[0], 'b' => $rows[1]], 'stored_extra' => 'raw observation']);
    Http::fake([GITHUB_SHOW_PRIVATE_URL => fn (Request $request) => Http::response(fixtureGitHubShowResponse($request, 'current'))]);
    $id = '28c4abf5-cc00-4870-8d0d-caf4028b0b3e';
    $reply = $this->getJson(GITHUB_SHOW_URL, ['X-Orbit-Request-Id' => $id, 'X-Orbit-Ingress-Peer' => '10.44.0.99'])
        ->assertOk()->assertHeader('X-Orbit-Request-Id', $id)->assertJsonPath('meta.request_id', $id)
        ->assertJsonPath('data.installations', $rows)->assertJsonPath('data.settings_url', 'https://github.com/organizations/owned%20space%2F%3F/settings/apps/show%20app%2F%3F')
        ->assertJsonPath('data.installations_status', 'current')->assertJsonPath('data.observed_at', $literal);
    expect(array_keys($reply->json('data')))->toBe(['status', 'name', 'slug', 'app_id', 'owner', 'url', 'settings_url', 'installations', 'installations_status', 'observed_at']);
    Http::assertSentCount(1);
    [$request] = Http::recorded()->sole();
    expect($request->method())->toBe('POST')->and($request->url())->toBe(GITHUB_SHOW_PRIVATE_URL)
        ->and($request->header('X-Orbit-Ingress-Peer'))->toBe([$this->caller->wireguard_ip])
        ->and($request->header('X-Orbit-Request-Id'))->toBe([$id])
        ->and($request->data())->toBe([
            'app' => ['name' => 'Show fixture', 'slug' => 'show app/?', 'app_id' => 17, 'owner' => 'owned space/?',
                'url' => 'https://example.invalid/apps/show', 'settings_url' => $reply->json('data.settings_url')],
            'installations' => $rows,
            'time' => ['literal' => $literal,
                'observed' => ['seconds' => CarbonImmutable::parse($literal)->getTimestamp(), 'microseconds' => 123001],
                'cutoff' => ['seconds' => CarbonImmutable::parse($literal)->getTimestamp(), 'microseconds' => 123000]],
        ]);
});

it('keeps strict App matching and accepts the missing timestamp of matching observations', function (mixed $appId, bool $matches): void {
    registerGitHubShowApp();
    $rows = [['id' => 8, 'account' => 'saved', 'type' => 'user', 'repositories' => 'all', 'suspended' => false]];
    putGitHubShowObservation(['app_id' => $appId, 'installations' => $rows, 'observed_at' => 123]);
    Http::fake([GITHUB_SHOW_PRIVATE_URL => fn (Request $request) => Http::response(fixtureGitHubShowResponse($request, 'unknown'))]);
    $this->getJson(GITHUB_SHOW_URL)->assertOk()->assertJsonPath('data.installations', $matches ? $rows : [])
        ->assertJsonPath('data.installations_status', 'unknown')->assertJsonPath('data.observed_at', null);
    Http::assertSentCount(1);
    Http::assertSent(fn (Request $request): bool => $request['time'] === null);
})->with([[17, true], ['17', false], [17.0, false], [null, false]]);

it('preserves pending nullable matching and missing admission in PHP', function (array $storedId, bool $matches): void {
    Http::fake();
    $this->getJson(GITHUB_SHOW_URL)->assertNotFound()->assertJsonPath('error.code', 'github.app_missing')
        ->assertJsonPath('error.message', 'The Gateway has no GitHub App. Run github:app:install.');
    app(GitHubAppStore::class)->beginRegistration(new GitHubAppRegistration('synthetic-state', 'pending', null, 'https://gateway.orbit', 0));
    $rows = [['id' => 9, 'account' => 'saved', 'type' => 'user', 'repositories' => 'all', 'suspended' => false]];
    putGitHubShowObservation([...$storedId, 'observed_at' => '2026-12-02T12:00:00.123Z', 'installations' => $rows]);
    $this->getJson(GITHUB_SHOW_URL)->assertOk()->assertJsonPath('data.status', 'pending')->assertJsonPath('data.app_id', null)
        ->assertJsonPath('data.settings_url', null)->assertJsonPath('data.installations', $matches ? $rows : [])
        ->assertJsonPath('data.installations_status', $matches ? 'stale' : 'unknown')->assertJsonMissingPath('data.registration_url');
    Http::assertNothingSent();
})->with([[[], true], [['app_id' => null], true], [['app_id' => 17], false]]);

it('validates timestamp before rows and leaves valid noncanonical rows in PHP', function (): void {
    registerGitHubShowApp();
    Http::fake();
    $rows = [['id' => '7', 'legacy_label' => 'preserved'], ['id' => 3, 'account' => 'second']];
    putGitHubShowObservation(['app_id' => 17, 'observed_at' => '2026-12-02T12:00:00.123Z', 'installations' => $rows]);
    $this->getJson(GITHUB_SHOW_URL)->assertOk()->assertJsonPath('data.installations', $rows)
        ->assertJsonPath('data.installations_status', 'stale');
    $this->withoutExceptionHandling();
    putGitHubShowObservation(['app_id' => 17, 'observed_at' => 'invalid timestamp', 'installations' => [1]]);
    expect(fn () => $this->getJson(GITHUB_SHOW_URL))->toThrow(InvalidFormatException::class);
    putGitHubShowObservation(['app_id' => 17, 'observed_at' => '2026-12-02T12:00:00.123Z', 'installations' => [[1 => 'numeric key']]]);
    expect(fn () => $this->getJson(GITHUB_SHOW_URL))->toThrow(InvalidArgumentException::class, 'Validated object keys must be strings.');
    Http::assertNothingSent();
});

it('keeps stock authorization and a disabled selector ahead of any exchange', function (): void {
    registerGitHubShowApp();
    Http::fake();
    $this->caller->accessibleNodes()->detach();
    $this->getJson(GITHUB_SHOW_URL)->assertForbidden();
    $this->withServerVariables(['REMOTE_ADDR' => '10.44.0.99'])->getJson(GITHUB_SHOW_URL)->assertForbidden();
    $this->withServerVariables(['REMOTE_ADDR' => '10.44.0.1']);
    config(['orbit.rust_github_app_show_socket' => '']);
    $this->getJson(GITHUB_SHOW_URL)->assertOk()->assertJsonPath('data.app_id', 17);
    Http::assertNothingSent();
});

it('fails the selected path without another exchange or exposing an invalid private reply', function (bool $offline): void {
    registerGitHubShowApp();
    Http::fake([GITHUB_SHOW_PRIVATE_URL => $offline ? Http::failedConnection() : Http::response(['private' => 'must not escape'])]);
    $this->getJson(GITHUB_SHOW_URL)->assertServiceUnavailable()->assertJsonPath('error.code', 'github.app_show_unavailable')
        ->assertDontSee('must not escape');
    if (! $offline) {
        Http::assertSentCount(1);
    }
})->with([true, false]);
