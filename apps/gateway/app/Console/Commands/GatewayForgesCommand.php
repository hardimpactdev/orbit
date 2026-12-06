<?php

declare(strict_types=1);

namespace App\Console\Commands;

use App\Domain\Forges\ForgeSettings;
use App\Domain\Forges\ForgeUrls;
use Illuminate\Console\Command;
use InvalidArgumentException;
use RuntimeException;
use Throwable;

/**
 * Show or set the forge and registry origins the Gateway reads (docs/reference/gateway-environment.md#forge-and-registry-origins).
 * Without an option it prints the current origins. The values are not secret.
 */
final class GatewayForgesCommand extends Command
{
    /** Each option's env setting. */
    private const array Options = [
        'github-api' => 'ORBIT_GITHUB_API_URL',
        'packagist' => 'ORBIT_PACKAGIST_URL',
        'npm-registry' => 'ORBIT_NPM_REGISTRY_URL',
    ];

    #[\Override]
    protected $signature = 'gateway:forges
        {--github-api= : The GitHub REST API origin (ORBIT_GITHUB_API_URL)}
        {--packagist= : The Packagist origin, for package data and security advisories (ORBIT_PACKAGIST_URL)}
        {--npm-registry= : The npm registry origin (ORBIT_NPM_REGISTRY_URL)}
        {--reset : Set all three back to the public services}';

    #[\Override]
    protected $description = 'Show or set the GitHub API, Packagist and npm registry origins in the Gateway env.';

    public function handle(ForgeSettings $settings): int
    {
        $origins = [];
        foreach (self::Options as $option => $setting) {
            $value = $this->option($option);
            if (is_string($value)) {
                $origins[$setting] = $value;
            }
        }
        $reset = $this->option('reset') === true;
        if ($reset && $origins !== []) {
            $this->error('Pass --reset alone.');

            return self::INVALID;
        }
        if (! $reset && $origins === []) {
            $this->line(json_encode(['settings' => $settings->current()], JSON_THROW_ON_ERROR | JSON_UNESCAPED_SLASHES));

            return self::SUCCESS;
        }

        try {
            $backup = $reset ? $settings->reset() : $settings->set($origins);
        } catch (InvalidArgumentException $exception) {
            $this->error($exception->getMessage());

            return self::INVALID;
        } catch (RuntimeException $exception) {
            // Our own messages name paths only, never the env file's contents: a failed in-place rewrite names its backup.
            $this->error($exception->getMessage().' Run it on the Gateway host as the Gateway account; the env file must be private (0600) and the release lock free.');

            return self::FAILURE;
        } catch (Throwable) {
            $this->error('The forge settings were not changed. Run it on the Gateway host as the Gateway account; the env file must be private (0600) and the release lock free.');

            return self::FAILURE;
        }
        $written = $reset ? array_combine(ForgeUrls::Settings, ForgeUrls::Defaults) : $origins;
        $this->line(json_encode(['settings' => $written, 'backup' => $backup], JSON_THROW_ON_ERROR | JSON_UNESCAPED_SLASHES));

        return self::SUCCESS;
    }
}
