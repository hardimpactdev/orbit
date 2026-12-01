<?php

declare(strict_types=1);

use App\Documentation\DocsImpact;

// The coverage matcher builds each pattern's expressions once. These tests pin that it decides every pattern and path
// exactly as the matcher before that cache did; the reference functions below are a copy of that matcher.

function coverageMatchReferenceExpand(string $pattern): array
{
    if (preg_match('/\{([^{}]+)\}/', $pattern, $match, PREG_OFFSET_CAPTURE) !== 1) {
        return [$pattern];
    }

    $alternatives = [];
    $before = substr($pattern, 0, $match[0][1]);
    $after = substr($pattern, $match[0][1] + strlen($match[0][0]));
    foreach (explode(',', $match[1][0]) as $choice) {
        foreach (coverageMatchReferenceExpand($before.$choice.$after) as $expanded) {
            $alternatives[] = $expanded;
        }
    }

    return $alternatives;
}

function coverageMatchReferenceMatches(string $path, string $pattern): bool
{
    foreach (coverageMatchReferenceExpand($pattern) as $alternative) {
        $regex = preg_quote($alternative, '#');
        $regex = str_replace(['\\*\\*', '\\*'], ['.*', '[^/]*'], $regex);

        if (preg_match('#^'.$regex.'$#', $path) === 1 || (str_ends_with($alternative, '/**') && str_starts_with($path, substr($alternative, 0, -3).'/'))) {
            return true;
        }
    }

    return false;
}

/** @param array<string, true> $tracked */
function coverageMatchReferenceMatchesAny(array $tracked, string $pattern): bool
{
    foreach ($tracked as $path => $_) {
        if (coverageMatchReferenceMatches($path, $pattern)) {
            return true;
        }
        if (str_ends_with($pattern, '/**') && str_starts_with($path, substr($pattern, 0, -3).'/')) {
            return true;
        }
    }

    return false;
}

/** @return array{result: mixed}|array{error: string} */
function coverageMatchOutcome(Closure $decide): array
{
    try {
        return ['result' => $decide()];
    } catch (Throwable $error) {
        return ['error' => $error::class.': '.$error->getMessage()];
    }
}

/** @return array<string, true> */
function coverageMatchTrackedSet(array $paths): array
{
    $tracked = [];
    foreach ($paths as $path) {
        $tracked[$path] = true;
        $directory = dirname($path);
        while ($directory !== '.' && $directory !== '') {
            $tracked[$directory] = true;
            $directory = dirname($directory);
        }
    }

    return $tracked;
}

/** @param list<string> $paths */
function coverageMatchRepository(array $paths, string $pattern): string
{
    $root = sys_get_temp_dir().'/orbit-coverage-match-'.bin2hex(random_bytes(6));
    $GLOBALS['coverageMatchRoots'][] = $root;
    mkdir($root.'/docs/reference', 0777, true);
    file_put_contents($root.'/docs/reference/tasks.md', "---\ntitle: Tasks\ncovers:\n  - '{$pattern}'\n---\nTasks\n");
    foreach ($paths as $path) {
        if (! is_dir(dirname($root.'/'.$path))) {
            mkdir(dirname($root.'/'.$path), 0777, true);
        }
        file_put_contents($root.'/'.$path, "fixture\n");
    }
    exec('git -C '.escapeshellarg($root).' init -q && git -C '.escapeshellarg($root).' add -A', result_code: $status);
    expect($status)->toBe(0);

    return $root;
}

beforeEach(function (): void {
    $GLOBALS['coverageMatchRoots'] = [];
});

afterEach(function (): void {
    foreach ($GLOBALS['coverageMatchRoots'] as $root) {
        exec('rm -rf '.escapeshellarg($root));
    }
});

$empty = ['page' => 'docs/reference/tasks.md', 'pattern' => 'covers:', 'message' => 'covers: must contain at least one valid glob.'];
$backtrack = 'src/'.str_repeat('a', 40).'endx';

