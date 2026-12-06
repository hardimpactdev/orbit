<?php

declare(strict_types=1);

namespace App\Domain\Schedules;

use App\Domain\Shared\ResourceOperationException;
use App\Models\Schedule;
use Illuminate\Support\Facades\DB;
use SensitiveParameter;

/**
 * Custody of the protected definition command. An admitted Run holds its own sealed snapshot.
 *
 * The material key (docs/reference/gateway-recovery.md#the-schedule-material-key) is made once by the Gateway itself, in its durable
 * state, and recorded by fingerprint. It is never made while stored commands exist, and a key whose fingerprint differs from the
 * recorded one is refused, so a lost or swapped key never silently orphans or replaces sealed commands. Phase 1 has no rotation.
 */
final class SchedulePrivateMaterial
{
    public const string KeyTable = 'schedule_native_material_key';

    /**
     * Makes the key when it is absent and nothing was ever sealed or recorded, then checks it. Returns null when the key is ready, or
     * why it is not: `missing` (absent while stored commands or a recorded fingerprint exist) or `invalid` (present but refused).
     */
    public function ensure(): ?string
    {
        if ($this->ready()) {
            return null;
        }
        $path = config()->string('orbit.schedule_material_key_file');
        if (! str_starts_with($path, '/') || file_exists($path) || is_link($path)) {
            return 'invalid';
        }
        if (DB::table('schedule_native_material')->exists() || DB::table(self::KeyTable)->exists()) {
            return 'missing';
        }
        self::create($path);

        return $this->ready() ? null : 'invalid';
    }

    public function ready(): bool
    {
        try {
            $key = $this->key();
            sodium_memzero($key);

            return true;
        } catch (ResourceOperationException) {
            return false;
        }
    }

