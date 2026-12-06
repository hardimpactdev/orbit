<?php

declare(strict_types=1);

namespace App\Domain\Forges;

use App\Domain\GatewayReleases\GatewayReleaseLayout;
use Dotenv\Dotenv;
use RuntimeException;
use Throwable;

/**
 * The origins of the outside services Orbit reads: the GitHub REST API, Packagist and the npm registry
 * (docs/reference/gateway-environment.md#forge-and-registry-origins).
 *
 * Each is read from the live Gateway env file at each use, never from the configuration cache, so `php artisan gateway:forges`
 * takes effect on the next call. An origin is a scheme and host with an optional port and nothing else; plain http is allowed only on
 * the loopback host, so a token never leaves the machine unencrypted. The Rust worker applies the same rules
 * (apps/gateway-rust/src/forge_urls.rs).
 */
final class ForgeUrls
{
    /** The env setting of each origin. */
    public const array Settings = [
        'github_api' => 'ORBIT_GITHUB_API_URL',
        'packagist' => 'ORBIT_PACKAGIST_URL',
        'npm_registry' => 'ORBIT_NPM_REGISTRY_URL',
    ];

    /** The public services, used when the env file names none. */
    public const array Defaults = [
        'github_api' => 'https://api.github.com',
        'packagist' => 'https://packagist.org',
        'npm_registry' => 'https://registry.npmjs.org',
    ];

    /** Where a release container sees the host's env file. */
    private const string GuestProjection = '/opt/orbit-gateway-environment/gateway.env';

    private const int MaxBytes = 1_048_576;

    /** @var array{key: string, origins: array<string, string>}|null The last parse, by the file's path and a hash of its text. */
    private static ?array $read = null;

    public static function github(): string
    {
        return self::origins()['github_api'];
    }

    public static function packagist(): string
    {
        return self::origins()['packagist'];
    }

    public static function npmRegistry(): string
    {
        return self::origins()['npm_registry'];
    }

    /**
     * Every origin by its key in `Settings`: the env file's value, or the public default when the file names none or does not exist.
     *
     * @return array<string, string>
     */
    public static function origins(): array
    {
        $path = self::environmentPath(app(GatewayReleaseLayout::class));
        clearstatcache(true, $path);
        $stat = @stat($path);
        if ($stat === false) {
            if (! file_exists($path) && ! is_link($path)) {
                return self::Defaults;
            }
            throw self::unavailable();
        }
        // The file decides where tokens go: only its owner may write it.
        if (($stat['mode'] & 0170000) !== 0100000 || $stat['uid'] !== posix_geteuid() || ($stat['mode'] & 0022) !== 0 || $stat['size'] > self::MaxBytes) {
            throw self::unavailable();
        }
        // The text, not the inode or mtime, keys the cache: a bind-mounted `.env` is rewritten in place, maybe within one second.
        $contents = @file_get_contents($path);
        if ($contents === false) {
            throw self::unavailable();
        }
        $key = $path."\0".hash('xxh128', $contents);
        if (self::$read !== null && self::$read['key'] === $key) {
            return self::$read['origins'];
        }
        $origins = self::parse($contents);
        self::$read = ['key' => $key, 'origins' => $origins];

        return $origins;
    }

    /** The env file the Gateway runs with: a plain checkout's own `.env`, else the shared one (as a release container sees it). */
    public static function environmentPath(GatewayReleaseLayout $layout): string
    {
        if ($layout->isPlainCheckout()) {
            return $layout->applicationPath.'/.env';
        }
        $path = $layout->environmentPath();

        return is_link($path) && readlink($path) === self::GuestProjection ? self::GuestProjection : $path;
    }

    /**
     * The origins an env file's text names, with defaults for the rest.
     *
     * @return array<string, string>
     */
    public static function parse(#[\SensitiveParameter] string $contents): array
    {
        try {
            $values = Dotenv::parse($contents);
        } catch (Throwable) {
            throw self::unavailable();
        }
        $origins = self::Defaults;
        foreach (self::Settings as $name => $setting) {
            if (preg_match_all('/^\h*(?:export\h+)?'.$setting.'\h*=/m', $contents) > 1) {
                throw self::unavailable();
            }
            $value = $values[$setting] ?? null;
            if ($value === null) {
                continue;
            }
            if (! self::valid($value)) {
                throw self::unavailable();
            }
            $origins[$name] = $value;
        }

        return $origins;
    }

    /** Whether `$origin` is `https://host[:port]`, or `http://` on 127.0.0.0/8 or [::1], with no path, query or credentials. */
    public static function valid(string $origin): bool
    {
        if (strlen($origin) > 253 || preg_match('/\A(https?):\/\/(\[::1\]|[^\/:?#@\[\]]+)(?::([1-9][0-9]{0,4}))?\z/D', $origin, $match) !== 1) {
            return false;
        }
        if (isset($match[3]) && (int) $match[3] > 65535) {
            return false;
        }
        $host = $match[2];
        if ($match[1] === 'http') {
            return self::loopback($host);
        }

        return $host !== '[::1]' && preg_match('/\A[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?(?:\.[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?)*\z/D', $host) === 1;
    }

    /**
     * Whether a URL GitHub returned (a pagination link) points at the configured GitHub origin: the same scheme, host and port, and
     * no credentials or fragment.
     */
    public static function isGitHubUrl(string $url): bool
    {
        $origin = parse_url(self::github());
        $parts = parse_url($url);
        if (! is_array($origin) || ! is_array($parts) || ! isset($origin['scheme'], $origin['host'])) {
            return false;
        }

        return ($parts['scheme'] ?? null) === $origin['scheme']
            && ($parts['host'] ?? null) === $origin['host']
            && ($parts['port'] ?? null) === ($origin['port'] ?? null)
            && ! isset($parts['user']) && ! isset($parts['pass']) && ! isset($parts['fragment']);
    }

    /**
     * The origins that differ from the public defaults, by env setting, for `gateway:status`.
     *
     * @return array<string, string>
     */
    public static function overrides(): array
    {
        $overrides = [];
        foreach (self::origins() as $name => $origin) {
            if ($origin !== self::Defaults[$name]) {
                $overrides[self::Settings[$name]] = $origin;
            }
        }

        return $overrides;
    }

    /** Forget the last parse (tests). */
    public static function flush(): void
    {
        self::$read = null;
    }

    private static function loopback(string $host): bool
    {
        if ($host === '[::1]') {
            return true;
        }
        if (preg_match('/\A127\.(0|[1-9][0-9]{0,2})\.(0|[1-9][0-9]{0,2})\.(0|[1-9][0-9]{0,2})\z/D', $host, $octets) !== 1) {
            return false;
        }

        return max((int) $octets[1], (int) $octets[2], (int) $octets[3]) <= 255;
    }

    private static function unavailable(): RuntimeException
    {
        return new RuntimeException('The forge origins in the Gateway env are unreadable, writable by others, repeated or invalid; check them with php artisan gateway:forges.');
    }
}
