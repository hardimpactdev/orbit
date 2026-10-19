<?php

declare(strict_types=1);

use App\Actions\Fleet\MergeNightlyRecipePullRequestsAction;
use App\Domain\Releases\ReleaseAlertNotifier;
use App\Infrastructure\MachineSoftware\RecipeArtifactsBump;
use App\Infrastructure\MachineSoftware\RecipeLoader;
use App\Jobs\MaintainMachineRecipe;
use Illuminate\Http\Client\Request;
use Illuminate\Support\Facades\Http;
use Tests\Feature\GitHub\GitHubTestSupport;
use Tests\Support\Fleet\FleetFixtures;
use Tests\Support\Fleet\RecordingReleaseAlertNotifier;
use Tests\Support\TaskVmSettingsBuilder;

/** @return array<string, mixed> */
function nightlyMergeEvidence(): array
{
    $before = file_get_contents(resource_path('machine-software/recipe.json'));
    $document = json_decode($before, true, flags: JSON_THROW_ON_ERROR);
    $snapshot = $document['ubuntu']['snapshot'];
    $release = $document['ubuntu']['release'];
    $date = new DateTimeImmutable($snapshot)->modify('+1 day');
    $next = $date->format('Ymd\THis\Z');
    $after = str_replace($snapshot, $next, $before);
    $bot = ['id' => 4243, 'login' => 'orbit-acme[bot]', 'type' => 'Bot'];
    $sha = str_repeat('b', 40);
    $pr = ['number' => 99, 'html_url' => 'https://github.com/nckrtl/orbit/pull/99', 'title' => 'Nightly snapshot',
        'state' => 'open', 'draft' => false, 'user' => $bot, 'commits' => 1, 'changed_files' => 1, 'additions' => 1, 'deletions' => 1,
        'head' => ['ref' => 'nightly/recipe-'.$date->format('Ymd'), 'sha' => $sha, 'repo' => ['full_name' => 'nckrtl/orbit']],
        'base' => ['ref' => 'main', 'repo' => ['full_name' => 'nckrtl/orbit']]];

    return ['pr' => $pr, 'final' => $pr, 'commits' => [['sha' => $sha, 'author' => $bot, 'committer' => ['login' => 'web-flow', 'type' => 'User'], 'commit' => ['committer' => ['name' => 'GitHub', 'email' => 'noreply@github.com'], 'verification' => ['verified' => true, 'reason' => 'valid']], 'parents' => [['sha' => str_repeat('a', 40)]]]],
        'files' => [['filename' => 'apps/gateway/resources/machine-software/recipe.json', 'status' => 'modified', 'additions' => 1, 'deletions' => 1, 'changes' => 2,
            'patch' => "@@ -2,6 +2,6 @@\n     \"ubuntu\": {\n         \"release\": \"{$release}\",\n-        \"snapshot\": \"{$snapshot}\"\n+        \"snapshot\": \"{$next}\"\n     },"]],
        'before' => $before, 'after' => $after,
        'runs' => [['name' => 'Required checks', 'status' => 'completed', 'conclusion' => 'success', 'head_sha' => $sha, 'app' => ['slug' => 'github-actions']]],
        'merge_status' => 200,
    ];
}

