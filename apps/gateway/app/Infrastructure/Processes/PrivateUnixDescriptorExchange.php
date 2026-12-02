<?php

declare(strict_types=1);

namespace App\Infrastructure\Processes;

use App\Support\ValidatedData;
use Closure;
use RuntimeException;
use Throwable;

/** A bounded request on an owner-only Unix socket, preceded by one SCM_RIGHTS descriptor. */
final readonly class PrivateUnixDescriptorExchange
{
    private const int MessageLimit = 4096;

    public function __construct(private CommandDeadline $deadline) {}

    /**
     * @param  resource  $descriptor
     * @param  array<string, mixed>  $request
     * @return array<string, mixed>
     */
    public function request(string $path, $descriptor, array $request): array
    {
        return $this->exchange($path, $descriptor, $request, null);
    }

    /**
     * @param  resource  $descriptor
     * @param  array<string,mixed>  $request
     * @param  Closure(): (array<string,mixed>|null)  $capture
     * @return array<string,mixed>
     */
    public function reserve(string $path, $descriptor, array $request, Closure $capture): array
    {
        return $this->exchange($path, $descriptor, $request, $capture);
    }

    /**
     * @param  resource  $descriptor
     * @param  array<string,mixed>  $request
     * @param  (Closure(): (array<string,mixed>|null))|null  $capture
     * @return array<string,mixed>
     */
    private function exchange(string $path, $descriptor, array $request, ?Closure $capture): array
    {
        $directory = dirname($path);
        clearstatcache(true, $path);
        $listener = @lstat($path);
        $parent = @stat($directory);
        $file = fstat($descriptor);
        if ($file === false || $listener === false || $parent === false || realpath($directory) !== $directory
            || ($listener['mode'] & 0170777) !== 0140600 || $listener['uid'] !== $file['uid']
            || ($parent['mode'] & 0170777) !== 0040700 || $parent['uid'] !== $file['uid']) {
            throw self::unavailable();
        }

        $body = json_encode($request, JSON_THROW_ON_ERROR)."\n";
        if (strlen($body) > self::MessageLimit) {
            throw self::unavailable();
        }

        $stream = @stream_socket_client('unix://'.$path, $errno, $error, $this->deadline->cap(1));
        if ($stream === false) {
            throw self::unavailable();
        }

        try {
            $timeout = $this->deadline->cap(15);
            stream_set_timeout($stream, (int) $timeout, (int) (($timeout - (int) $timeout) * 1_000_000));
            $socket = socket_import_stream($stream);
            if ($socket === false || @socket_sendmsg($socket, [
                'iov' => ['L'],
                'control' => [['level' => SOL_SOCKET, 'type' => SCM_RIGHTS, 'data' => [$descriptor]]],
            ], MSG_NOSIGNAL) !== 1 || @fwrite($stream, $body) !== strlen($body)) {
                throw self::unavailable();
            }
            $reply = self::reply($stream);
            if ($capture === null || ($reply['outcome'] ?? null) !== 'ready') {
                return $reply;
            }
            $failure = null;
            try {
                $apply = $capture();
            } catch (Throwable $exception) {
                $failure = $exception;
                $apply = null;
            }
            $frame = json_encode($apply ?? ['abort' => true], JSON_THROW_ON_ERROR)."\n";
            if (strlen($frame) > 4_194_304) {
                $apply = null;
                $frame = "{\"abort\":true}\n";
            }
            $timeout = $this->deadline->cap(15);
            stream_set_timeout($stream, (int) $timeout, (int) (($timeout - (int) $timeout) * 1_000_000));
            if (@fwrite($stream, $frame) !== strlen($frame)) {
                throw self::unavailable();
            }
            $reply = self::reply($stream);
            if ($apply === null && ($reply['outcome'] ?? null) !== 'declined') {
                throw self::unavailable();
            }
            if ($failure !== null) {
                throw $failure;
            }

            return $reply;
        } finally {
            fclose($stream);
        }
    }

    /** @param resource $stream
     * @return array<string,mixed>
     */
    private static function reply($stream): array
    {
        $line = @fgets($stream, self::MessageLimit + 1);
        if (! is_string($line) || ! str_ends_with($line, "\n")) {
            throw self::unavailable();
        }
        $reply = json_decode($line, true);
        if (! is_array($reply) || array_is_list($reply)) {
            throw self::unavailable();
        }

        return ValidatedData::object($reply);
    }

    private static function unavailable(): RuntimeException
    {
        return new RuntimeException('The private descriptor exchange did not return a valid response.');
    }
}
