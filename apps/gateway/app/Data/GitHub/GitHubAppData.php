<?php

declare(strict_types=1);

namespace App\Data\GitHub;

use App\Domain\GitHub\GitHubAppCredentials;
use App\Domain\GitHub\GitHubAppStore;
use App\Support\ValidatedData;
use Carbon\CarbonImmutable;

/** Public identity and a native observation; unknown is never observed absence. */
final readonly class GitHubAppData
{
    /** @param list<array<string,mixed>> $installations */
    public function __construct(public ?GitHubAppCredentials $app, public array $installations, public string $installationsStatus = 'unknown', public ?string $observedAt = null, public string $status = 'registered') {}

    public static function fromStore(GitHubAppStore $store): self
    {
        $observation = $store->observation();
        $observedAt = $observation['observed_at'] ?? null;
        $observedAt = is_string($observedAt) ? $observedAt : null;
        $status = $observedAt === null ? 'unknown' : (CarbonImmutable::parse($observedAt)->gt(now()->subMinutes(5)) ? 'current' : 'stale');

        $app = $store->credentials();
        $registrationStatus = $app !== null ? 'registered' : 'pending';

        return new self($app, self::installationRows($observation), $status, $observedAt, $registrationStatus);
    }

    /**
     * @param  array<array-key, mixed>|null  $observation
     * @return list<array<string, mixed>>
     */
    public static function installationRows(?array $observation): array
    {
        return is_array($observation['installations'] ?? null) ? array_values(array_map(ValidatedData::object(...), $observation['installations'])) : [];
    }

    /** @return array{name: ?string, slug: ?string, app_id: ?int, owner: ?string, url: ?string, settings_url: ?string} */
    public static function appFields(?GitHubAppCredentials $app): array
    {
        return [
            'name' => $app?->name, 'slug' => $app?->slug, 'app_id' => $app?->appId,
            'owner' => $app?->owner, 'url' => $app?->url, 'settings_url' => $app?->settingsUrl(),
        ];
    }

    /** @return array<string,mixed> */
    public function toArray(): array
    {
        return [
            'status' => $this->status,
            ...self::appFields($this->app),
            'installations' => $this->installations, 'installations_status' => $this->installationsStatus, 'observed_at' => $this->observedAt,
        ];
    }
}