function nightlyMergeHttp(array $evidence): RecordingReleaseAlertNotifier
{
    FleetFixtures::inPlace();
    FleetFixtures::adopt(FleetFixtures::Commit);
    GitHubTestSupport::storeApp();
    config(['orbit.cli_releases.repository' => 'https://github.com/nckrtl/orbit', 'orbit.gateway_releases.check' => 'Required checks']);
    $alerts = new RecordingReleaseAlertNotifier;
    app()->instance(ReleaseAlertNotifier::class, $alerts);
    Http::preventStrayRequests();
    $base = 'https://api.github.com/repos/nckrtl/orbit';
    Http::fake([
        $base.'/installation' => Http::response(['id' => 33]),
        'https://api.github.com/app/installations/33/access_tokens' => Http::response(['token' => 'ghs_nightly_merge']),
        $base.'/pulls?*' => Http::response([$evidence['pr']]),
        $base.'/pulls/99' => Http::sequence()->push($evidence['pr'])->push($evidence['final']),
        $base.'/pulls/99/commits?*' => Http::response($evidence['commits']),
        $base.'/pulls/99/files?*' => Http::response($evidence['files']),
        $base.'/commits/'.str_repeat('b', 40).'/check-runs?*' => Http::response(['total_count' => count($evidence['runs']), 'check_runs' => $evidence['runs']]),
        $base.'/contents/apps/gateway/resources/machine-software/recipe.json*' => static fn (Request $request) => Http::response([
            'content' => base64_encode(str_contains($request->url(), 'ref='.str_repeat('a', 40)) ? $evidence['before'] : $evidence['after']),
        ]),
        $base.'/pulls/99/merge' => Http::response(['merged' => $evidence['merge_status'] === 200, 'sha' => str_repeat('c', 40), 'message' => 'Merge verdict'], $evidence['merge_status']),
    ]);

    return $alerts;
}

it('verifies a signed date-only commit independently of the serving tool catalog', function (): void {
    $evidence = nightlyMergeEvidence();
    foreach (['before', 'after'] as $field) {
        $evidence[$field] = preg_replace('/^            "lock_sha256":.*\n/m', '', $evidence[$field]);
    }
    nightlyMergeHttp($evidence);

    app(MergeNightlyRecipePullRequestsAction::class)->execute();

    Http::assertSent(fn (Request $request): bool => str_ends_with($request->url(), '/merge'));
});

it('verifies the live patch and merges with the expected SHA from the per-minute maintenance job', function (): void {
    $alerts = nightlyMergeHttp(nightlyMergeEvidence());
    TaskVmSettingsBuilder::bind(['hosts' => []]);

    app()->call([new MaintainMachineRecipe, 'handle']);

    Http::assertSent(static fn (Request $request): bool => str_contains($request->url(), '/pulls/99/files?'));
    Http::assertSent(static fn (Request $request): bool => str_contains($request->url(), '/pulls/99/commits?'));
    Http::assertSent(static fn (Request $request): bool => $request->method() === 'PUT' && str_ends_with($request->url(), '/pulls/99/merge')
        && $request->data() === ['sha' => str_repeat('b', 40), 'merge_method' => 'merge']
        && $request->hasHeader('Authorization', 'Bearer ghs_nightly_merge'));
    expect($alerts->alerts)->toBe([]);
});

it('waits for genuine green Required checks on this exact head', function (string $case): void {
    $evidence = nightlyMergeEvidence();
    match ($case) {
        'pending' => $evidence['runs'][0]['status'] = 'in_progress',
        'failed' => $evidence['runs'][0]['conclusion'] = 'failure',
        'wrong head' => $evidence['runs'][0]['head_sha'] = str_repeat('d', 40),
        'wrong check App' => $evidence['runs'][0]['app']['slug'] = 'other-app',
        'missing' => $evidence['runs'] = [],
    };
    $alerts = nightlyMergeHttp($evidence);

    app(MergeNightlyRecipePullRequestsAction::class)->execute();

    Http::assertNotSent(static fn (Request $request): bool => str_ends_with($request->url(), '/merge') || str_contains($request->url(), '/files?'));
    expect($alerts->alerts)->toBe([]);
})->with(['pending', 'failed', 'wrong head', 'wrong check App', 'missing']);

