<?php

declare(strict_types=1);

use App\Domain\GitHub\GitHubAppCredentials;
use App\Domain\GitHub\GitHubAppStore;
use App\Domain\Nodes\RoleName;
use App\Domain\Settings\SettingRepository;
use App\Domain\Settings\SettingScope;
use App\Domain\Settings\SettingScopeType;
use App\Domain\Settings\SettingValueProtection;
use App\Infrastructure\Settings\WritableGatewayStore;
use App\Models\Node;
use Illuminate\Database\Events\QueryExecuted;
use Illuminate\Http\Client\Request;
use Illuminate\Support\Facades\Artisan;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\Facades\Http;

beforeEach(function (): void {
    // The writer selector requires a request without a surrounding test transaction.
    Artisan::call('migrate:fresh', ['--force' => true]);
    $gateway = Node::withoutEvents(fn (): Node => Node::query()->create(['name' => 'gateway', 'status' => 'active', 'platform' => 'linux',
        'public_ssh_host' => '10.44.0.2', 'wireguard_ip' => '10.44.0.2', 'user' => 'orbit']));
    $gateway->roles()->create(['role' => RoleName::Gateway, 'status' => 'active']);
    $this->withServerVariables(['REMOTE_ADDR' => '10.44.0.2']);
    config(['orbit.rust_github_app_destroy_socket' => '']);
    Http::preventStrayRequests();
});

function seedAppDestroyCredentials(): SettingScope
{
    app(GitHubAppStore::class)->put(new GitHubAppCredentials(42, 'fixture-app', 'Fixture', 'fixture owner', 'organization', 'https://github.com/apps/fixture-app', 'synthetic-key'));
    $settings = app(SettingRepository::class);
    $scope = new SettingScope(SettingScopeType::Gateway);
    $settings->put($scope, 'github.app.registration', 'synthetic-pending', SettingValueProtection::Secret);
    $settings->put($scope, 'github.app.installations', '{"app_id":42}');
    $settings->put($scope, 'github.app.sentinel', 'untouched');

    return $scope;
}

it('returns the former redacted identity after stock deletion and reads absence on a new request', function (): void {
    $scope = seedAppDestroyCredentials();
    $this->deleteJson('/api/v1/github/app')->assertOk()->assertJsonPath('data.app_id', 42)
        ->assertJsonPath('data.settings_url', 'https://github.com/organizations/fixture%20owner/settings/apps/fixture-app')
        ->assertJsonPath('data.installations', [])->assertJsonPath('data.installations_status', 'unknown')
        ->assertJsonMissingPath('data.private_key');
    expect(app(SettingRepository::class)->get($scope, 'github.app.sentinel'))->toBe('untouched');
    $this->getJson('/api/v1/github/app')->assertNotFound()->assertJsonPath('error.code', 'github.app_missing');
    $this->deleteJson('/api/v1/github/app')->assertNotFound()->assertJsonPath('error.code', 'github.app_missing');
});

it('uses the original metadata row to select only canonical plain credentials', function (SettingValueProtection $protection, bool $noncanonical): void {
    $scope = seedAppDestroyCredentials();
    $settings = app(SettingRepository::class);
    $value = $settings->get($scope, 'github.app');
    $settings->put($scope, 'github.app', $noncanonical ? ' '.$value : $value, $protection);
    config(['orbit.rust_github_app_destroy_socket' => '/fixture/never-called.sock']);
    Http::fake();

    $this->deleteJson('/api/v1/github/app')->assertOk()->assertJsonPath('data.app_id', 42);
    Http::assertNothingSent();
    expect($settings->get($scope, 'github.app'))->toBeNull();
})->with([[SettingValueProtection::Secret, false], [SettingValueProtection::Plain, true]]);

it('reads the private key after a null metadata decode before returning the missing App refusal', function (): void {
    $scope = seedAppDestroyCredentials();
    app(SettingRepository::class)->put($scope, 'github.app', '{');
    config(['orbit.rust_github_app_destroy_socket' => '/fixture/never-called.sock']);
    $reads = [];
    DB::listen(static function (QueryExecuted $query) use (&$reads): void {
        if (str_starts_with($query->sql, 'select') && str_contains($query->sql, 'from "settings"') && in_array($query->bindings[2] ?? null, ['github.app', 'github.app.private_key'], true)) {
            $reads[] = $query->bindings[2];
        }
    });
    Http::fake();

    $this->deleteJson('/api/v1/github/app')->assertNotFound()->assertJsonPath('error.code', 'github.app_missing');
    expect($reads)->toBe(['github.app', 'github.app.private_key']);
    Http::assertNothingSent();
});

it('passes only the admitted App ID and file pin and requires a matching committed acknowledgment', function (bool $valid): void {
    $scope = seedAppDestroyCredentials();
    config(['orbit.rust_github_app_destroy_socket' => '/fixture/writer.sock']);
    $requestId = '95e97383-144a-4a05-92d4-c0207f13d341';
    app()->instance(WritableGatewayStore::class, new class
    {
        public function identity(string $releasePin): array
        {
            return ['device' => 20, 'inode' => 55];
        }
    });
    Http::fake(['http://127.0.0.1/api/v1/private/github/app/destroy' => Http::response([
        'outcome' => 'committed', 'request_id' => $requestId, 'app_id' => $valid ? 42 : 43,
    ])]);

    $response = $this->deleteJson('/api/v1/github/app', headers: ['X-Orbit-Request-Id' => $requestId]);
    if ($valid) {
        $response->assertOk()->assertJsonPath('data.app_id', 42)->assertJsonPath('meta.request_id', $requestId);
    } else {
        $response->assertStatus(503)->assertJsonPath('error.code', 'github.app_destroy_unavailable');
    }
    Http::assertSentCount(1);
    Http::assertSent(fn (Request $request): bool => $request->method() === 'POST'
        && $request->hasHeader('X-Orbit-Ingress-Peer', '10.44.0.2') && $request->hasHeader('X-Orbit-Request-Id', $requestId)
        && $request->data() === ['app_id' => 42, 'device' => 20, 'inode' => 55]);
    expect(app(SettingRepository::class)->get($scope, 'github.app'))->not->toBeNull();
})->with([true, false]);
