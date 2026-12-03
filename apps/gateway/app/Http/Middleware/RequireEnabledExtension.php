<?php

declare(strict_types=1);

namespace App\Http\Middleware;

use App\Domain\Extensions\ExtensionStore;
use Closure;
use Illuminate\Http\Request;
use Symfony\Component\HttpFoundation\Response;

/**
 * Refuses an extension's operation while its switch is off. An extension's route group adds
 * `RequireEnabledExtension:<name>` ([Extensions](/reference/extensions#the-runtime-switch)).
 */
final readonly class RequireEnabledExtension
{
    public const string ErrorCode = 'extension.disabled';

    public function __construct(private ExtensionStore $extensions) {}

    public function handle(Request $request, Closure $next, string $extension): Response
    {
        if (! $this->extensions->enabled($extension)) {
            return self::disabled($extension);
        }

        return $next($request);
    }

    public static function disabled(string $extension): Response
    {
        return response()->json([
            'status' => 409,
            'error' => [
                'code' => self::ErrorCode,
                'message' => "The {$extension} extension is disabled.",
                'details' => [],
            ],
        ], 409);
    }
}
