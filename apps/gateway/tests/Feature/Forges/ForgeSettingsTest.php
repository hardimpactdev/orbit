<?php

declare(strict_types=1);

use App\Domain\Forges\ForgeSettings;
use App\Domain\Forges\ForgeUrls;
use App\Domain\GatewayReleases\GatewayReleaseLayout;
use App\Domain\GitHub\GitHubAppCredentials;
use App\Domain\GitHub\GitHubTokenGrant;
use App\Domain\Processes\Artifacts\GithubReleases;
use App\Infrastructure\GatewayReleases\GatewayReleaseLock;
use App\Infrastructure\GitHub\HttpGitHubApi;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;
use Illuminate\Support\Facades\Http;

uses(LazilyRefreshDatabase::class);

beforeEach(fn () => ForgeUrls::flush());
afterEach(function (): void {
    ForgeUrls::flush();
    // Each plain-checkout write leaves a private backup in storage; these hold only the fixture env.
    array_map(unlink(...), glob(storage_path('app/env-backups/.env.before-swamp-*')) ?: []);
});

/** A plain-checkout Gateway (as a nested fleet's) whose own `.env` holds `$contents`; the layout and lock point at it. */
function forgeCheckout(string $contents = "APP_NAME=Orbit\nAPP_KEY=base64:keep\n", int $mode = 0600): string
{
    $base = sys_get_temp_dir().'/orbit-forges-'.bin2hex(random_bytes(4));
    mkdir($base.'/orbit/apps/gateway', 0700, true);
    $path = $base.'/orbit/apps/gateway/.env';
    file_put_contents($path, $contents);
    chmod($path, $mode);
    app()->instance(GatewayReleaseLayout::class, new GatewayReleaseLayout($base.'/orbit/apps/gateway'));
    app()->instance(GatewayReleaseLock::class, new GatewayReleaseLock($base.'/release.lock'));

    return $path;
}

it('accepts only bare https origins, and plain http on loopback', function (string $origin, bool $valid): void {
    expect(ForgeUrls::valid($origin))->toBe($valid);
})->with([
    // The same table as apps/gateway-rust/src/forge_urls.rs.
    ['https://api.github.com', true],
    ['https://packagist.org', true],
    ['https://registry.npmjs.org:8443', true],
    ['https://127.0.0.1:9443', true],
    ['http://127.0.0.1:18080', true],
    ['http://127.10.0.254', true],
    ['http://[::1]:8080', true],
    ['http://localhost', false],
    ['http://127.0.0.256', false],
    ['http://127.0.0.01', false],
    ['http://127.0.0', false],
    ['https://[::1]', false],
    ['http://api.github.com', false],
    ['http://10.0.0.1:80', false],
    ['https://api.github.com/', false],
    ['https://api.github.com/api/v3', false],
    ['https://api.github.com?x=1', false],
    ['https://api.github.com#x', false],
    ['https://user@api.github.com', false],
    ['https://API.github.com', false],
    ['https://-api.github.com', false],
    ['https://api..github.com', false],
    ['https://api.github.com:0', false],
    ['https://api.github.com:065', false],
    ['https://api.github.com:65536', false],
    ['https://api.github.com:', false],
    ['https://', false],
    ['ftp://api.github.com', false],
    ['', false],
]);

it('uses the public services when the env file names none or does not exist', function (): void {
    expect(ForgeUrls::origins())->toBe(ForgeUrls::Defaults)
        ->and(ForgeUrls::overrides())->toBe([]);

    forgeCheckout("APP_NAME=Orbit\nORBIT_NPM_REGISTRY_URL=https://npm.example.test\n");
    expect(ForgeUrls::github())->toBe('https://api.github.com')
        ->and(ForgeUrls::packagist())->toBe('https://packagist.org')
        ->and(ForgeUrls::npmRegistry())->toBe('https://npm.example.test')
        ->and(ForgeUrls::overrides())->toBe(['ORBIT_NPM_REGISTRY_URL' => 'https://npm.example.test']);
});

it('fails closed on an invalid or repeated origin, or a file others may write', function (string $contents, int $mode): void {
    forgeCheckout($contents, $mode);

    expect(fn (): string => ForgeUrls::github())->toThrow(RuntimeException::class, 'The forge origins in the Gateway env are unreadable');
})->with([
    'plain http off loopback' => ["ORBIT_GITHUB_API_URL=http://api.github.com\n", 0600],
    'empty' => ["ORBIT_PACKAGIST_URL=\n", 0600],
    'repeated' => ["ORBIT_GITHUB_API_URL=https://a.test\nexport ORBIT_GITHUB_API_URL=https://a.test\n", 0600],
    'group writable' => ["APP_NAME=Orbit\n", 0620],
    'world writable' => ["APP_NAME=Orbit\n", 0602],
]);

