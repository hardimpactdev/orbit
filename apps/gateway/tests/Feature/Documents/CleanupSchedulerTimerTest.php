<?php

declare(strict_types=1);

use Illuminate\Console\Events\CommandStarting;
use Illuminate\Support\Facades\Event;
use Orbit\Extensions\Documents\Infrastructure\CleanupGate;
use Orbit\Extensions\Documents\Infrastructure\CleanupSchedulerSession;
use Symfony\Component\Console\Input\ArrayInput;
use Symfony\Component\Console\Output\NullOutput;
use Tests\Support\TestOrbitHome;

/**
 * The release container's scheduler timer starts one `schedule:run` a minute. Its first run is the scheduler's start and
 * pauses cleanup under a new generation; the release then resumes it, and the following runs keep the permit.
 */
beforeEach(function (): void {
    $base = TestOrbitHome::scratch('documents-timer');
    mkdir($base, 0700, true);
    chmod($base, 0700);
    config(['documents.cleanup_runtime' => $base.'/project-documents']);
    $this->now = 1_000_000_000_000;
    $this->cgroup = "0::/system.slice/orbit-gateway-scheduler.service\n";
    app()->forgetInstance(CleanupSchedulerSession::class);
    app()->singleton(CleanupSchedulerSession::class, fn (): CleanupSchedulerSession => new CleanupSchedulerSession(
        app(CleanupGate::class), fn (): string => $this->cgroup, fn (): int => $this->now));
    $this->run = static fn () => Event::dispatch(new CommandStarting('schedule:run', new ArrayInput([]), new NullOutput));
    // What `project-documents:cleanup:resume` writes once a reconciliation found no differences.
    $this->resume = function (): void {
        $directory = config()->string('documents.cleanup_runtime');
        $state = json_decode((string) file_get_contents($directory.'/generation.json'), true, flags: JSON_THROW_ON_ERROR);
        $state = [...$state, 'report_id' => str_repeat('a', 64), 'report_sha256' => str_repeat('b', 64)];
        foreach (['generation.json', 'permit.json'] as $name) {
            file_put_contents($directory.'/'.$name, json_encode($state, JSON_THROW_ON_ERROR));
            chmod($directory.'/'.$name, 0600);
        }
    };
});

it('keeps the permit across consecutive timer runs after the first run paused cleanup under a new generation', function (): void {
    ($this->run)();
    $started = app(CleanupGate::class)->status();
    expect($started->state)->toBe('paused')->and($started->generation)->not->toBeNull();

    ($this->resume)();
    expect(app(CleanupGate::class)->status()->state)->toBe('running');

    foreach ([60, 120, 60] as $seconds) {
        $this->now += $seconds * 1_000_000_000;
        ($this->run)();
        expect(app(CleanupGate::class)->status())->state->toBe('running')->generation->toBe($started->generation);
    }
});

it('still lets a release pause stop cleanup, and a scheduler that stopped longer than a tick start a new generation', function (): void {
    ($this->run)();
    ($this->resume)();
    $running = app(CleanupGate::class)->status();

    // The release's pause: the ticks never write a permit, so cleanup stays paused until the release resumes it.
    $paused = app(CleanupGate::class)->invalidate();
    $this->now += 60 * 1_000_000_000;
    ($this->run)();
    expect(app(CleanupGate::class)->status())->state->toBe('paused')->generation->toBe($paused->generation);

    ($this->resume)();
    // A timer stopped longer than a tick, as by a handover or a reboot drain, starts again as a new scheduler.
    $this->now += (CleanupSchedulerSession::TIMER_TICK_SECONDS + 1) * 1_000_000_000;
    ($this->run)();
    expect(app(CleanupGate::class)->status())->state->toBe('paused')
        ->and(app(CleanupGate::class)->status()->generation)->not->toBe($paused->generation)->not->toBe($running->generation);
});

it('treats a schedule:run outside the timer unit as a scheduler start every time', function (): void {
    $this->cgroup = "0::/user.slice/user-1000.slice/session-1.scope\n";
    ($this->run)();
    ($this->resume)();
    $this->now += 60 * 1_000_000_000;
    ($this->run)();

    expect(app(CleanupGate::class)->status()->state)->toBe('paused')
        ->and(file_exists(config()->string('documents.cleanup_runtime').'/scheduler.timer-tick'))->toBeFalse();
});
