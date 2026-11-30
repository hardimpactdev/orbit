<?php

declare(strict_types=1);

use App\Domain\GitHub\GitHubAppCredentials;
use App\Domain\GitHub\GitHubAppStore;
use App\Domain\Instances\InstanceContainer;
use App\Domain\Instances\InstanceGitHubKey;
use App\Domain\Tasks\TaskExtensionState;
use App\Http\Controllers\Api\InstanceGitHubTokenController;
use App\Models\Instance;
use App\Models\InstanceRuntime;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;
use Illuminate\Http\Client\Request;
use Illuminate\Support\Facades\Http;
use Tests\Support\SwampNodeFixture;
use Tests\Support\TaskDoneFixture;

uses(LazilyRefreshDatabase::class);

beforeEach(function (): void {
    SwampNodeFixture::ensure();
    app(TaskExtensionState::class)->enable();
    Http::preventStrayRequests();
    config(['orbit.github_public_read.repository' => 'https://github.com/hardimpactdev/orbit']);
    static $pem = null;
    if ($pem === null) {
        openssl_pkey_export(openssl_pkey_new(['private_key_bits' => 2048]), $pem);
    }
    app(GitHubAppStore::class)->put(new GitHubAppCredentials(4242, 'orbit-nckrtl', 'Orbit', 'nckrtl', 'user',
        'https://github.com/apps/orbit-nckrtl', $pem));
    $this->world = TaskDoneFixture::make(text: false);
    $this->runtime = InstanceRuntime::query()->where('instance_id', $this->world->instance->id)->sole();
});

/** The GitHub key that the container's model environment carries, as its create writes it. */
function githubKeyOf(InstanceRuntime $runtime): string
{
    preg_match('/^ORBIT_GITHUB_KEY=([0-9a-f]{64})$/m', app(InstanceContainer::class)->modelEnvironment($runtime, 'placeholder'), $match);

    return $match[1] ?? throw new LogicException('The model environment holds no GitHub key.');
}

/** GitHub: the public repository, its installation, and a `metadata: read` token on it alone. */
function fakePublicGitHub(bool $public = true): void
{
    Http::fake([
        'api.github.com/repos/hardimpactdev/orbit/installation' => Http::response(['id' => 7]),
        'api.github.com/repos/hardimpactdev/orbit' => Http::response(['full_name' => 'hardimpactdev/orbit', 'private' => ! $public]),
        'api.github.com/app/installations/7/access_tokens' => Http::response(['token' => 'ghs_publicread', 'expires_at' => now()->addHour()->utc()->format('Y-m-d\TH:i:s\Z'),
            'permissions' => ['metadata' => 'read']], 201),
        'api.github.com/installation/repositories*' => Http::response(['total_count' => 1, 'repositories' => [['full_name' => 'hardimpactdev/orbit']]]),
        'api.github.com/installation/token' => Http::response(null, 204),
    ]);
}

it('gives every container, a task copy or not, its own GitHub key beside the copy key, and keeps only the newest key\'s hash', function (): void {
    $copy = app(InstanceContainer::class)->modelEnvironment($this->runtime, 'placeholder');
    $first = githubKeyOf($this->runtime);
    $second = githubKeyOf($this->runtime);
    // The copy key never opens the GitHub route, nor the GitHub key a copy route.
    preg_match('/^ORBIT_COPY_KEY=([0-9a-f]{64})$/m', app(InstanceContainer::class)->modelEnvironment($this->runtime, 'placeholder'), $copyKey);
    $github = githubKeyOf($this->runtime);
    $this->withServerVariables(['REMOTE_ADDR' => '10.44.0.71'])->withToken($github)->getJson('/api/v1/copy/whoami')->assertStatus(401);
    $this->withServerVariables(['REMOTE_ADDR' => '10.44.0.71'])->withToken($copyKey[1])->getJson('/api/v1/github/token')
        ->assertStatus(401)->assertJsonPath('error.code', 'github_token.key_invalid');
    Instance::query()->whereKey($this->world->instance->id)->update(['task_workspace_owner_id' => null]);
    $plain = app(InstanceContainer::class)->modelEnvironment($this->runtime->refresh(), 'placeholder');

    expect($copy)->toContain("ORBIT_GITHUB_API=http://10.253.0.1:8319/orbit/v1/github\n")->toContain('ORBIT_COPY_KEY=')
        ->and($plain)->toContain('ORBIT_GITHUB_KEY=')->toContain("ORBIT_GITHUB_API=http://10.253.0.1:8319/orbit/v1/github\n")->not->toContain('ORBIT_COPY_KEY=')
        ->and($first)->not->toBe($second)
        ->and(InstanceGitHubKey::runtime($second))->toBeNull()
        ->and($this->runtime->toArray())->not->toHaveKey('github_key_hash');
});

