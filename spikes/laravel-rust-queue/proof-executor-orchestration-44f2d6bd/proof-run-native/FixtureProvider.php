<?php

declare(strict_types=1);

namespace App\Providers;

use App\Jobs\Proof\AdmitProofRun;
use Illuminate\Database\Events\QueryExecuted;
use Illuminate\Http\Client\Request;
use Illuminate\Queue\Events\JobProcessed;
use Illuminate\Queue\Events\JobProcessing;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\Facades\Http;
use Illuminate\Support\Facades\Queue;
use Illuminate\Support\ServiceProvider;
use LogicException;

final class FixtureProvider extends ServiceProvider
{
    public const string Head = '808203f471ce523538cec4fb9152077584bd4225';

    public function boot(): void
    {
        $this->app->booted(function (): void {
            Http::preventStrayRequests();
            $evaluator = dirname(DB::connection()->getDatabaseName()).'/evaluator';
            config(['orbit.proof.equal_base_evaluator' => is_executable($evaluator) ? $evaluator : null]);
            Http::fake($this->reply(...));
            Queue::before(static fn (JobProcessing $event) => self::job('processing', $event->job->payload()));
            Queue::after(static fn (JobProcessed $event) => self::job('processed', $event->job->payload()));
            DB::listen(static function (QueryExecuted $query): void {
                if (preg_match('/\b(?:projects|proof_warm_copies|proof_seeds)\b/', $query->sql) === 1) {
                    self::record('capacity_query');
                }
            });
        });
    }

    private function reply(Request $request): mixed
    {
        $head = self::Head;
        $root = str_repeat('a', 40);
        $swamp = str_repeat('b', 40);
        $proof = str_repeat('c', 40);
        $tree = static fn (string $sha, array $rows): array => ['sha' => $sha, 'truncated' => false, 'tree' => $rows];
        $repo = 'https://api.github.com/repos/hardimpactdev/orbit';
        $token = 'synthetic-proof-contents-read';
        $operations = [
            'GET '.$repo.'/installation' => ['install', ['id' => 4225]],
            'POST https://api.github.com/app/installations/4225/access_tokens' => ['mint', ['token' => $token]],
            'GET '.$repo.'/commits/'.$head => ['commit', ['sha' => $head, 'commit' => ['tree' => ['sha' => $root]]]],
            'GET '.$repo.'/commits/'.$head.'/branches-where-head' => ['branch', [['name' => 'trusted-fixture', 'commit' => ['sha' => $head]]]],
            'GET '.$repo.'/compare/'.$head.'...'.$head.'?per_page=100&page=1' => ['compare', [
                'status' => 'identical', 'base_commit' => ['sha' => $head], 'merge_base_commit' => ['sha' => $head],
                'total_commits' => 0, 'commits' => [], 'files' => [],
            ]],
            'GET '.$repo.'/git/trees/'.$head => ['root', $tree($root, [['path' => 'swamp', 'type' => 'tree', 'sha' => $swamp]])],
            'GET '.$repo.'/git/trees/'.$swamp => ['swamp_tree', $tree($swamp, [['path' => 'proof', 'type' => 'tree', 'sha' => $proof]])],
            'GET '.$repo.'/git/trees/'.$proof.'?recursive=1' => ['proof_tree', $tree($proof, [
                ['path' => 'node/list.cases.yaml', 'type' => 'blob', 'sha' => str_repeat('d', 40)],
            ])],
        ];
        $selected = $operations[$request->method().' '.$request->url()] ?? null;
        if ($selected === null) {
            self::record('unexpected_http');

            throw new LogicException('An unscripted HTTP call reached the isolated fixture.');
        }
        [$call, $reply] = $selected;
        $authorization = $request->header('Authorization')[0] ?? '';
        if ((in_array($call, ['install', 'mint'], true) ? ! str_starts_with($authorization, 'Bearer ey') : $authorization !== 'Bearer '.$token)
            || ($call === 'mint' && ($request['repositories'] !== ['orbit'] || $request['permissions'] !== ['contents' => 'read']))) {
            self::record('unexpected_authority');

            throw new LogicException('The collector used the wrong synthetic authority.');
        }
        self::record($call);

        return Http::response($reply, $call === 'mint' ? 201 : 200);
    }

    /** @param array<string,mixed> $payload */
    private static function job(string $event, array $payload): void
    {
        self::record(($payload['data']['commandName'] ?? null) === AdmitProofRun::class ? $event : 'unexpected_job');
    }

    private static function record(string $event): void
    {
        file_put_contents(getenv('FIXTURE_AUDIT'), $event."\n", FILE_APPEND | LOCK_EX);
    }
}