it('blocks and alerts for any author commit file or snapshot evidence outside the narrow nightly change', function (string $case): void {
    $evidence = nightlyMergeEvidence();
    $recipe = new RecipeLoader()->decode($evidence['after']);
    $wrongSnapshot = new DateTimeImmutable($recipe->snapshot)->modify('+1 day')->format('Ymd\THis\Z');
    $curl = $recipe->tools['curl']->version;
    match ($case) {
        'human PR author' => $evidence['pr']['user'] = ['id' => 42, 'login' => 'nick', 'type' => 'User'],
        'other App' => $evidence['pr']['user']['login'] = 'other[bot]',
        'extra commit count' => $evidence['pr']['commits'] = 2,
        'extra commit response' => $evidence['commits'][] = $evidence['commits'][0],
        'human commit author' => $evidence['commits'][0]['author']['login'] = 'nick',
        'human committer' => $evidence['commits'][0]['committer']['login'] = 'nick',
        'unsigned commit' => $evidence['commits'][0]['commit']['verification']['verified'] = false,
        'missing signature' => $evidence['commits'][0]['commit']['verification'] = null,
        'invalid signature' => $evidence['commits'][0]['commit']['verification']['reason'] = 'invalid',
        'wrong author type' => $evidence['commits'][0]['author']['type'] = 'User',
        'wrong committer type' => $evidence['commits'][0]['committer']['type'] = 'Bot',
        'wrong commit head' => $evidence['commits'][0]['sha'] = str_repeat('d', 40),
        'merge commit' => $evidence['commits'][0]['parents'][] = ['sha' => str_repeat('d', 40)],
        'extra file count' => $evidence['pr']['changed_files'] = 2,
        'extra file response' => $evidence['files'][] = $evidence['files'][0],
        'wrong file' => $evidence['files'][0]['filename'] = 'composer.json',
        'renamed file' => $evidence['files'][0]['status'] = 'renamed',
        'missing patch' => $evidence['files'][0]['patch'] = null,
        'extra patch line' => $evidence['files'][0]['patch'] .= "\n+extra",
        'wrong snapshot date' => $evidence['after'] = str_replace($recipe->snapshot, $wrongSnapshot, $evidence['after']),
        'hidden tool edit' => $evidence['after'] = str_replace('"version": "'.$curl.'"', '"version": "'.$curl.'.changed"', $evidence['after']),
        'head changed at merge' => $evidence['final']['head']['sha'] = str_repeat('d', 40),
        'extra commit at merge' => $evidence['final']['commits'] = 2,
        'wrong base' => $evidence['pr']['base']['ref'] = 'other',
        'fork' => $evidence['pr']['head']['repo']['full_name'] = 'other/orbit',
    };
    $alerts = nightlyMergeHttp($evidence);

    app(MergeNightlyRecipePullRequestsAction::class)->execute();

    Http::assertNotSent(static fn (Request $request): bool => str_ends_with($request->url(), '/merge'));
    expect($alerts->alerts)->toHaveCount(1);
    expect($alerts->alerts[0]->summary)->toContain('pull/99', 'blocked:');
})->with(['human PR author', 'other App', 'extra commit count', 'extra commit response', 'human commit author', 'human committer', 'unsigned commit', 'missing signature', 'invalid signature', 'wrong author type', 'wrong committer type', 'wrong commit head', 'merge commit',
    'extra file count', 'extra file response', 'wrong file', 'renamed file', 'missing patch', 'extra patch line', 'wrong snapshot date', 'hidden tool edit',
    'head changed at merge', 'extra commit at merge', 'wrong base', 'fork']);

it('raises the existing alert when GitHub refuses the expected-SHA merge', function (): void {
    $evidence = nightlyMergeEvidence();
    $evidence['merge_status'] = 409;
    $alerts = nightlyMergeHttp($evidence);

    app(MergeNightlyRecipePullRequestsAction::class)->execute();

    Http::assertSent(static fn (Request $request): bool => str_ends_with($request->url(), '/merge') && $request['sha'] === str_repeat('b', 40));
    expect($alerts->alerts[0]->summary)->toContain('refused the expected-head merge');
});

