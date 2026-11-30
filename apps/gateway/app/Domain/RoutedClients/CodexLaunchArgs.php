<?php

declare(strict_types=1);

namespace App\Domain\RoutedClients;

/**
 * Codex's `config.launchArgs` as Conn reads it: one string that Conn splits as a POSIX shell would, with no shell run, and appends
 * to `codex app-server` (docs/decisions/0274-provision-routed-agent-clients-on-agent-nodes.md#r1-one-mapping-in-the-ai-router-extension).
 * Conn ignores a JSON list there, so Codex then calls OpenAI.
 */
final class CodexLaunchArgs
{
    /** @param  list<string>  $arguments */
    public static function join(array $arguments): string
    {
        return implode(' ', array_map(static fn (string $argument): string => preg_match('~\A[A-Za-z0-9_.,:/=@%+-]+\z~', $argument) === 1
            ? $argument : "'".str_replace("'", "'\\''", $argument)."'", $arguments));
    }

    /**
     * The arguments of a `launchArgs` string, as Conn splits it: single quotes keep everything, double quotes keep all but a backslash
     * before `"`, `\`, `$` or a backtick, and a backslash outside quotes keeps the next character. Null for an unclosed quote.
     *
     * @return list<string>|null
     */
    public static function split(string $launchArgs): ?array
    {
        $arguments = [];
        $current = null;
        $length = strlen($launchArgs);
        for ($index = 0; $index < $length; $index++) {
            $character = $launchArgs[$index];
            if (ctype_space($character)) {
                if ($current !== null) {
                    $arguments[] = $current;
                    $current = null;
                }

                continue;
            }
            $current ??= '';
            if ($character === "'") {
                $end = strpos($launchArgs, "'", $index + 1);
                if ($end === false) {
                    return null;
                }
                $current .= substr($launchArgs, $index + 1, $end - $index - 1);
                $index = $end;
            } elseif ($character === '"') {
                for ($index++; ; $index++) {
                    if ($index >= $length) {
                        return null;
                    }
                    $inner = $launchArgs[$index];
                    if ($inner === '"') {
                        break;
                    }
                    if ($inner === '\\' && $index + 1 < $length && str_contains('"\\$`', $launchArgs[$index + 1])) {
                        $inner = $launchArgs[++$index];
                    }
                    $current .= $inner;
                }
            } elseif ($character === '\\') {
                if ($index + 1 >= $length) {
                    return null;
                }
                $current .= $launchArgs[++$index];
            } else {
                $current .= $character;
            }
        }
        if ($current !== null) {
            $arguments[] = $current;
        }

        return $arguments;
    }
}
