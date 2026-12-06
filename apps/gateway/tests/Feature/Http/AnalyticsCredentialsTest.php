<?php

declare(strict_types=1);

use App\Domain\Analytics\AnalyticsPlausibleCredentials;
use App\Domain\Nodes\RoleName;
use App\Domain\Settings\SettingRepository;
use App\Domain\Settings\SettingScope;
use App\Domain\Settings\SettingScopeType;
use App\Models\Activity;
use App\Models\Node;
use App\Models\Operation;
use App\Models\Setting;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;
use Illuminate\Log\Events\MessageLogged;
use Illuminate\Support\Facades\Crypt;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\Facades\Log;

uses(LazilyRefreshDatabase::class);

const ANALYTICS_CREDENTIALS_URL = '/api/v1/analytics/credentials';
const ANALYTICS_CREDENTIALS_INPUT = [
    'api_key' => 'fixture-stats-secret',
    'management_email' => 'fixture-management@example.invalid',
    'management_password' => ' fixture-management-secret ',
    'plugins_domain' => 'Shop.Example.Test',
    'plugins_token' => 'fixture-plugins-secret',
];

beforeEach(function (): void {
    $gateway = Node::withoutEvents(fn (): Node => Node::query()->create([
        'name' => 'gateway',
        'status' => 'active',
        'platform' => 'linux',
        'wireguard_ip' => '10.44.0.2',
        'public_ssh_host' => '10.44.0.2',
        'user' => 'orbit',
    ]));
    $gateway->roles()->create(['role' => RoleName::Gateway, 'status' => 'active']);
    $this->withServerVariables(['REMOTE_ADDR' => $gateway->wireguard_ip]);
});

it('accepts each credential independently and encrypts the setting', function (string $field, string $key): void {
    $input = [$field => ANALYTICS_CREDENTIALS_INPUT[$field]];
    if ($field === 'plugins_token') {
        $input['plugins_domain'] = ANALYTICS_CREDENTIALS_INPUT['plugins_domain'];
    }

    $this->putJson(ANALYTICS_CREDENTIALS_URL, $input)->assertOk()
        ->assertJsonPath('data.configured', $field === 'api_key');

    $setting = Setting::query()->where('key', $key)->sole();
    expect($setting->scope_type)->toBe(SettingScopeType::Gateway)
        ->and($setting->scope_id)->toBe(0)
        ->and($setting->is_secret)->toBeTrue()
        ->and($setting->value)->not->toBe($input[$field])
        ->and(Crypt::decryptString($setting->value))->toBe($input[$field]);
})->with([
    'Stats key' => ['api_key', 'analytics.stats_api_key'],
    'management email' => ['management_email', 'analytics.management_email'],
    'management password' => ['management_password', 'analytics.management_password'],
    'site Plugins token' => ['plugins_token', 'analytics.plugins.shop.example.test'],
]);

it('preserves the login and site tokens on Stats-only writes and isolates site token rotation', function (): void {
    $headers = ['Idempotency-Key' => 'fixture-repeat'];
    $this->putJson(ANALYTICS_CREDENTIALS_URL, ANALYTICS_CREDENTIALS_INPUT, $headers)->assertOk();
    $this->putJson(ANALYTICS_CREDENTIALS_URL, [
        'plugins_domain' => 'other.example.test',
        'plugins_token' => 'other-site-fixture',
    ])->assertOk();
    $this->putJson(ANALYTICS_CREDENTIALS_URL, ['api_key' => 'rotated-stats-fixture'], $headers)
        ->assertOk()->assertJsonPath('data.configured', true);

    $credentials = app(AnalyticsPlausibleCredentials::class);
    expect($credentials->forSite('shop.example.test', true))->toBe([
        'email' => ANALYTICS_CREDENTIALS_INPUT['management_email'],
        'password' => ANALYTICS_CREDENTIALS_INPUT['management_password'],
        'apiKey' => 'rotated-stats-fixture',
        'plugins' => ['domain' => 'shop.example.test', 'token' => ANALYTICS_CREDENTIALS_INPUT['plugins_token']],
    ])->and($credentials->forSite('other.example.test', true)['plugins']['token'])->toBe('other-site-fixture');

    $this->deleteJson(ANALYTICS_CREDENTIALS_URL)->assertOk()->assertJsonPath('data.configured', false);
    expect(Setting::query()->where('key', 'like', 'analytics.%')->count())->toBe(4)
        ->and(Operation::query()->count())->toBe(0);
});

it('encrypts legacy plaintext settings when written again', function (): void {
    $repository = app(SettingRepository::class);
    $scope = new SettingScope(SettingScopeType::Gateway);

    $legacy = [
        'analytics.management_email' => ANALYTICS_CREDENTIALS_INPUT['management_email'],
        'analytics.management_password' => ANALYTICS_CREDENTIALS_INPUT['management_password'],
        'analytics.plugins.shop.example.test' => ANALYTICS_CREDENTIALS_INPUT['plugins_token'],
    ];
    foreach ($legacy as $key => $value) {
        expect($repository->put($scope, $key, $value)->is_secret)->toBeFalse();
    }

    $this->putJson(ANALYTICS_CREDENTIALS_URL, ANALYTICS_CREDENTIALS_INPUT)->assertOk();

    foreach ($legacy as $key => $value) {
        $setting = Setting::query()->where('key', $key)->sole();
        expect($setting->is_secret)->toBeTrue()
            ->and($setting->value)->not->toBe($value)
            ->and($repository->get($scope, $key))->toBe($value);
    }
});