it('ignores task-group PRs and does not mint merge requests for them', function (): void {
    $evidence = nightlyMergeEvidence();
    $evidence['pr']['head']['ref'] = 'task-84';
    nightlyMergeHttp($evidence);

    app(MergeNightlyRecipePullRequestsAction::class)->execute();

    Http::assertNotSent(static fn (Request $request): bool => str_contains($request->url(), '/pulls/99'));
});

function nightlyArtifactEvidence(string $provider = 'incus'): array
{
    $evidence = nightlyMergeEvidence();
    $document = json_decode($evidence['before'], true, flags: JSON_THROW_ON_ERROR);
    if (in_array($provider, ['incus', 'both'], true)) {
        foreach (RecipeLoader::IncusPackages as $name) {
            $pin = &$document['tools'][$name];
            $next = preg_replace_callback('/[0-9]+$/', static fn (array $match): string => (string) ((int) $match[0] + 1), $pin['version']);
            foreach ($pin['artifacts'] as &$artifact) {
                $artifact['url'] = str_replace($pin['version'], $next, $artifact['url']);
                $artifact['version'] = str_replace($pin['version'], $next, $artifact['version']);
                $artifact['sha256'] = str_repeat('d', 64);
            }
            unset($artifact);
            $pin['version'] = $next;
            unset($pin);
        }
    }
    if (in_array($provider, ['sury', 'both'], true)) {
        $current = new RecipeLoader()->load()->php('8.5')->phpVersion;
        $next = preg_replace_callback('/[0-9]+$/', static fn (array $match): string => (string) ((int) $match[0] + 1), $current);
        foreach ($document['tools'] as &$pin) {
            if ($pin['source'] !== 'artifact' || ! str_starts_with($pin['version'], $current.'-')) {
                continue;
            }
            $pin['version'] = str_replace($current.'-', $next.'-', $pin['version']);
            foreach ($pin['artifacts'] as &$artifact) {
                $artifact['url'] = str_replace($current.'-', $next.'-', $artifact['url']);
                $artifact['sha256'] = str_repeat('d', 64);
            }
            unset($artifact);
        }
        unset($pin);
    }
    $evidence['after'] = json_encode($document, JSON_PRETTY_PRINT | JSON_UNESCAPED_SLASHES | JSON_THROW_ON_ERROR)."\n";
    $evidence['pr']['head']['ref'] = 'nightly/artifacts-'.new RecipeArtifactsBump()->fingerprint($evidence['after']);
    $evidence['pr']['additions'] = $evidence['pr']['deletions'] = 20;
    $evidence['final'] = $evidence['pr'];
    $evidence['files'][0]['additions'] = $evidence['files'][0]['deletions'] = 20;
    $evidence['files'][0]['changes'] = 40;

    return $evidence;
}

function authenticatedArtifactBump(string $updated): void
{
    app()->instance(RecipeArtifactsBump::class, new class($updated) extends RecipeArtifactsBump
    {
        public function __construct(private readonly string $updated) {}

        public function indexes(string $recipe): string
        {
            return $this->updated;
        }
    });
}

it('merges signed Sury and Incus updates under one authenticated artifact policy', function (string $provider): void {
    $evidence = nightlyArtifactEvidence($provider);
    $alerts = nightlyMergeHttp($evidence);
    authenticatedArtifactBump($evidence['after']);

    app(MergeNightlyRecipePullRequestsAction::class)->execute();

    Http::assertSent(fn (Request $request): bool => str_ends_with($request->url(), '/merge') && $request['sha'] === str_repeat('b', 40));
    expect($alerts->alerts)->toBe([]);
})->with(['incus', 'sury', 'both']);

