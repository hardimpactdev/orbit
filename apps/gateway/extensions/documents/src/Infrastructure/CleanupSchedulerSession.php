<?php

declare(strict_types=1);

namespace Orbit\Extensions\Documents\Infrastructure;

use App\Domain\Shared\ResourceOperationException;
use Closure;
use Throwable;

/**
 * Recognizes recurring ticks of a live scheduler; never authorizes document deletion. Two schedulers tick: `schedule:work`
 * holds a session for its child ticks, and in a release container the timer starts each minute's `schedule:run` in the
 * unit {@see self::TIMER_RUN_UNIT}. A timer run is a recurring tick when the previous one started within
 * {@see self::TIMER_TICK_SECONDS} in the same container and boot: the marker lives under `/run`, which neither a reboot
 * nor a stopped container keeps. The first run of a scheduler that started, or that was stopped longer than that, is a
 * scheduler start and invalidates the permit, as a `schedule:work` start does.
 */
final class CleanupSchedulerSession
{
    public const string ENVIRONMENT_VARIABLE = 'ORBIT_DOCUMENT_SCHEDULER_SESSION';

    /** The Gateway's scheduler run in a release container (swamp/ansible/files/gateway-web/orbit-gateway-scheduler.service). */
    public const string TIMER_RUN_UNIT = 'orbit-gateway-scheduler.service';

    /** A run lasts to the end of its minute and a tick that finds it active starts none, so two ticks can be two minutes apart. */
    public const int TIMER_TICK_SECONDS = 180;

    /** @var resource|null */
    private mixed $owner = null;

    /** @var Closure(): string */
    private readonly Closure $cgroup;

    /** @var Closure(): int */
    private readonly Closure $clock;

    /**
     * @param  (Closure(): string)|null  $cgroup  this process's cgroup listing
     * @param  (Closure(): int)|null  $clock  monotonic nanoseconds since boot
     */
    public function __construct(private readonly CleanupGate $gate, ?Closure $cgroup = null, ?Closure $clock = null)
    {
        $this->cgroup = $cgroup ?? static fn (): string => (string) @file_get_contents('/proc/self/cgroup');
        $this->clock = $clock ?? static fn (): int => (int) hrtime(true);
    }

    /** True for a `schedule:run` that the scheduler timer started; only those keep a timer session. */
    public function isTimerRun(): bool
    {
        foreach (explode("\n", trim(($this->cgroup)())) as $line) {
            if (str_ends_with($line, '/'.self::TIMER_RUN_UNIT)) {
                return true;
            }
        }

        return false;
    }

    /** A timer run whose previous tick started recently: it keeps the permit and records itself as the latest tick. */
    public function isRecurringTimerTick(): bool
    {
        if (! $this->isTimerRun() || $this->gate->status()->errorCode !== null) {
            return false;
        }
        try {
            $this->validateDirectory();
            $path = $this->tickPath();
            clearstatcache(true, $path);
            if (@lstat($path) === false) {
                return false;
            }
            $this->validateFile($path);
            $last = @file_get_contents($path, length: 33);
            $now = ($this->clock)();
            if (! is_string($last) || preg_match('/\A[0-9]{1,20}\z/D', $last) !== 1
                || (int) $last > $now || $now - (int) $last > self::TIMER_TICK_SECONDS * 1_000_000_000) {
                return false;
            }
            $this->markTimerTick();

            return true;
        } catch (Throwable) {
            return false;
        }
    }

    /** Record this timer run as the latest tick, after its start invalidated the permit. A run from elsewhere records nothing. */
    public function markTimerTick(): void
    {
        if (! $this->isTimerRun()) {
            return;
        }
        $this->validateDirectory();
        $path = $this->tickPath();
        $temporary = dirname($path).'/.timer-tick-'.bin2hex(random_bytes(16));
        $handle = @fopen($temporary, 'x+be');
        if ($handle === false) {
            throw $this->unavailable();
        }
        try {
            $bytes = (string) ($this->clock)();
            if (! @chmod($temporary, 0600) || @fwrite($handle, $bytes) !== strlen($bytes) || ! @fflush($handle) || ! @rename($temporary, $path)) {
                throw $this->unavailable();
            }
        } finally {
            fclose($handle);
            clearstatcache(true, $temporary);
            if (@lstat($temporary) !== false) {
                @unlink($temporary);
            }
        }
    }

