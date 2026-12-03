<?php

declare(strict_types=1);

namespace App\Actions\Ci;

/** Count actual predicate calls in the immutable stock action's full-list match. */
function array_filter(array $array, ?callable $callback = null, int $mode = 0): array
{
    if ($callback instanceof \Closure && $mode === 0) {
        $function = new \ReflectionFunction($callback);
        $captures = $function->getStaticVariables();
        if (isset($captures['name']) && $function->getFileName() === base_path('app/Actions/Ci/ShowCiRunnersAction.php')) {
            $visits = 0;
            $filtered = \array_filter($array, static function ($job) use ($callback, &$visits): bool {
                $visits++;

                return $callback($job);
            });
            \ciEvidence('stock-visits', ['name' => $captures['name'], 'records' => count($array), 'visits' => $visits]);

            return $filtered;
        }
    }

    return \array_filter($array, $callback, $mode);
}
