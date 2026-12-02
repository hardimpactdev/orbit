<?php

declare(strict_types=1);

namespace App\Infrastructure\Engine;

use Illuminate\Support\Facades\Http;
use RuntimeException;

final readonly class BoundedArtifact
{
    public static function fetch(string $url, int $limit, bool $redirects = false): ?string
    {
        if (parse_url($url, PHP_URL_SCHEME) !== 'https') {
            return null;
        }
        $deadline = hrtime(true) + 5_000_000_000;
        try {
            $response = Http::connectTimeout(2)->timeout(5)->withOptions([
                'stream' => true, 'read_timeout' => 2,
                'allow_redirects' => $redirects ? ['max' => 3, 'protocols' => ['https']] : false,
            ])->get($url);
            $stream = $response->toPsrResponse()->getBody();
            try {
                $bytes = '';
                while ($response->ok() && ! $stream->eof() && strlen($bytes) <= $limit) {
                    if (hrtime(true) >= $deadline) {
                        return null;
                    }
                    $chunk = $stream->read($limit + 1 - strlen($bytes));
                    if ($chunk === '') {
                        return null;
                    }
                    $bytes .= $chunk;
                }

                return $bytes !== '' && strlen($bytes) <= $limit ? $bytes : null;
            } finally {
                $stream->close();
            }
        } catch (RuntimeException) {
            return null;
        }
    }
}
