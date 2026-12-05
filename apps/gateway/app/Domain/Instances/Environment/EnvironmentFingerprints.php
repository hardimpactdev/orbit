<?php

declare(strict_types=1);

namespace App\Domain\Instances\Environment;

use App\Models\Instance;
use App\Models\Operation;
use App\Support\ValidatedData;
use Dotenv\Exception\InvalidFileException;
use Dotenv\Parser\Parser;

/**
 * Fingerprints of the values Orbit wrote into an Instance's `.env` (docs/cli/env/sync.mdx#on-a-container-instance). A container sync
 * removes an assignment only when its value has the fingerprint recorded for its key, so a line someone wrote by hand, replaced or
 * appended never goes. A fingerprint is HMAC-SHA256, under a per-Instance key derived from the application key, of the key name, a NUL
 * byte and the value as phpdotenv reads it; the Node writer (swamp/ansible/instance_env_keys.py) reads a line the same way. Neither a
 * value nor the key leaves the Gateway except in a vault copy.
 *
 * A run stages the fingerprints of the exact file or lines it is handed at its start (`stage`); its projection promotes those of the
 * keys the run proved it wrote (`staged`). So a fingerprint always belongs to a value Orbit wrote, never to one rendered later.
 */
final readonly class EnvironmentFingerprints
{
    /** The Instance's fingerprint key: 64 hex digits. It goes to the Node writer only inside a vault copy. */
    public function key(int $instanceId): string
    {
        return hash_hmac('sha256', 'orbit.environment-fingerprint.'.$instanceId, ValidatedData::string(config('app.key')));
    }

    /** The fingerprint of one value Orbit wrote for a key. */
    public function of(int $instanceId, string $key, #[\SensitiveParameter] string $value): string
    {
        return hash_hmac('sha256', $key."\0".$value, $this->key($instanceId));
    }

    /**
     * Each key's fingerprint in a rendered file or set of lines, by its value as phpdotenv reads it. A key assigned twice, or a file
     * phpdotenv refuses, gives none: only a value Orbit certainly wrote can match.
     *
     * @return array<string, string>
     */
    public function ofContent(int $instanceId, #[\SensitiveParameter] string $content): array
    {
        try {
            $entries = (new Parser)->parse($content);
        } catch (InvalidFileException) {
            return [];
        }
        $values = $twice = [];
        foreach ($entries as $entry) {
            $name = $entry->getName();
            if (array_key_exists($name, $values)) {
                $twice[$name] = true;
            }
            $values[$name] = $entry->getValue()->isDefined() ? $entry->getValue()->get()->getChars() : null;
        }
        $fingerprints = [];
        foreach ($values as $name => $value) {
            if (! isset($twice[$name]) && is_string($value)) {
                $fingerprints[$name] = $this->of($instanceId, $name, $value);
            }
        }
        ksort($fingerprints, SORT_STRING);

        return $fingerprints;
    }

    /** Stages the fingerprints of the whole file a run writes into its Instance (the Operation's target), and answers the file. */
    public function staging(Operation $operation, #[\SensitiveParameter] string $content): string
    {
        $this->stage($operation, $this->ofContent($operation->target_id, $content));

        return $content;
    }

    /**
     * Records the fingerprints of what a run is handed at its start, for its projection. One run per Instance holds the slot.
     *
     * @param  array<string, string>  $fingerprints
     */
    public function stage(Operation $operation, array $fingerprints): void
    {
        Instance::query()->whereKey($operation->target_id)->update(['environment_staged_fingerprints' => json_encode(
            ['operation' => $operation->id, 'keys' => (object) $fingerprints], JSON_THROW_ON_ERROR)]);
    }

    /**
     * The fingerprints the Operation's run start staged; none when no run of it staged, or another run staged since.
     *
     * @return array<string, string>
     */
    public function staged(Operation $operation, Instance $instance): array
    {
        $staged = $instance->environment_staged_fingerprints ?? [];
        if (($staged['operation'] ?? null) !== $operation->id || ! is_array($staged['keys'] ?? null)) {
            return [];
        }

        return array_filter($staged['keys'], is_string(...));
    }
}