    public function start(): void
    {
        if ($this->gate->status()->errorCode !== null || is_resource($this->owner)) {
            throw $this->unavailable();
        }
        $path = $this->path();
        $handle = null;
        try {
            $this->validateDirectory();
            clearstatcache(true, $path);
            if (@lstat($path) === false) {
                // Close-on-exec is essential: child ticks must not inherit the daemon's lifetime lock.
                $handle = @fopen($path, 'x+be');
                if ($handle === false || ! chmod($path, 0600)) {
                    throw $this->unavailable();
                }
            } else {
                $this->validateFile($path);
                $handle = @fopen($path, 'r+be');
            }
            if ($handle === false || ! flock($handle, LOCK_EX | LOCK_NB)) {
                throw $this->unavailable();
            }
            $this->validateOpened($path, $handle);
            $token = bin2hex(random_bytes(32));
            if (! ftruncate($handle, 0) || ! rewind($handle) || fwrite($handle, $token) !== 64 || ! fflush($handle)) {
                throw $this->unavailable();
            }
            $this->owner = $handle;
            putenv(self::ENVIRONMENT_VARIABLE.'='.$token);
            $_ENV[self::ENVIRONMENT_VARIABLE] = $token;
            $_SERVER[self::ENVIRONMENT_VARIABLE] = $token;
        } catch (Throwable) {
            if (is_resource($handle)) {
                fclose($handle);
            }
            throw $this->unavailable();
        }
    }

    public function isRecurringTick(): bool
    {
        $token = getenv(self::ENVIRONMENT_VARIABLE);
        if (! is_string($token) || preg_match('/\A[a-f0-9]{64}\z/D', $token) !== 1
            || $this->gate->status()->errorCode !== null) {
            return false;
        }
        $handle = null;
        try {
            $this->validateDirectory();
            $path = $this->path();
            $this->validateFile($path);
            $handle = @fopen($path, 'rbe');
            if ($handle === false) {
                return false;
            }
            $this->validateOpened($path, $handle);
            $blocked = 0;
            if (flock($handle, LOCK_EX | LOCK_NB, $blocked)) {
                // The former daemon died. An on-disk token alone is not proof of consumer startup.
                flock($handle, LOCK_UN);

                return false;
            }

            return $blocked === 1 && stream_get_contents($handle, 65) === $token;
        } catch (Throwable) {
            return false;
        } finally {
            if (is_resource($handle)) {
                fclose($handle);
            }
        }
    }

    public function close(): void
    {
        if (is_resource($this->owner)) {
            fclose($this->owner);
            $this->owner = null;
            putenv(self::ENVIRONMENT_VARIABLE);
            unset($_ENV[self::ENVIRONMENT_VARIABLE], $_SERVER[self::ENVIRONMENT_VARIABLE]);
        }
    }

    public function __destruct()
    {
        $this->close();
    }

    private function path(): string
    {
        return rtrim(config()->string('documents.cleanup_runtime'), '/').'/scheduler.session';
    }

    private function tickPath(): string
    {
        return rtrim(config()->string('documents.cleanup_runtime'), '/').'/scheduler.timer-tick';
    }

    private function validateDirectory(): void
    {
        $stat = @lstat(dirname($this->path()));
        if ($stat === false || $stat['uid'] !== posix_geteuid() || ($stat['mode'] & 0177777) !== 0040700) {
            throw $this->unavailable();
        }
    }

    /** @return array<string|int, int> */
    private function validateFile(string $path): array
    {
        clearstatcache(true, $path);
        $stat = @lstat($path);
        if ($stat === false || $stat['uid'] !== posix_geteuid() || ($stat['mode'] & 0177777) !== 0100600 || $stat['nlink'] !== 1) {
            throw $this->unavailable();
        }

        return $stat;
    }

    /** @param resource $handle */
    private function validateOpened(string $path, mixed $handle): void
    {
        $stat = $this->validateFile($path);
        $opened = fstat($handle);
        if ($opened === false || $opened['ino'] !== $stat['ino'] || $opened['dev'] !== $stat['dev'] || $opened['nlink'] !== 1) {
            throw $this->unavailable();
        }
    }

    private function unavailable(): ResourceOperationException
    {
        return new ResourceOperationException(CleanupGate::ERROR_CODE, 'Document cleanup state is unavailable.', 503);
    }
}
