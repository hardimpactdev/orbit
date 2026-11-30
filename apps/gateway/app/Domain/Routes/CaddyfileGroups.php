<?php

declare(strict_types=1);

namespace App\Domain\Routes;

use App\Domain\Engine\EngineStepRefusal;
use App\Infrastructure\Caddy\Build\NodeCaddyfileRenderer;

/**
 * A Route's withdrawal applied to the Caddyfile a Node holds, block by block, as Swamp's merge publish places a Route's own blocks
 * (`compose_publication` in swamp/ansible/module_utils/orbit_route_withdraw.py): the site blocks the Gateway's render before the
 * withdrawal holds and its render after it lacks are the Route's own. Each is cut out of the live bytes with the separator before
 * it, so every other byte keeps its place, whichever writer put it there and in whatever order: another Route's blocks, a sibling
 * block under the same `# orbit:` marker (a clone's main Route beside its web-root Route), blank lines and the global options.
 *
 * An own block the Node no longer holds is already withdrawn only when no block serves its names any more: an own block edited
 * outside the Route, or kept under another marker, still serves them and refuses `owned_revision_conflict` before any write.
 */
final readonly class CaddyfileGroups
{
    /** The Caddyfile the Node holds without the Route: `$before` and `$after` are the Gateway's renders, `$live` the Node's bytes. */
    public static function withdraw(string $before, string $after, string $live, int $node): string
    {
        $original = self::pieces($before, $node);
        $desired = self::pieces($after, $node);
        if ($live === '') {
            if (count($original) > 1) {
                self::conflict($node, 'holds no Caddyfile');
            }
            $live = $original[0]['text'];
        }
        $pieces = self::pieces($live, $node);
        // The global options stay as the Node holds them unless the withdrawal changes them.
        if ($original[0]['text'] !== $desired[0]['text']) {
            if (! in_array($pieces[0]['text'], [$original[0]['text'], $desired[0]['text']], true)) {
                self::conflict($node, 'has other global options');
            }
            $pieces[0] = [...$pieces[0], 'raw' => $desired[0]['text']];
        }
        $removed = self::without(array_slice($original, 1), array_slice($desired, 1));
        $added = self::without(array_slice($desired, 1), array_slice($original, 1));
        foreach ($removed as $block) {
            foreach ($pieces as $index => $piece) {
                if ($index > 0 && $piece['key'] === $block['key'] && $piece['text'] === $block['text']) {
                    // The block goes with the separator before it; the one after it now follows the piece before.
                    $pieces[$index - 1] = [...$pieces[$index - 1], 'gap' => $piece['gap']];
                    array_splice($pieces, $index, 1);
                    break;
                }
            }
        }
        foreach ($added as $block) {
            $at = count($pieces) - 1;
            foreach ($pieces as $index => $piece) {
                if ($index > 0 && $piece['key'] === $block['key']) {
                    $at = $index;
                }
            }
            $insert = ['key' => $block['key'], 'text' => $block['text'], 'raw' => $block['text'], 'gap' => $pieces[$at]['gap']];
            $pieces[$at] = [...$pieces[$at], 'gap' => "\n"];
            array_splice($pieces, $at + 1, 0, [$insert]);
        }
        $composed = implode('', array_map(static fn (array $piece): string => $piece['raw'].$piece['gap'], $pieces));
        // The hosts only the withdrawn blocks served must be served nowhere in what is left: the global options and any text before
        // the first marker included, whatever the scheme, port or indentation of the address that names them.
        $withdrawn = array_diff(array_merge([], ...array_map(static fn (array $block): array => self::hosts($block['text']), $removed)), self::hosts($after));
        $kept = array_intersect(self::hosts($composed), $withdrawn);
        if ($kept !== []) {
            $at = 'outside its site blocks';
            foreach (self::pieces($composed, $node) as $piece) {
                if ($piece['key'] !== null && array_intersect(self::hosts($piece['text']), $kept) !== []) {
                    $at = 'in site '.str_replace("\0", ' ', $piece['key']);
                }
            }
            self::conflict($node, 'still serves a host of this Route outside the blocks it wrote', 'still serves '.reset($kept).' '.$at.', which this Route did not write');
        }

        return $composed;
    }

    /**
     * The file as its global options, then each site block from its `# orbit:` marker, in file order: `raw` its bytes up to its
     * last line, `gap` the blank lines after it, `text` its lines as the writers compare them (one final newline).
     *
     * @return list<array{key: ?string, text: string, raw: string, gap: string}>
     */
    public static function pieces(string $content, int $node): array
    {
        if (! str_starts_with($content, NodeCaddyfileRenderer::Marker."\n") || str_contains($content, "\0")) {
            self::conflict($node, 'is not an Orbit Caddyfile');
        }
        preg_match_all('/^# orbit: (\S+) ([^\r\n]+)\n/m', $content, $matches, PREG_OFFSET_CAPTURE | PREG_SET_ORDER);
        $starts = [0, ...array_map(static fn (array $match): int => $match[0][1], $matches)];
        $pieces = [];
        foreach ($starts as $index => $start) {
            $segment = substr($content, $start, ($starts[$index + 1] ?? strlen($content)) - $start);
            $raw = rtrim($segment, "\n");
            $raw .= strlen($raw) < strlen($segment) ? "\n" : '';
            $pieces[] = ['key' => $index === 0 ? null : "{$matches[$index - 1][1][0]}\0{$matches[$index - 1][2][0]}",
                'text' => rtrim($segment, "\n")."\n", 'raw' => $raw, 'gap' => substr($segment, strlen($raw))];
        }

        return $pieces;
    }

    /**
     * The blocks of `$blocks` that `$others` lacks, each counted as often as it appears.
     *
     * @param  list<array{key: ?string, text: string, raw: string, gap: string}>  $blocks
     * @param  list<array{key: ?string, text: string, raw: string, gap: string}>  $others
     * @return list<array{key: ?string, text: string, raw: string, gap: string}>
     */
    private static function without(array $blocks, array $others): array
    {
        $left = [];
        foreach ($blocks as $block) {
            foreach ($others as $index => $other) {
                if ($other['key'] === $block['key'] && $other['text'] === $block['text']) {
                    unset($others[$index]);

                    continue 2;
                }
            }
            $left[] = $block;
        }

        return $left;
    }

    /**
     * The hosts a Caddyfile text serves, as Caddy reads its site addresses: each line that opens a block outside any other block,
     * whatever its indentation and whatever comment follows it, but the global options and a snippet. Each address loses its
     * scheme, path and port, so `https://shop.orbit:444` and `shop.orbit` are one host.
     *
     * @return list<string>
     */
    public static function hosts(string $text): array
    {
        $hosts = [];
        $depth = 0;
        foreach (explode("\n", $text) as $line) {
            [$line, $bare] = self::code($line);
            if ($line === '') {
                continue;
            }
            if ($depth === 0 && str_ends_with($line, '{') && ! str_starts_with($line, '(')) {
                foreach (preg_split('/[\s,]+/', rtrim(substr($line, 0, -1)), -1, PREG_SPLIT_NO_EMPTY) ?: [] as $address) {
                    $host = (string) preg_replace(['#\A[a-z][a-z0-9+.-]*://#i', '#/.*\z#', '#:\d*\z#'], '', $address);
                    if ($host !== '') {
                        $hosts[] = strtolower($host);
                    }
                }
            }
            $depth = max(0, $depth + substr_count($bare, '{') - substr_count($bare, '}'));
        }

        return array_values(array_unique($hosts));
    }

    /**
     * One line as Caddy's lexer reads it: a `#` that starts a token outside quotes or backticks starts a comment to the end of the
     * line. Answers the trimmed code, and the code without its quoted parts, whose braces open or close no block.
     *
     * @return array{string, string}
     */
    private static function code(string $line): array
    {
        $code = $bare = '';
        $quote = null;
        $escaped = false;
        foreach (str_split($line) as $char) {
            if ($quote !== null) {
                $code .= $char;
                if ($escaped) {
                    $escaped = false;
                } elseif ($char === '\\' && $quote === '"') {
                    $escaped = true;
                } elseif ($char === $quote) {
                    $quote = null;
                }

                continue;
            }
            if ($char === '#' && ($code === '' || ctype_space(substr($code, -1)))) {
                break;
            }
            if ($char === '"' || $char === '`') {
                $quote = $char;
            } else {
                $bare .= $char;
            }
            $code .= $char;
        }

        return [trim($code), $bare];
    }

    /** `$why` is a fixed phrase; `$found` may name what the live file holds, and stays out of the recorded detail. */
    private static function conflict(int $node, string $why, ?string $found = null): never
    {
        throw new EngineStepRefusal('owned_revision_conflict', "The Caddyfile on Node {$node} {$why}.", "The Caddyfile on Node {$node} ".($found ?? $why).'.');
    }
}
