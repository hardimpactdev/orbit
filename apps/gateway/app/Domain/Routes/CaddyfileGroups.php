<?php

declare(strict_types=1);

namespace App\Domain\Routes;

use App\Domain\Engine\EngineStepRefusal;
use App\Infrastructure\Caddy\Build\NodeCaddyfileRenderer;

/**
 * A Route's withdrawal applied to the Caddyfile a Node holds, by the rule of Swamp's merge (`merge_caddy`, `scope_family` and
 * `check_untouched` in swamp/ansible/module_utils/orbit_route_withdraw.py): the groups that the Gateway's renders before and after
 * the withdrawal disagree about are the Route's own, and only they change. Every other group, its bytes, its order and the global
 * options stay as the Node holds them, whichever writer put them there. An own group that holds neither render is a change outside
 * the Route and refuses `owned_revision_conflict`, as the guard always answered.
 */
final readonly class CaddyfileGroups
{
    /** The site groups of one scope (RouteCaddySiteSource): `<scope>`, `<scope>-dev`, `<scope>-bridge` and `<scope>-dev-bridge`. */
    private const string ScopeSuffix = '/-(?:dev-bridge|dev|bridge)\z/';

    /** The Caddyfile the Node holds without the Route: `$before` and `$after` are the Gateway's renders, `$live` the Node's bytes. */
    public static function withdraw(string $before, string $after, string $live, int $node): string
    {
        $original = self::sections($before, $node);
        $desired = self::sections($after, $node);
        if ($live === '') {
            if ($original[1] !== []) {
                self::conflict($node, 'holds no Caddyfile');
            }
            $live = $original[0];
        }
        $observed = self::sections($live, $node);
        // A withdrawal that leaves the global options alone keeps them as the Node holds them: a Node converge may have rebuilt them.
        $header = $original[0] === $desired[0] ? $observed[0] : $desired[0];
        if ($header === $desired[0] && ! in_array($observed[0], [$original[0], $desired[0]], true)) {
            self::conflict($node, 'has other global options');
        }
        $groups = $observed[1];
        foreach (array_keys($original[1] + $desired[1]) as $key) {
            $previous = $original[1][$key] ?? null;
            $wanted = $desired[1][$key] ?? null;
            if ($previous === $wanted) {
                continue;
            }
            $actual = $observed[1][$key] ?? null;
            if ($actual !== $previous && $actual !== $wanted) {
                self::conflict($node, 'holds site '.str_replace("\0", ' ', (string) $key).' in a form this Route did not write');
            }
            if ($wanted === null) {
                unset($groups[$key]);
            } else {
                $groups[$key] = $wanted;
            }
        }
        // The live groups of a withdrawn scope that neither render names: an older Orbit wrote them under another name of the scope.
        $family = self::family($original[1], $desired[1], $groups);
        $groups = array_diff_key($groups, array_flip($family));
        $composed = self::join($header, $groups);
        self::untouched($original[1], $desired[1], $family, $observed, self::sections($composed, $node), $node);

        return $composed;
    }

    /**
     * The global options and each group's blocks in file order, keyed `<source>\0<name>`, as `caddy_sections` splits them.
     *
     * @return array{string, array<string, list<string>>}
     */
    public static function sections(string $content, int $node): array
    {
        if (! str_starts_with($content, NodeCaddyfileRenderer::Marker."\n") || str_contains($content, "\0")) {
            self::conflict($node, 'is not an Orbit Caddyfile');
        }
        preg_match_all('/^# orbit: (\S+) ([^\r\n]+)\n/m', $content, $matches, PREG_OFFSET_CAPTURE | PREG_SET_ORDER);
        $header = rtrim(substr($content, 0, $matches === [] ? strlen($content) : $matches[0][0][1]), "\n")."\n";
        $groups = [];
        foreach ($matches as $index => $match) {
            $end = isset($matches[$index + 1]) ? $matches[$index + 1][0][1] : strlen($content);
            $groups["{$match[1][0]}\0{$match[2][0]}"][] = rtrim(substr($content, $match[0][1], $end - $match[0][1]), "\n")."\n";
        }

        return [$header, $groups];
    }

    /** @param array<string, list<string>> $groups */
    private static function join(string $header, array $groups): string
    {
        $blocks = array_merge(...array_values($groups));

        return $header.($blocks === [] ? '' : "\n".implode("\n", $blocks));
    }

    /**
     * @param  array<string, list<string>>  $before
     * @param  array<string, list<string>>  $after
     * @param  array<string, list<string>>  $live
     * @return list<string>
     */
    private static function family(array $before, array $after, array $live): array
    {
        $withdrawn = array_diff_key($before, $after);
        $family = [];
        foreach (array_keys($live) as $key) {
            [$source, $name] = explode("\0", (string) $key, 2);
            if (! isset($before[$key]) && ! isset($after[$key]) && isset($withdrawn[$source."\0".preg_replace(self::ScopeSuffix, '', $name)])) {
                $family[] = (string) $key;
            }
        }

        return $family;
    }

    /**
     * Refuses a composition that changes a group outside the Route's own, or the global options: checked apart from the merge.
     *
     * @param  array<string, list<string>>  $before
     * @param  array<string, list<string>>  $after
     * @param  list<string>  $family
     * @param  array{string, array<string, list<string>>}  $read
     * @param  array{string, array<string, list<string>>}  $result
     */
    private static function untouched(array $before, array $after, array $family, array $read, array $result, int $node): void
    {
        $owned = array_flip($family);
        foreach (array_keys($before) as $key) {
            if (! isset($after[$key])) {
                $owned[$key] = true;
            }
        }
        foreach (array_keys($read[1] + $result[1]) as $key) {
            if (! isset($owned[$key]) && ($read[1][$key] ?? null) !== ($result[1][$key] ?? null)) {
                self::conflict($node, 'would change site '.str_replace("\0", ' ', (string) $key).' outside this Route');
            }
        }
        if ($read[0] !== $result[0]) {
            self::conflict($node, 'would change its global options');
        }
    }

    private static function conflict(int $node, string $why): never
    {
        throw new EngineStepRefusal('owned_revision_conflict', "The Caddyfile on Node {$node} {$why}.");
    }
}