it('blocks artifact PRs with edits outside signed pins or mismatching authenticated results', function (string $case): void {
    $evidence = nightlyArtifactEvidence();
    $authenticated = $evidence['after'];
    $document = json_decode($evidence['after'], true, flags: JSON_THROW_ON_ERROR);
    match ($case) {
        'snapshot' => $document['ubuntu']['snapshot'] = '20261020T000000Z',
        'role' => $document['roles']['operator'][] = 'rust',
        'git' => $document['tools']['git']['artifacts']['amd64']['sha256'] = str_repeat('e', 64),
        'wrong branch' => $evidence['pr']['head']['ref'] = 'nightly/artifacts-'.str_repeat('0', 12),
        'unsigned commit' => $evidence['commits'][0]['commit']['verification']['verified'] = false,
        'human author' => $evidence['pr']['user']['login'] = 'nick',
        'extra commit' => $evidence['commits'][] = $evidence['commits'][0],
        'extra file' => $evidence['files'][] = $evidence['files'][0],
        'changed head' => $evidence['final']['head']['sha'] = str_repeat('c', 40),
    };
    if (in_array($case, ['snapshot', 'role', 'git'], true)) {
        $evidence['after'] = json_encode($document, JSON_PRETTY_PRINT | JSON_UNESCAPED_SLASHES | JSON_THROW_ON_ERROR)."\n";
        $evidence['pr']['head']['ref'] = 'nightly/artifacts-'.new RecipeArtifactsBump()->fingerprint($evidence['after']);
        $evidence['final'] = $evidence['pr'];
    }
    $alerts = nightlyMergeHttp($evidence);
    authenticatedArtifactBump($authenticated);

    app(MergeNightlyRecipePullRequestsAction::class)->execute();

    Http::assertNotSent(fn (Request $request): bool => str_ends_with($request->url(), '/merge'));
    expect($alerts->alerts)->toHaveCount(1);
})->with(['snapshot', 'role', 'git', 'wrong branch', 'unsigned commit', 'human author', 'extra commit', 'extra file', 'changed head']);

it('closes a superseded authenticated artifact PR even when runner checks are red', function (): void {
    $evidence = nightlyArtifactEvidence();
    $evidence['runs'][0]['conclusion'] = 'failure';
    $alerts = nightlyMergeHttp($evidence);
    authenticatedArtifactBump($evidence['before']);
    Http::fake(['https://api.github.com/repos/nckrtl/orbit/pulls/99' => Http::response($evidence['pr'])]);

    app(MergeNightlyRecipePullRequestsAction::class)->execute();

    Http::assertSent(fn (Request $request): bool => $request->method() === 'PATCH' && $request['state'] === 'closed');
    Http::assertNotSent(fn (Request $request): bool => str_ends_with($request->url(), '/merge'));
    expect($alerts->alerts)->toBe([]);
});

it('reuses index proof and cools down failed proofs for one hour', function (bool $fail): void {
    $evidence = nightlyArtifactEvidence();
    $evidence['runs'][0]['conclusion'] = 'failure';
    nightlyMergeHttp($evidence);
    Http::fake(['https://api.github.com/repos/nckrtl/orbit/pulls/99' => Http::response($evidence['pr'])]);
    $updater = new class($evidence['after'], $fail) extends RecipeArtifactsBump
    {
        public int $calls = 0;

        public function __construct(private readonly string $updated, private readonly bool $fail) {}

        public function indexes(string $recipe): string
        {
            $this->calls++;
            if ($this->fail) {
                throw new RuntimeException('Upstream is between builds.');
            }

            return $this->updated;
        }
    };
    app()->instance(RecipeArtifactsBump::class, $updater);
    $action = app(MergeNightlyRecipePullRequestsAction::class);

    $action->execute();
    $action->execute();
    expect($updater->calls)->toBe(1);
    $this->travel(61)->minutes();
    $action->execute();
    expect($updater->calls)->toBe(2);
    Http::assertNotSent(fn (Request $request): bool => str_ends_with($request->url(), '/merge') || $request->method() === 'PATCH');
})->with([false, true]);
