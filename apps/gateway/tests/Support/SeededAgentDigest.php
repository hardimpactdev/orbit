<?php

declare(strict_types=1);

namespace Tests\Support;

use App\Jobs\Instances\RefreshDefaultAgentInstructions;
use App\Models\InstanceRuntime;
use App\Models\Project;
use Illuminate\Foundation\Application;
use Throwable;

/**
 * A test's seed holds the agent instructions as they render when the test records the seed: the seed placement would have written
 * them, and clone admission requires them (DevelopmentInstanceCreateAdmission::assertAgentSeed). A test of that gate turns it off.
 */
final class SeededAgentDigest
{
    public static bool $enabled = true;

    public static function register(Application $app): void
    {
        self::$enabled = true;
        $app->booted(static function (): void {
            InstanceRuntime::saving(static function (InstanceRuntime $runtime): void {
                if (! self::$enabled || $runtime->seed_commit === null || ! $runtime->isDirty('seed_commit') || $runtime->isDirty('seed_agent_digest')) {
                    return;
                }
                $project = Project::query()->whereHas('instances', static fn ($query) => $query->whereKey($runtime->instance_id))->first();
                try {
                    $runtime->seed_agent_digest = $project === null ? null : RefreshDefaultAgentInstructions::wanted($project);
                } catch (Throwable) {
                }
            });
            // A test that changes its Project after the seed (its type picks the note) keeps a seed with the instructions it renders.
            Project::saved(static function (Project $project): void {
                if (! self::$enabled) {
                    return;
                }
                foreach (InstanceRuntime::query()->whereNotNull('seed_commit')->whereHas('instance', static fn ($query) => $query->where('project_id', $project->id))->get() as $runtime) {
                    try {
                        $runtime->forceFill(['seed_agent_digest' => RefreshDefaultAgentInstructions::wanted($project)])->saveQuietly();
                    } catch (Throwable) {
                    }
                }
            });
        });
    }
}
