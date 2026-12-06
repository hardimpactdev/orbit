<?php

declare(strict_types=1);

namespace Orbit\Sdk\Responses\Gateway;

/**
 * Gateway status. `release` and `releaseSha` name the release the Gateway runs from, or are null
 * for a Gateway outside the release layout. `autoRelease` holds `enabled`, `paused`,
 * `last_checked_at`, and `last_result`, or is null when the Gateway could not read that state.
 */
final readonly class GatewayStatusResponse
{
    /** @param array{enabled: bool, paused: bool, last_checked_at: string|null, last_result: string|null}|null $autoRelease */
    public function __construct(
        public string $name,
        public string $status,
        public string $version,
        public string $phpVersion,
        public string $laravelVersion,
        public string $requestId,
        /** Shown to an active WireGuard peer only; null for any other caller and for an older Gateway. */
        public ?DesiredFleetStateResponse $desiredFleetState = null,
        public ?string $release = null,
        public ?string $releaseSha = null,
        public ?array $autoRelease = null,
        /** @var array{collected_at: ?string, last_run_ms: int|float|null, hidden_nodes: int, issues: list<array{node_id: int, node_name: string, code: string, count: int, since: ?string, newest_since: ?string, resource: array{type: string, id: ?string}|null}>}|null */
        public ?array $doctor = null,
        /** @var array{finished_at: ?string, last_pass_ms: int|float|null, unsettled_count: int}|null */
        public ?array $reconcile = null,
        /** @var array<string, string>|null Forge origins that differ from the public services, by env setting; null where `reconcile` is null. */
        public ?array $forgeOverrides = null,
    ) {}

    /** @return array<string, mixed> */
    public function toArray(): array
    {
        return [
            'name' => $this->name,
            'status' => $this->status,
            'version' => $this->version,
            'php_version' => $this->phpVersion,
            'laravel_version' => $this->laravelVersion,
            'desired_fleet_state' => $this->desiredFleetState?->toArray(),
            'release' => $this->release,
            'release_sha' => $this->releaseSha,
            'auto_release' => $this->autoRelease,
            'doctor' => $this->doctor,
            'reconcile' => $this->reconcile,
            // A JSON object, `{}` when every origin is the default, as the Gateway sends it.
            'forge_overrides' => $this->forgeOverrides === [] ? new \stdClass : $this->forgeOverrides,
            'request_id' => $this->requestId,
        ];
    }
}
