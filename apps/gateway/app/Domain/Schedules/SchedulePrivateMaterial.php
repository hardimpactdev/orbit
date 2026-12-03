<?php

declare(strict_types=1);

namespace App\Domain\Schedules;

use App\Domain\Shared\ResourceOperationException;
use App\Models\Schedule;
use Illuminate\Support\Facades\DB;
use SensitiveParameter;

/** Custody of the protected definition command. An admitted Run holds its own sealed snapshot. */
final class SchedulePrivateMaterial
{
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
        $record = random_bytes(SODIUM_CRYPTO_SECRETBOX_KEYBYTES);
        $plaintext = json_encode($this->identity($schedule, $revision) + ['command' => $command], JSON_THROW_ON_ERROR);
        try {
            DB::table('schedule_native_material')->insert([
                'schedule_id' => $schedule->id, 'revision' => $revision,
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
                || ! in_array($value, [base64_encode($decoded), base64_encode($decoded)."\n"], true)) {
                throw self::unavailable();
            }

            return $decoded;
        } finally {
            fclose($file);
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