it('sends PHP GitHub calls to the origin the live env file names, with no configuration change', function (): void {
    $path = forgeCheckout();
    Http::preventStrayRequests();
    Http::fake([
        'http://127.0.0.1:18080/repos/orbit/tool/releases/latest' => Http::response(['tag_name' => 'v1.2.3', 'draft' => false, 'prerelease' => false]),
        'http://127.0.0.1:18080/repos/orbit/tool/installation' => Http::response(['id' => 7]),
        'http://127.0.0.1:18080/app/installations/7/access_tokens' => Http::response(['token' => 'stub_token',
            'expires_at' => now()->addHour()->format('Y-m-d\TH:i:s\Z'), 'permissions' => ['contents' => 'read'],
            'repository_selection' => 'selected', 'repositories' => [['name' => 'tool', 'full_name' => 'orbit/tool']]], 201),
        'http://127.0.0.1:18080/installation/repositories*' => Http::response(['total_count' => 1, 'repositories' => [['full_name' => 'orbit/tool']]]),
    ]);
    openssl_pkey_export(openssl_pkey_new(['private_key_bits' => 2048]), $pem);
    $credentials = new GitHubAppCredentials(4242, 'orbit-test', 'Orbit', 'orbit', 'organization', 'https://github.com/apps/orbit-test', $pem);

    // The setter's write is the only change: no config() call, no cache rebuild.
    app(ForgeSettings::class)->set(['ORBIT_GITHUB_API_URL' => 'http://127.0.0.1:18080']);

    expect(file_get_contents($path))->toEndWith("\nORBIT_GITHUB_API_URL=http://127.0.0.1:18080\n")
        ->and(app(GithubReleases::class)->latest('orbit/tool'))->toBe('1.2.3')
        ->and(app(HttpGitHubApi::class)->scopedRepositoryToken($credentials, GitHubTokenGrant::from(['repository' => 'orbit/tool',
            'permissions' => ['contents' => 'read']]))->reveal())->toBe('stub_token');
    Http::assertSent(fn ($request): bool => $request->url() === 'http://127.0.0.1:18080/app/installations/7/access_tokens'
        && str_starts_with($request->header('Authorization')[0] ?? '', 'Bearer '));
});

it('accepts GitHub links only from the configured scheme, host and port', function (): void {
    forgeCheckout("ORBIT_GITHUB_API_URL=http://127.0.0.1:18080\n");

    expect(ForgeUrls::isGitHubUrl('http://127.0.0.1:18080/repos/orbit/tool/pulls/1/reviews?per_page=100&page=2'))->toBeTrue()
        ->and(ForgeUrls::isGitHubUrl('https://api.github.com/repos/orbit/tool/pulls/1/reviews?page=2'))->toBeFalse()
        ->and(ForgeUrls::isGitHubUrl('http://127.0.0.1:18081/repos/orbit/tool'))->toBeFalse()
        ->and(ForgeUrls::isGitHubUrl('http://user@127.0.0.1:18080/repos/orbit/tool'))->toBeFalse()
        ->and(ForgeUrls::isGitHubUrl('http://127.0.0.1:18080/repos/orbit/tool#x'))->toBeFalse();
});

it('writes only the forge settings to a plain checkout env and resets them', function (): void {
    $path = forgeCheckout("APP_NAME=Orbit\nORBIT_GITHUB_API_URL=https://api.github.com\nAPP_KEY=base64:keep\n");

    $backup = app(ForgeSettings::class)->set(['ORBIT_GITHUB_API_URL' => 'http://127.0.0.1:18080', 'ORBIT_PACKAGIST_URL' => 'http://127.0.0.1:18081']);

    expect(file_get_contents($path))->toBe("APP_NAME=Orbit\nORBIT_GITHUB_API_URL=http://127.0.0.1:18080\nAPP_KEY=base64:keep\nORBIT_PACKAGIST_URL=http://127.0.0.1:18081\n")
        ->and(fileperms($path) & 0777)->toBe(0600)
        ->and(file_get_contents($backup))->toBe("APP_NAME=Orbit\nORBIT_GITHUB_API_URL=https://api.github.com\nAPP_KEY=base64:keep\n")
        // A plain checkout's folder is a Git workspace: the backup, which holds the env's secrets, goes to storage.
        ->and(dirname($backup))->toBe(storage_path('app/env-backups'))
        ->and(fileperms(dirname($backup)) & 0777)->toBe(0700)
        ->and(fileperms($backup) & 0777)->toBe(0600)
        ->and(glob(dirname($path).'/.env.before-swamp-*'))->toBe([])
        ->and(ForgeUrls::overrides())->toBe(['ORBIT_GITHUB_API_URL' => 'http://127.0.0.1:18080', 'ORBIT_PACKAGIST_URL' => 'http://127.0.0.1:18081']);

    app(ForgeSettings::class)->reset();

    expect(file_get_contents($path))->toBe("APP_NAME=Orbit\nORBIT_GITHUB_API_URL=https://api.github.com\nAPP_KEY=base64:keep\n"
        ."ORBIT_PACKAGIST_URL=https://packagist.org\nORBIT_NPM_REGISTRY_URL=https://registry.npmjs.org\n")
        ->and(ForgeUrls::overrides())->toBe([]);
});

