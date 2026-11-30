<?php

declare(strict_types=1);

namespace App\Domain\RoutedClients;

/**
 * The desired routed clients of one agent Node: the router origin, the reference of the Node's router key, the routed providers that
 * have a Conn client, the CLIs to install (each with its Tool manager, package and recipe version), the Conn provider instances keyed by instance ID, and the router providers skipped for want
 * of a Conn client. One snapshot gives one profile, so its digest says whether a converge has work.
 */
final readonly class RoutedClientProfile
{
    /**
     * @param  list<string>  $providers
     * @param  list<array{tool: string, bin: string, path: string|null, manager: string, package: string, version: string|null}>  $clis
     * @param  array<string, array<string, mixed>>  $instances
     * @param  list<string>  $skipped
     * @param  array<string, array<string, mixed>>  $retired  The instance of each mapped client whose provider the router does not route,
     *                                                        disabled and whole, which the converge sends for an owned one.
     * @param  array<string, string>  $unavailable  Routed providers this Node cannot run, with the reason: `cli_unavailable_on_platform`.
     */
    public function __construct(
        public string $origin,
        public string $keyReference,
        public array $providers,
        public array $clis,
        public array $instances,
        public array $skipped,
        public array $retired = [],
        public array $unavailable = [],
    ) {}

    /**
     * @return array{origin: string, key_reference: string, providers: list<string>, clis: list<array{tool: string, bin: string, path: string|null, manager: string, package: string, version: string|null}>,
     *     instances: array<string, array<string, mixed>>, skipped: list<string>}
     */
    public function toArray(): array
    {
        return ['origin' => $this->origin, 'key_reference' => $this->keyReference, 'providers' => $this->providers, 'clis' => $this->clis,
            'instances' => $this->instances, 'skipped' => $this->skipped];
    }

    public function digest(): string
    {
        return hash('sha256', json_encode($this->toArray(), JSON_THROW_ON_ERROR | JSON_UNESCAPED_SLASHES));
    }
}