    public function put(Schedule $schedule, string $revision, #[SensitiveParameter] string $command): void
    {
        $key = $this->key();
        $keyId = self::keyId($key);
        $record = random_bytes(SODIUM_CRYPTO_SECRETBOX_KEYBYTES);
        $plaintext = json_encode($this->identity($schedule, $revision) + ['command' => $command], JSON_THROW_ON_ERROR);
        try {
            DB::table('schedule_native_material')->insert([
                'schedule_id' => $schedule->id, 'revision' => $revision, 'key_id' => $keyId,
                'wrapped_key' => self::seal($record, $key), 'content' => self::seal($plaintext, $record),
            ]);
        } finally {
            sodium_memzero($key);
            sodium_memzero($record);
            sodium_memzero($plaintext);
        }
    }

    public function command(Schedule $schedule): string
    {
        $row = DB::table('schedule_native_definitions as definition')
            ->join('schedule_native_material as material', static function ($join): void {
                $join->on('material.schedule_id', 'definition.schedule_id')->on('material.revision', 'definition.material_revision');
            })
            ->where('definition.schedule_id', $schedule->id)
            ->first(['material.revision', 'material.wrapped_key', 'material.content', 'definition.command_sha256']);
        if ($row === null) {
            throw self::unavailable();
        }
        $key = $this->key();
        try {
            $record = self::open((string) $row->wrapped_key, $key);
            if (strlen($record) !== SODIUM_CRYPTO_SECRETBOX_KEYBYTES) {
                throw self::unavailable();
            }
            $plaintext = self::open((string) $row->content, $record);
            $document = json_decode($plaintext, true);
            $identity = $this->identity($schedule, (string) $row->revision);
            if (! is_array($document) || array_intersect_key($document, $identity) !== $identity
                || ! is_string($command = $document['command'] ?? null)
                || ! hash_equals((string) $row->command_sha256, hash('sha256', $command))) {
                throw self::unavailable();
            }

            return $command;
        } finally {
            sodium_memzero($key);
            if (isset($record)) {
                sodium_memzero($record);
            }
            if (isset($plaintext)) {
                sodium_memzero($plaintext);
            }
        }
    }

    /** @return array{uuid:string,node:int,owner:string,owner_id:int,revision:string} */
    private function identity(Schedule $schedule, string $revision): array
    {
        return ['uuid' => $schedule->id, 'node' => $schedule->host_node_id, 'owner' => $schedule->target_type,
            'owner_id' => $schedule->target_id, 'revision' => $revision];
    }

    private function key(): string
    {
        $path = config()->string('orbit.schedule_material_key_file');
        $file = str_starts_with($path, '/') && ! is_link($path) ? @fopen($path, 'rb') : false;
        if ($file === false) {
            throw self::unavailable();
        }
        try {
            $stat = fstat($file);
            if ($stat === false || ($stat['mode'] & 0177777) !== 0100600 || $stat['nlink'] !== 1 || $stat['uid'] !== posix_geteuid()) {
                throw self::unavailable();
            }
            $value = stream_get_contents($file, 46);
            $decoded = is_string($value) ? base64_decode(rtrim($value, "\n"), true) : false;
            if ($decoded === false || strlen($decoded) !== SODIUM_CRYPTO_SECRETBOX_KEYBYTES
                || ! in_array($value, [base64_encode($decoded), base64_encode($decoded)."\n"], true)
                || ! self::recognised(self::keyId($decoded))) {
                if (is_string($decoded)) {
                    sodium_memzero($decoded);
                }

                throw self::unavailable();
            }

            return $decoded;
        } finally {
            fclose($file);
        }
    }

    /** A public fingerprint of the key: never the key, and not usable to derive it. */
    private static function keyId(#[SensitiveParameter] string $key): string
    {
        return hash('sha256', 'orbit-schedule-material-key-id:'.$key);
    }

    /**
     * The recorded fingerprint must match. A key seen for the first time is recorded, unless a row was sealed with another one.
     */
    private static function recognised(string $keyId): bool
    {
        $recorded = DB::table(self::KeyTable)->where('id', 1)->value('key_id');
        if ($recorded === null) {
            if (DB::table('schedule_native_material')->whereNotNull('key_id')->where('key_id', '!=', $keyId)->exists()) {
                return false;
            }
            DB::table(self::KeyTable)->insertOrIgnore(['id' => 1, 'key_id' => $keyId, 'recorded_at' => now()]);
            $recorded = DB::table(self::KeyTable)->where('id', 1)->value('key_id');
        }

        return is_string($recorded) && hash_equals($recorded, $keyId);
    }

    /**
     * Writes a new key beside the target and links it into place, so two Gateways that share ORBIT_HOME (release containers) never
     * both write it: the link fails when the target exists, and the loser keeps the winner's key.
     */
    private static function create(string $path): void
    {
        $directory = dirname($path);
        $staging = $directory.'/.'.basename($path).'.'.bin2hex(random_bytes(8));
        $mask = umask(0077);
        $key = random_bytes(SODIUM_CRYPTO_SECRETBOX_KEYBYTES);
        try {
            $file = @fopen($staging, 'x');
            if ($file === false) {
                return;
            }
            try {
                $encoded = base64_encode($key)."\n";
                $written = fwrite($file, $encoded) === strlen($encoded) && fflush($file) && fsync($file);
                sodium_memzero($encoded);
            } finally {
                fclose($file);
            }
            if ($written && chmod($staging, 0600)) {
                @link($staging, $path);
            }
        } finally {
            @unlink($staging);
            sodium_memzero($key);
            umask($mask);
        }
    }

    private static function seal(#[SensitiveParameter] string $plaintext, #[SensitiveParameter] string $key): string
    {
        $nonce = random_bytes(SODIUM_CRYPTO_SECRETBOX_NONCEBYTES);

        return base64_encode($nonce.sodium_crypto_secretbox($plaintext, $nonce, $key));
    }

    private static function open(string $sealed, #[SensitiveParameter] string $key): string
    {
        $bytes = base64_decode($sealed, true);
        $prefix = SODIUM_CRYPTO_SECRETBOX_NONCEBYTES;
        $plaintext = $bytes !== false && strlen($bytes) >= $prefix + SODIUM_CRYPTO_SECRETBOX_MACBYTES
            ? sodium_crypto_secretbox_open(substr($bytes, $prefix), substr($bytes, 0, $prefix), $key)
            : false;
        if ($plaintext === false) {
            throw self::unavailable();
        }

        return $plaintext;
    }

    private static function unavailable(): ResourceOperationException
    {
        return new ResourceOperationException('schedule.target_unavailable', 'The Schedule command is unavailable.', 503);
    }
}