it('rewrites a bind-mounted env in place when rename(2) answers EBUSY, and readers see each write', function (): void {
    $path = forgeCheckout("APP_NAME=Orbit\nAPP_KEY=base64:keep\n");
    $inode = fileinode($path);
    $settings = new ForgeSettings(app(GatewayReleaseLayout::class), app(GatewayReleaseLock::class), static fn (): string => 'busy');

    $backup = $settings->set(['ORBIT_GITHUB_API_URL' => 'http://127.0.0.1:18080']);
    expect(ForgeUrls::github())->toBe('http://127.0.0.1:18080');
    // The same size and inode within the same second: the reader still sees the new text.
    $settings->set(['ORBIT_GITHUB_API_URL' => 'http://127.0.0.1:18081']);

    clearstatcache();
    expect(fileinode($path))->toBe($inode)
        ->and(fileperms($path) & 0777)->toBe(0600)
        ->and(file_get_contents($path))->toBe("APP_NAME=Orbit\nAPP_KEY=base64:keep\nORBIT_GITHUB_API_URL=http://127.0.0.1:18081\n")
        ->and(file_get_contents($backup))->toBe("APP_NAME=Orbit\nAPP_KEY=base64:keep\n")
        ->and(dirname($backup))->toBe(storage_path('app/env-backups'))
        ->and(glob(dirname($path).'/.env.before-swamp-*'))->toBe([])
        ->and(glob(dirname($path).'/.gateway.env.swamp-*'))->toBe([])
        ->and(ForgeUrls::github())->toBe('http://127.0.0.1:18081');
});

it('changes nothing when rename(2) fails for another reason', function (): void {
    $path = forgeCheckout();
    $settings = new ForgeSettings(app(GatewayReleaseLayout::class), app(GatewayReleaseLock::class), static fn (): string => 'failed');

    expect(fn (): string => $settings->set(['ORBIT_GITHUB_API_URL' => 'http://127.0.0.1:18080']))->toThrow(RuntimeException::class, 'Cannot publish the host settings.')
        ->and(file_get_contents($path))->toBe("APP_NAME=Orbit\nAPP_KEY=base64:keep\n")
        ->and(glob(dirname($path).'/.gateway.env.swamp-*'))->toBe([]);
});

it('refuses an invalid origin or an unknown setting and leaves the env as it was', function (array $origins, string $message): void {
    $path = forgeCheckout();

    expect(fn (): string => app(ForgeSettings::class)->set($origins))->toThrow(InvalidArgumentException::class, $message)
        ->and(file_get_contents($path))->toBe("APP_NAME=Orbit\nAPP_KEY=base64:keep\n");
})->with([
    [['ORBIT_GITHUB_API_URL' => 'http://10.0.0.5:8080'], 'ORBIT_GITHUB_API_URL must be an https origin'],
    [['ORBIT_GITHUB_API_URL' => "https://a.test\nAPP_KEY=x"], 'ORBIT_GITHUB_API_URL must be an https origin'],
    [['APP_KEY' => 'https://a.test'], 'APP_KEY is not a forge setting'],
    [[], 'Name at least one origin'],
]);

it('shows, sets and resets the origins from the command line', function (): void {
    $path = forgeCheckout();

    $this->artisan('gateway:forges')
        ->expectsOutput('{"settings":{"ORBIT_GITHUB_API_URL":"https://api.github.com","ORBIT_PACKAGIST_URL":"https://packagist.org","ORBIT_NPM_REGISTRY_URL":"https://registry.npmjs.org"}}')
        ->assertSuccessful();
    $this->artisan('gateway:forges', ['--npm-registry' => 'http://127.0.0.1:4873'])->assertSuccessful();
    expect(file_get_contents($path))->toEndWith("\nORBIT_NPM_REGISTRY_URL=http://127.0.0.1:4873\n");
    $this->artisan('gateway:forges')->expectsOutputToContain('"ORBIT_NPM_REGISTRY_URL":"http://127.0.0.1:4873"')->assertSuccessful();

    $this->artisan('gateway:forges', ['--github-api' => 'http://example.test'])
        ->expectsOutputToContain('must be an https origin')->assertExitCode(2);
    $this->artisan('gateway:forges', ['--reset' => true, '--packagist' => 'https://packagist.org'])
        ->expectsOutput('Pass --reset alone.')->assertExitCode(2);
    $this->artisan('gateway:forges', ['--reset' => true])->assertSuccessful();
    expect(file_get_contents($path))->toBe("APP_NAME=Orbit\nAPP_KEY=base64:keep\nORBIT_NPM_REGISTRY_URL=https://registry.npmjs.org\n"
        ."ORBIT_GITHUB_API_URL=https://api.github.com\nORBIT_PACKAGIST_URL=https://packagist.org\n");
});

it('shows non-default origins in gateway status only to callers that may see the Gateway', function (): void {
    forgeCheckout("ORBIT_GITHUB_API_URL=http://127.0.0.1:18080\n");

    $this->withServerVariables(['REMOTE_ADDR' => '203.0.113.10'])->getJson('/api/v1/gateway/status')->assertOk()
        ->assertJsonPath('data.forge_overrides', null);
});
