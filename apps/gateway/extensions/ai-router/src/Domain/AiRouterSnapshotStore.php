<?php

declare(strict_types=1);

namespace Orbit\Extensions\AiRouter\Domain;

use Illuminate\Support\Facades\Log;
use JsonException;
use RuntimeException;

final readonly class AiRouterSnapshotStore
{
    public function __construct(
        private AiRouterCache $cache,
        private AiRouterPoolCompiler $compiler = new AiRouterPoolCompiler,
    ) {}

    /** The last collection time; a shared Valkey that cannot be read answers none, with a warning, so a status still reads. */
    public function lastCollectedAt(): ?string
    {
        try {
            return $this->snapshot()?->collectedAt;
        } catch (RuntimeException $exception) {
            Log::warning('ai-router read no snapshot: the shared cache could not be read.', ['exception' => $exception->getMessage()]);

            return null;
        }
    }

    public function snapshot(): ?AiRouterSnapshot
    {
        $encoded = $this->cache->get(AiRouterKeys::Snapshot);

        if (! is_string($encoded) || $encoded === '') {
            $accounts = $this->accounts();

            return $accounts === [] ? null : $this->compiler->compile($accounts, $this->collectedAt($accounts));
        }

        try {
            $decoded = json_decode($encoded, true, 512, JSON_THROW_ON_ERROR);
        } catch (JsonException) {
            return null;
        }

        return is_array($decoded) ? $this->hydrateSnapshot($decoded) : null;
    }

    /**
     * The snapshot the collector published, only when it is whole: a JSON object with its collection time and lists of accounts,
     * pools and models. Unlike self::snapshot it synthesizes nothing from raw accounts and reads no malformed part as empty, so a
     * removal it implies is the router's own (docs/decisions/0274-provision-routed-agent-clients-on-agent-nodes.md#r7-trigger).
     */
    public function authoritative(): ?AiRouterSnapshot
    {
        $encoded = $this->cache->get(AiRouterKeys::Snapshot);
        // The wire shape first, read as JSON objects, so `{}` is no empty list; then every row with the fields its hydration keeps,
        // so no row is dropped on the way and a removal is never one the data did not say.
        $wire = is_string($encoded) ? json_decode($encoded, false) : null;
        if (! $wire instanceof \stdClass || ! is_string($wire->collected_at ?? null)) {
            return null;
        }
        $required = ['accounts' => ['id', 'provider', 'label'], 'providers' => ['provider'], 'models' => ['id', 'provider']];
        foreach ($required as $part => $fields) {
            $rows = $wire->{$part} ?? null;
            if (! is_array($rows) || array_filter($rows, static fn (mixed $row): bool => ! $row instanceof \stdClass
                || array_filter($fields, static fn (string $field): bool => ! is_string($row->{$field} ?? null) || $row->{$field} === '') !== []) !== []) {
                return null;
            }
        }
        $decoded = json_decode((string) $encoded, true);
        $snapshot = is_array($decoded) ? $this->hydrateSnapshot($decoded) : null;
        // The pools it publishes and the pools its accounts make must agree: a published pool its accounts do not hold, or the
        // reverse, contradicts the removal it would imply.
        $published = array_values(array_unique(array_map(static fn (\stdClass $row): string => (string) $row->provider, $wire->providers)));
        $compiled = array_values(array_unique(array_map(static fn (AiRouterProviderPool $pool): string => $pool->provider, $snapshot->providers ?? [])));
        sort($published);
        sort($compiled);

        return $published === $compiled ? $snapshot : null;
    }

    /**
     * @return list<AiRouterAccount>
     */
    public function accounts(): array
    {
        $encoded = $this->cache->get(AiRouterKeys::Raw);

        if (! is_string($encoded) || $encoded === '') {
            return [];
        }

        try {
            $decoded = json_decode($encoded, true, 512, JSON_THROW_ON_ERROR);
        } catch (JsonException) {
            return [];
        }

        if (! is_array($decoded)) {
            return [];
        }

        $rows = is_array($decoded['accounts'] ?? null) ? $decoded['accounts'] : $decoded;
        $accounts = [];

        foreach ($rows as $row) {
            if (is_array($row)) {
                $account = $this->hydrateAccount($row);

                if ($account instanceof AiRouterAccount) {
                    $accounts[] = $account;
                }
            }
        }

        return $accounts;
    }

    /**
     * @param  list<AiRouterAccount>  $accounts
     * @param  list<AiRouterModel>|null  $models  Null keeps the models already stored in the snapshot.
     */
    public function write(array $accounts, string $collectedAt, ?array $models = null): AiRouterSnapshot
    {
        $offered = null;
        if ($models === null) {
            $stored = $this->snapshot();
            $models = $stored->models ?? [];
            $offered = $stored?->offered;
        }

        $compiled = $this->compiler->compile($accounts, $collectedAt, $models);
        $snapshot = $offered === null
            ? $compiled
            : new AiRouterSnapshot($compiled->accounts, $compiled->providers, $compiled->collectedAt, $compiled->models, $offered);
        $this->cache->put(AiRouterKeys::Raw, json_encode([
            'accounts' => array_map(static fn (AiRouterAccount $account): array => $account->toArray(), $accounts),
            'collected_at' => $collectedAt,
        ], JSON_THROW_ON_ERROR));
        $this->cache->put(AiRouterKeys::Snapshot, json_encode($snapshot->toArray(), JSON_THROW_ON_ERROR));

        return $snapshot;
    }

    /**
     * @param  array<array-key, mixed>  $data
     */
    private function hydrateSnapshot(array $data): AiRouterSnapshot
    {
        $accounts = [];

        foreach (is_array($data['accounts'] ?? null) ? $data['accounts'] : [] as $row) {
            if (is_array($row)) {
                $account = $this->hydrateAccount($row);

                if ($account instanceof AiRouterAccount) {
                    $accounts[] = $account;
                }
            }
        }

        $collectedAt = is_string($data['collected_at'] ?? null) ? $data['collected_at'] : null;
        $compiled = $this->compiler->compile($accounts, $collectedAt, $this->hydrateModels($data));
        $offered = $this->hydrateOffered($data);

        return $offered === null
            ? $compiled
            : new AiRouterSnapshot($compiled->accounts, $compiled->providers, $compiled->collectedAt, $compiled->models, $offered);
    }

    /**
     * @param  array<array-key, mixed>  $data
     * @return array<string, list<string>>|null
     */
    private function hydrateOffered(array $data): ?array
    {
        if (! is_array($data['offered'] ?? null)) {
            return null;
        }
        $offered = [];
        foreach ($data['offered'] as $provider => $ids) {
            if (! is_string($provider) || $provider === '' || ! is_array($ids)) {
                continue;
            }
            $valid = array_values(array_unique(array_filter($ids, static fn (mixed $id): bool => is_string($id) && $id !== '')));
            sort($valid);
            $offered[$provider] = $valid;
        }
        ksort($offered);

        return $offered;
    }

    /**
     * @param  array<array-key, mixed>  $data
     * @return list<AiRouterModel>
     */
    private function hydrateModels(array $data): array
    {
        $models = [];

        foreach (is_array($data['models'] ?? null) ? $data['models'] : [] as $row) {
            if (! is_array($row) || ! is_string($row['id'] ?? null) || $row['id'] === '' || ! is_string($row['provider'] ?? null) || $row['provider'] === '') {
                continue;
            }

            $models[] = new AiRouterModel($row['id'], $row['provider']);
        }

        return $models;
    }

    /**
     * @param  array<array-key, mixed>  $row
     */
    private function hydrateAccount(array $row): ?AiRouterAccount
    {
        if (! is_string($row['id'] ?? null) || ! is_string($row['provider'] ?? null) || ! is_string($row['label'] ?? null)) {
            return null;
        }

        $windows = [];

        foreach (is_array($row['windows'] ?? null) ? $row['windows'] : [] as $window) {
            if (! is_array($window) || ! is_string($window['label'] ?? null)) {
                continue;
            }

            $used = $window['used_percent'] ?? null;

            if (! is_int($used) && ! is_float($used)) {
                continue;
            }

            $windows[] = new AiRouterWindow(
                $window['label'],
                (float) $used,
                is_string($window['resets_at'] ?? null) ? $window['resets_at'] : null,
            );
        }

        return new AiRouterAccount(
            $row['id'],
            $row['provider'],
            $row['label'],
            ($row['disabled'] ?? false) === true,
            is_string($row['status'] ?? null) ? $row['status'] : null,
            $windows,
            is_string($row['error'] ?? null) ? $row['error'] : null,
        );
    }

    /**
     * @param  list<AiRouterAccount>  $accounts
     */
    private function collectedAt(array $accounts): ?string
    {
        return $accounts === [] ? null : date(DATE_ATOM);
    }
}
