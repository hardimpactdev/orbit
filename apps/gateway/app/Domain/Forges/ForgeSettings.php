<?php

declare(strict_types=1);

namespace App\Domain\Forges;

use App\Domain\GatewayReleases\GatewayReleaseLayout;
use App\Infrastructure\GatewayReleases\GatewayReleaseLock;
use App\Infrastructure\Tasks\SwampReaderEnvironment;
use Closure;
use InvalidArgumentException;

/**
 * Sets the forge and registry origins in the Gateway env (docs/reference/gateway-environment.md#forge-and-registry-origins). It
 * writes only these settings, under the release lock and in one atomic rename with a private backup (a bind-mounted `.env` is
 * rewritten in place). PHP and the Rust worker read
 * the env file at each use, so the change needs no configuration cache rebuild and no restart.
 */
final readonly class ForgeSettings
{
    /** @param  (Closure(string, string): ?string)|null  $rename  rename(2) for tests (SwampReaderEnvironment) */
    public function __construct(
        private GatewayReleaseLayout $layout,
        private GatewayReleaseLock $lock,
        private ?Closure $rename = null,
    ) {}

    /** @return array<string, string> The origin of each setting in use now, by env setting. */
    public function current(): array
    {
        $current = [];
        foreach (ForgeUrls::origins() as $name => $origin) {
            $current[ForgeUrls::Settings[$name]] = $origin;
        }

        return $current;
    }

    /**
     * Write `$origins` (env setting => origin) to the env file.
     *
     * @param  array<string, string>  $origins
     * @return string The private backup of the previous env file.
     */
    public function set(array $origins): string
    {
        if ($origins === []) {
            throw new InvalidArgumentException('Name at least one origin.');
        }
        foreach ($origins as $setting => $origin) {
            if (! in_array($setting, ForgeUrls::Settings, true)) {
                throw new InvalidArgumentException("{$setting} is not a forge setting.");
            }
            if (! ForgeUrls::valid($origin)) {
                throw new InvalidArgumentException("{$setting} must be an https origin, or http on 127.0.0.0/8 or [::1], with no path, query or credentials.");
            }
        }
        $plain = $this->layout->isPlainCheckout();
        // A plain checkout's `.env` may be a bind mount; SwampReaderEnvironment then rewrites it in place.
        // Its backups go to storage: a plain checkout's `apps/gateway/` is a Git workspace, and the backup holds the env's secrets.
        $environment = new SwampReaderEnvironment($this->layout, path: $plain ? ForgeUrls::environmentPath($this->layout) : null, rename: $this->rename,
            backups: $plain ? storage_path('app/env-backups') : null);

        return $this->lock->run(fn (): string => $environment->replace($environment->contents(), $origins));
    }

    /** @return string The private backup of the previous env file. */
    public function reset(): string
    {
        return $this->set(array_combine(ForgeUrls::Settings, ForgeUrls::Defaults));
    }
}