it('reports the same coverage findings as the matcher before the expression cache', function (array $paths, string $pattern, array $findings): void {
    $root = coverageMatchRepository($paths, $pattern);

    expect(new DocsImpact($root, [])->coverageFindings())->toBe($findings);
})->with([
    'a ** that cannot cross a newline' => [["src/one\ntwo/file.php"], 'src/**/file.php', [['page' => 'docs/reference/tasks.md', 'pattern' => 'src/**/file.php', 'message' => 'covers: pattern does not match a tracked path.'], $empty]],
    'a literal ** prefix across a newline' => [["src/one\ntwo/file.php"], 'src/**', []],
    'braces as a literal folder name' => [['src/{a,b}/note'], 'src/{a,b}/**', []],
    'nested braces as a literal folder name' => [['src/{a,{b,c}}/note'], 'src/{a,{b,c}}/**', []],
    'a path that exhausts the backtrack limit before a match' => [[$backtrack, 'src/zaaaaaend'], 'src/*a*a*a*a*a*end', []],
    'a match before a path that exhausts the backtrack limit' => [['src/zaaaaaend', 'src/zz'.str_repeat('a', 40).'endx'], 'src/*a*a*a*a*a*end', []],
]);

it('fails on an alternative too large to compile although another alternative matches', function (): void {
    $root = coverageMatchRepository(['src/real.php'], '{src/*.php,'.str_repeat('x', 40000).'*}');

    expect(fn (): array => new DocsImpact($root, [])->coverageFindings())
        ->toThrow(ErrorException::class, 'preg_match(): Compilation failed: regular expression is too large');
});

it('decides every edge pattern and path as the matcher before the expression cache', function (): void {
    $impact = new DocsImpact(sys_get_temp_dir(), []);
    $matches = fn (string $path, string $pattern): bool => (fn (): bool => $this->matches($path, $pattern))->call($impact);
    $matchesAny = fn (array $tracked, string $pattern): bool => (fn (): bool => $this->matchesAny($tracked, $pattern))->call($impact);
    $paths = ["src/one\ntwo/file.php", "apps/gateway/database/migrations/one\ntwo.php", 'src/{a,b}/note', 'src/{a,{b,c}}/note',
        'src/'.str_repeat('a', 40).'endx', 'src/zaaaaaend', 'src/real.php', 'apps/gateway/app/Models/Widget.php', 'docs/reference/tasks.md'];
    $patterns = ['src/**/file.php', 'src/**', 'apps/gateway/database/migrations/**.php', 'src/{a,b}/**', 'src/{a,{b,c}}/**',
        'src/*a*a*a*a*a*end', '{src/*.php,'.str_repeat('x', 40000).'*}', str_repeat('y', 40000).'*', 'nothing/**', 'apps/{gateway,cli}/app/{Models,Domain}/*.php',
        'apps/gateway/app/Models/Widget{.php,/**}', '{src/real.php,docs/reference/tasks.md}'];
    $tracked = coverageMatchTrackedSet($paths);
    $orders = [$tracked, array_reverse($tracked, true)];

    foreach ($patterns as $pattern) {
        foreach ($orders as $set) {
            expect(coverageMatchOutcome(fn (): bool => $matchesAny($set, $pattern)))
                ->toBe(coverageMatchOutcome(fn (): bool => coverageMatchReferenceMatchesAny($set, $pattern)), $pattern);
        }
        foreach (array_keys($tracked) as $path) {
            expect(coverageMatchOutcome(fn (): bool => $matches((string) $path, $pattern)))
                ->toBe(coverageMatchOutcome(fn (): bool => coverageMatchReferenceMatches((string) $path, $pattern)), $pattern);
        }
    }
});

it('decides the corpus coverage patterns as the matcher before the expression cache', function (): void {
    $root = dirname(__DIR__, 4);
    $impact = new DocsImpact($root, []);
    $matchesAny = fn (array $tracked, string $pattern): bool => (fn (): bool => $this->matchesAny($tracked, $pattern))->call($impact);
    $patterns = (fn (): array => $this->coveringPages())->call($impact);
    exec('git -C '.escapeshellarg($root).' ls-files', $files, $status);
    expect($status)->toBe(0)->and($patterns)->not->toBe([]);
    // Every 50th tracked file keeps the reference matcher within the per-test time limit and still mixes hits and misses.
    $tracked = coverageMatchTrackedSet(array_values(array_filter($files, static fn (int $index): bool => $index % 50 === 0, ARRAY_FILTER_USE_KEY)));
    $hits = 0;

    foreach (array_unique(array_merge(...array_values($patterns))) as $pattern) {
        $reference = coverageMatchOutcome(fn (): bool => coverageMatchReferenceMatchesAny($tracked, $pattern));
        expect(coverageMatchOutcome(fn (): bool => $matchesAny($tracked, $pattern)))->toBe($reference, $pattern);
        $hits += $reference === ['result' => true] ? 1 : 0;
    }

    expect($hits)->toBeGreaterThan(0)->toBeLessThan(count(array_unique(array_merge(...array_values($patterns)))));
});