it('answers the container\'s own key from its own Node with a metadata-only token on the public repository, minted for that request alone', function (): void {
    fakePublicGitHub();
    $key = githubKeyOf($this->runtime);

    $first = $this->withServerVariables(['REMOTE_ADDR' => '10.44.0.71'])->withToken($key)->getJson('/api/v1/github/token');
    $second = $this->withServerVariables(['REMOTE_ADDR' => '10.44.0.71'])->withToken($key)->getJson('/api/v1/github/token');

    $first->assertOk()->assertJsonPath('data.token', 'ghs_publicread')->assertHeader('Cache-Control', 'no-store, private');
    expect($first->json('data.expires_at'))->toMatch('/\A\d{4}-\d\d-\d\dT\d\d:\d\d:\d\dZ\z/')
        ->and($second->json('data.token'))->toBe('ghs_publicread');
    // A mint for each answer, so no token is shared between holders, each asking only `metadata: read` on the one public repository.
    // The visibility is read once, with the minted token, and remembered: 4 calls, then 3.
    Http::assertSentCount(7);
    // Every call is authenticated: the App's JWT for the mint, the minted token for the visibility. None spends the anonymous budget.
    Http::assertNotSent(static fn (Request $request): bool => ! $request->hasHeader('Authorization'));
    Http::assertSent(static fn (Request $request): bool => $request->method() === 'GET' && str_ends_with($request->url(), '/repos/hardimpactdev/orbit')
        && $request->header('Authorization') === ['Bearer ghs_publicread']);
    expect(count(array_filter(Http::recorded()->all(), static fn (array $pair): bool => str_ends_with($pair[0]->url(), '/access_tokens'))))->toBe(2);
    Http::assertSent(static fn (Request $request): bool => str_ends_with($request->url(), '/app/installations/7/access_tokens')
        && $request->data() === ['repositories' => ['orbit'], 'permissions' => ['metadata' => 'read']]);
});

it('refuses another Node, a wrong key, a private repository and a caller past its hourly limit', function (): void {
    fakePublicGitHub(public: false);
    $key = githubKeyOf($this->runtime);

    $this->withServerVariables(['REMOTE_ADDR' => '10.44.0.99'])->withToken($key)->getJson('/api/v1/github/token')
        ->assertStatus(403)->assertJsonPath('error.code', 'github_token.peer_mismatch');
    $this->withServerVariables(['REMOTE_ADDR' => '10.44.0.71'])->withToken(str_repeat('a', 64))->getJson('/api/v1/github/token')
        ->assertStatus(401)->assertJsonPath('error.code', 'github_token.key_invalid');
    $this->withServerVariables(['REMOTE_ADDR' => '10.44.0.71'])->withToken($key)->getJson('/api/v1/github/token')
        ->assertStatus(503)->assertJsonPath('error.code', 'github_token.unconfigured');
    // The token minted for the check is revoked, and no call went out anonymously.
    Http::assertSent(static fn (Request $request): bool => $request->method() === 'DELETE' && str_ends_with($request->url(), '/installation/token'));
    Http::assertNotSent(static fn (Request $request): bool => ! $request->hasHeader('Authorization'));
    for ($call = 1; $call < InstanceGitHubTokenController::PerHour; $call++) {
        $this->withServerVariables(['REMOTE_ADDR' => '10.44.0.71'])->withToken($key)->getJson('/api/v1/github/token')->assertStatus(503);
    }
    $this->withServerVariables(['REMOTE_ADDR' => '10.44.0.71'])->withToken($key)->getJson('/api/v1/github/token')
        ->assertStatus(429)->assertJsonPath('error.code', 'github_token.rate_limited')->assertHeader('Retry-After');
});
