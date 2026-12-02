<?php

declare(strict_types=1);

/**
 * Finds any reference to `Orbit\Extensions` in PHP source, resolving single, grouped, and aliased `use` imports
 * as well as inline qualified/fully-qualified names while ignoring comments and string literals.
 *
 * @return list<string>
 */
function findExtensionBoundaryViolations(string $contents, string $label): array
{
    $tokens = PhpToken::tokenize($contents);
    $count = count($tokens);
    $violations = [];
    /** @var array<string, string> $aliases lowercase alias => FQN */
    $aliases = [];

    $nextSignificant = static function (int $i) use ($tokens, $count): int {
        while ($i < $count && in_array($tokens[$i]->id, [T_WHITESPACE, T_COMMENT, T_DOC_COMMENT], true)) {
            $i++;
        }

        return $i;
    };

    $readName = static function (int $i) use ($tokens, $count): array {
        $name = '';
        while ($i < $count && in_array($tokens[$i]->id, [T_STRING, T_NAME_QUALIFIED, T_NAME_FULLY_QUALIFIED, T_NS_SEPARATOR], true)) {
            $name .= $tokens[$i]->text;
            $i++;
        }

        return [ltrim($name, '\\'), $i];
    };

    $isExtensionFqn = static fn (string $fqn): bool => str_starts_with(strtolower($fqn), 'orbit\\extensions\\')
        || strtolower($fqn) === 'orbit\\extensions';

    $braceDepth = 0;
    for ($i = 0; $i < $count; $i++) {
        $token = $tokens[$i];
        if (in_array($token->id, [T_WHITESPACE, T_COMMENT, T_DOC_COMMENT, T_CONSTANT_ENCAPSED_STRING, T_ENCAPSED_AND_WHITESPACE], true)) {
            continue;
        }
        if ($token->text === '{') {
            $braceDepth++;

            continue;
        }
        if ($token->text === '}') {
            $braceDepth = max(0, $braceDepth - 1);

            continue;
        }

        // Top-level namespace `use` declarations (single, comma-separated, aliased, or grouped `use Prefix\{A, B};`).
        if ($token->id === T_USE && $braceDepth === 0) {
            $j = $nextSignificant($i + 1);
            if ($j < $count && in_array($tokens[$j]->id, [T_FUNCTION, T_CONST], true)) {
                $j = $nextSignificant($j + 1);
            }
            $line = $token->line;
            while ($j < $count && $tokens[$j]->text !== ';') {
                [$base, $j] = $readName($j);
                $j = $nextSignificant($j);
                if ($j < $count && $tokens[$j]->text === '{') {
                    // Grouped use: `use Orbit\{Extensions\Conn\Models\ConnModelPrice as P};`
                    $prefix = rtrim($base, '\\');
                    $j = $nextSignificant($j + 1);
                    while ($j < $count && $tokens[$j]->text !== '}') {
                        if (in_array($tokens[$j]->id, [T_FUNCTION, T_CONST], true)) {
                            $j = $nextSignificant($j + 1);
                        }
                        [$sub, $j] = $readName($j);
                        $fqn = $prefix !== '' ? $prefix.'\\'.$sub : $sub;
                        $j = $nextSignificant($j);
                        $alias = str_contains($sub, '\\') ? substr($sub, (int) strrpos($sub, '\\') + 1) : $sub;
                        if ($j < $count && $tokens[$j]->id === T_AS) {
                            $j = $nextSignificant($j + 1);
                            if ($j < $count) {
                                $alias = $tokens[$j]->text;
                                $j = $nextSignificant($j + 1);
                            }
                        }
                        if ($isExtensionFqn($fqn)) {
                            $violations[] = "{$label}:{$line} -> use {$fqn}";
                        } elseif (strtolower($fqn) === 'orbit') {
                            $aliases[strtolower($alias)] = $fqn;
                        }
                        if ($j < $count && $tokens[$j]->text === ',') {
                            $j = $nextSignificant($j + 1);
                        }
                    }
                    $j = $nextSignificant($j + 1); // skip '}'
                } else {
                    $alias = str_contains($base, '\\') ? substr($base, (int) strrpos($base, '\\') + 1) : $base;
                    if ($j < $count && $tokens[$j]->id === T_AS) {
                        $j = $nextSignificant($j + 1);
                        if ($j < $count) {
                            $alias = $tokens[$j]->text;
                            $j = $nextSignificant($j + 1);
                        }
                    }
                    if ($isExtensionFqn($base)) {
                        $violations[] = "{$label}:{$line} -> use {$base}";
                    } elseif (strtolower($base) === 'orbit') {
                        $aliases[strtolower($alias)] = $base;
                    }
                }
                if ($j < $count && $tokens[$j]->text === ',') {
                    $j = $nextSignificant($j + 1);
                }
            }
            $i = $j;

            continue;
        }

        if (in_array($token->id, [T_NAME_QUALIFIED, T_NAME_FULLY_QUALIFIED], true)) {
            $norm = ltrim($token->text, '\\');
            if ($isExtensionFqn($norm)) {
                $violations[] = "{$label}:{$token->line} -> {$token->text}";

                continue;
            }
            if ($token->id === T_NAME_QUALIFIED && str_contains($norm, '\\')) {
                [$head, $rest] = explode('\\', $norm, 2);
                $headKey = strtolower($head);
                if (isset($aliases[$headKey])) {
                    $resolved = $aliases[$headKey].'\\'.$rest;
                    if ($isExtensionFqn($resolved)) {
                        $violations[] = "{$label}:{$token->line} -> {$token->text} (resolves to {$resolved})";
                    }
                }
            }
        }
    }

    return $violations;
}

it('proves core App code never uses Orbit\\Extensions', function (): void {
    $appDir = dirname(__DIR__, 3).'/app';
    $iterator = new RecursiveIteratorIterator(new RecursiveDirectoryIterator($appDir));
    $violations = [];

    /** @var SplFileInfo $file */
    foreach ($iterator as $file) {
        if (! $file->isFile() || $file->getExtension() !== 'php') {
            continue;
        }
        $contents = file_get_contents($file->getPathname());
        if ($contents === false || stripos($contents, 'orbit') === false) {
            continue;
        }
        $relative = str_replace($appDir.'/', 'app/', $file->getPathname());
        $violations = [...$violations, ...findExtensionBoundaryViolations($contents, $relative)];
    }

    expect($violations)->toBe([]);
});

it('detects direct, grouped, aliased, and inline Orbit\\Extensions imports while ignoring comments and strings', function (): void {
    $direct = '<?php use Orbit\Extensions\Conn\Models\ConnModelPrice;';
    $grouped = '<?php use Orbit\{Extensions\Conn\Models\ConnModelPrice};';
    $aliased = '<?php use Orbit as O; $x = O\Extensions\Conn\Models\ConnModelPrice::class;';
    $inline = '<?php $x = \Orbit\Extensions\Conn\Models\ConnModelPrice::class;';
    $safe = '<?php // Orbit\Extensions\Conn\Models\ConnModelPrice'."\n".'$s = "Orbit\\Extensions\\Conn";';

    expect(findExtensionBoundaryViolations($direct, 'direct.php'))->not->toBeEmpty()
        ->and(findExtensionBoundaryViolations($grouped, 'grouped.php'))->not->toBeEmpty()
        ->and(findExtensionBoundaryViolations($aliased, 'aliased.php'))->not->toBeEmpty()
        ->and(findExtensionBoundaryViolations($inline, 'inline.php'))->not->toBeEmpty()
        ->and(findExtensionBoundaryViolations($safe, 'safe.php'))->toBe([]);
});