it('writes the Gateway-scoped settings selected and decrypted by the Rust verifier', function (): void {
    $this->putJson(ANALYTICS_CREDENTIALS_URL, ANALYTICS_CREDENTIALS_INPUT)->assertOk();

    $source = file_get_contents(base_path('../gateway-rust/src/families/core_ops/analytics_enable.rs'));
    expect($source)->toBeString()
        ->toContain("scope_type='gateway' and scope_id=0 and key=? and is_secret=1", 'laravel::crypt::decrypt_string');
    preg_match_all('/\bsetting\("([^"]+)", (?:true|false)\)\.await\?/', $source, $reads);
    expect($reads[1])->toEqualCanonicalizing([
        'analytics.stats_api_key',
        'analytics.management_email',
        'analytics.management_password',
    ]);
    foreach ($reads[1] as $key) {
        expect(Setting::query()->where([
            'key' => $key, 'scope_type' => 'gateway', 'scope_id' => 0, 'is_secret' => true,
        ])->exists())->toBeTrue();
    }
});

it('refuses invalid credential updates before writing any setting', function (array $input, string $field): void {
    $this->call('PUT', ANALYTICS_CREDENTIALS_URL, server: [
        'CONTENT_TYPE' => 'application/json', 'HTTP_ACCEPT' => 'application/json',
    ], content: json_encode((object) $input, JSON_THROW_ON_ERROR))
        ->assertUnprocessable()->assertJsonPath('error.code', 'validation.failed')
        ->assertJsonStructure(['error' => ['details' => [$field]]]);
    expect(Setting::query()->where('key', 'like', 'analytics.%')->exists())->toBeFalse();
})->with([
    'empty' => [[], 'body'],
    'explicit null' => [['api_key' => null], 'api_key'],
    'invalid email' => [['management_email' => 'no-mailbox'], 'management_email'],
    'empty password' => [['management_password' => ''], 'management_password'],
    'token without domain' => [['api_key' => 'valid-stats-secret', 'plugins_token' => 'fixture'], 'plugins_domain'],
    'domain without token' => [['plugins_domain' => 'shop.example.test'], 'plugins_token'],
    'URL for domain' => [['plugins_domain' => 'https://shop.example.test/path', 'plugins_token' => 'fixture'], 'plugins_domain'],
    'IP for domain' => [['plugins_domain' => '192.0.2.1', 'plugins_token' => 'fixture'], 'plugins_domain'],
    'invalid DNS label' => [['plugins_domain' => '-shop.example.test', 'plugins_token' => 'fixture'], 'plugins_domain'],
    'token with whitespace' => [['plugins_domain' => 'shop.example.test', 'plugins_token' => 'bad token'], 'plugins_token'],
]);

it('keeps credential input out of HTTP and MCP replies, Activity and logs', function (): void {
    config(['app.url' => 'https://gateway.orbit']);
    $logs = [];
    Log::listen(static function (MessageLogged $entry) use (&$logs): void {
        $logs[] = [$entry->message, $entry->context];
    });
    DB::enableQueryLog();

    $http = $this->putJson(ANALYTICS_CREDENTIALS_URL, ANALYTICS_CREDENTIALS_INPUT)->assertOk()
        ->assertJsonPath('data', ['configured' => true, 'driver' => 'plausible_ce']);
    $refusal = $this->putJson(ANALYTICS_CREDENTIALS_URL, ANALYTICS_CREDENTIALS_INPUT + [
        'unsupported' => ANALYTICS_CREDENTIALS_INPUT['management_password'],
    ])->assertUnprocessable();
    $mcp = $this->postJson('https://gateway.orbit/mcp', [
        'jsonrpc' => '2.0',
        'id' => 1,
        'method' => 'tools/call',
        'params' => [
            'name' => 'analytics-credentials-set',
            'arguments' => ['management_password' => ANALYTICS_CREDENTIALS_INPUT['management_password']],
        ],
    ])->assertOk()->assertJsonMissingPath('error')->assertJsonPath('result.isError', false);
    $activities = Activity::query()->where('command', 'analytics:credentials:set')->get();
    expect($activities)->toHaveCount(3);
    foreach ($activities as $activity) {
        expect($activity->properties?->get('input'))->toBe([]);
    }

    $output = json_encode([
        $http->json(), $refusal->json(), $mcp->json(), $activities, $logs, DB::getQueryLog(),
    ], JSON_THROW_ON_ERROR);
    DB::disableQueryLog();
    foreach (array_diff_key(ANALYTICS_CREDENTIALS_INPUT, ['plugins_domain' => true]) as $value) {
        expect($output)->not->toContain(trim($value));
    }
});
