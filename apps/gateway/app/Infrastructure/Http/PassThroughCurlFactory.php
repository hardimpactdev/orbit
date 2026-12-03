<?php

declare(strict_types=1);

namespace App\Infrastructure\Http;

use CurlHandle;
use GuzzleHttp\Handler\CurlFactory;
use GuzzleHttp\Handler\CurlFactoryInterface;
use GuzzleHttp\Handler\EasyHandle;
use Psr\Http\Message\RequestInterface;
use RuntimeException;
use SensitiveParameter;

/** Set the original origin-form request target after Guzzle configures the native handle. */
final readonly class PassThroughCurlFactory implements CurlFactoryInterface
{
    private CurlFactory $factory;

    public function __construct(#[SensitiveParameter] private string $target)
    {
        $this->factory = new CurlFactory(0);
    }

    /** @param array<string, mixed> $options */
    public function create(#[SensitiveParameter] RequestInterface $request, #[SensitiveParameter] array $options): EasyHandle
    {
        $target = $this->target;
        if ($target === '' || $target[0] !== '/' || strpbrk($target, " \r\n") !== false) {
            throw new RuntimeException('Invalid Gateway request target.');
        }

        $easy = $this->factory->create($request, $options);
        if (! $easy->handle instanceof CurlHandle || ! curl_setopt($easy->handle, CURLOPT_REQUEST_TARGET, $target)) {
            $this->factory->release($easy);

            throw new RuntimeException('Could not set the original Gateway request target.');
        }

        return $easy;
    }

    public function release(#[SensitiveParameter] EasyHandle $easy): void
    {
        $this->factory->release($easy);
    }
}
