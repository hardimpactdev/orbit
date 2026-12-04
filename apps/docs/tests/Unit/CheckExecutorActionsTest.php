<?php

declare(strict_types=1);

use Symfony\Component\Process\Process;

it('documents the minimum agent for each firewall action', function (): void {
    $reference = (string) file_get_contents(dirname(__DIR__, 4).'/docs/reference/executor.md');
    preg_match_all('/^\| `(ufw\.[a-z_.]+)` \| `([0-9.]+)` \|$/m', $reference, $rows);

    expect(array_combine($rows[1], $rows[2]))->toMatchArray(['ufw.ensure_rule' => '0.16.0', 'ufw.rule.list' => '0.53.0']);
});

it('keeps every executor action to a built catalogue row or a line of the shrinking list', function (array $patches, int $exitCode, string $message, array $files = [], ?string $absent = null): void {
    $process = new Process(['node', '-', dirname(__DIR__, 4), json_encode($patches, JSON_THROW_ON_ERROR), json_encode($files, JSON_THROW_ON_ERROR)], env: ['BASE' => 'base']);
    // The base commit's lists are the lists on disk, read before any patch. PHP still reads the patched signer. Each added
    // file, a fixture under tests/Fixtures, appears in its folder's listing at its path.
    $process->setInput(<<<'JS'
const fs = require('node:fs')
const child = require('node:child_process')
const path = require('node:path')
const read = fs.readFileSync
const list = fs.readdirSync
const run = child.execFileSync
const root = process.argv[2]
const patches = JSON.parse(process.argv[3])
const files = Object.fromEntries(Object.entries(JSON.parse(process.argv[4])).map(([file, fixture]) => [`${root}/${file}`, read(`${root}/${fixture}`, 'utf8')]))
child.execFileSync = (command, args, options) => command === 'git' ? (args[0] === 'show' ? read(`${root}/${args[1].replace(/^[^:]*:/, '')}`, 'utf8') : '') : run(command, args, options)
// Each added file, and each folder on its way, appears in its parent's listing; a folder of added files alone lists them.
fs.readdirSync = function (dir, ...args) {
  let entries = []
  try { entries = list.call(this, dir, ...args) } catch (error) { if (!Object.keys(files).some((file) => file.startsWith(`${dir}/`))) throw error }
  const names = new Set(entries.map((entry) => entry.name))
  for (const file of Object.keys(files)) {
    if (!file.startsWith(`${dir}/`)) continue
    const [name, ...rest] = file.slice(String(dir).length + 1).split('/')
    if (names.has(name)) continue
    names.add(name)
    entries.push({ name, isDirectory: () => rest.length > 0, isFile: () => rest.length === 0 })
  }
  return entries
}
fs.readFileSync = function (file, ...args) {
  let text = files[String(file)] ?? read.call(this, file, ...args)
  for (const [name, search, replace] of patches) if (String(file).endsWith(name)) text = text.replace(search, replace)
  return text
}
require(root + '/bin/check-executor-actions')
JS);
    $process->run();

    expect($process->getExitCode())->toBe($exitCode, $process->getOutput().$process->getErrorOutput())
        ->and($process->getOutput())->toContain($message);
    if ($absent !== null) {
        expect($process->getOutput())->not->toContain($absent);
    }
})->with(function (): array {
    // Every anchor comes from the files as they are, so a new action, row or list line never breaks a case.
    $root = dirname(__DIR__, 4);
    $source = (string) file_get_contents("$root/apps/agent/crates/executor-core/src/action.rs");
    $page = (string) file_get_contents("$root/docs/reference/executor.md");
    $lines = static fn (string $file): array => array_values(array_filter(array_map('trim', explode("\n", (string) file_get_contents("$root/docs/reference/$file"))), static fn (string $line): bool => $line !== '' && ! str_starts_with($line, '#')));
    $allowed = $lines('executor-literals-allowed.txt');
    $literals = $lines('executor-literals-predating.txt');
    // The first predating literal: [path, word, count].
    $first = preg_split('/\s+/', $literals[0]) ?: throw new RuntimeException('no predating literal');
    $positive = 'apps/docs/tests/Fixtures/ExecutorLiterals/positive.rs';
    $negative = 'apps/docs/tests/Fixtures/ExecutorLiterals/negative.rs';
    $predating = array_values(array_filter(array_map('trim', explode("\n", (string) file_get_contents("$root/docs/reference/executor-actions-predating.txt"))), static fn (string $line): bool => $line !== '' && ! str_starts_with($line, '#')));
    // The rows of the actions! table: [line, variant, name].
    $table = substr($source, (int) strpos($source, "\nactions! {\n"));
    preg_match_all('/^    (\w+) = "([a-z0-9_.]+)", \w+, \w+(?:, \w+)*;$/m', substr($table, 0, (int) strpos($table, "\n}\n")), $rows, PREG_SET_ORDER);
    $rows !== [] || throw new RuntimeException('no actions! table rows');
    // The catalogue rows: a row's first cell names its primitive, its third cell its state.
    $catalogue = substr($page, (int) strpos($page, "\n### The catalogue\n"));
    $catalogue = substr($catalogue, 0, (int) strpos($catalogue, "\n### ", 1));
    $lines = array_values(array_filter(explode("\n", $catalogue), static fn (string $line): bool => preg_match('/^\| `[a-z0-9_.]+`/', $line) === 1));
    $built = $planned = [];
    foreach ($lines as $line) {
        $cells = array_map('trim', explode('|', $line));
        $name = trim($cells[1], '`');
        if (str_starts_with($cells[3], 'Built')) {
            $built[$name] = $line;
        } elseif (preg_match('/^(instance|route|process|schedule|task|project|node|orbit|t3)s?[._]/', $name) !== 1) {
            $planned[$name] ??= $line;
        }
    }
    $builtRow = current(array_filter($rows, static fn (array $row): bool => isset($built[$row[2]]))) ?: throw new RuntimeException('no built row');
    // A listed action other than the list's first line, so its line is matched whole, between two line breaks.
    $listedRow = current(array_filter($rows, static fn (array $row): bool => in_array($row[2], array_slice($predating, 1), true))) ?: throw new RuntimeException('no listed row');
    // With every catalogue row built, the planned cases add a planned row of their own, in name order.
    $plannedRow = [];
    if ($planned === []) {
        $line = '| `disk.quota.ensure` | One disk quota | Planned | |';
        $after = current(array_filter(array_keys($built), static fn (string $name): bool => strcmp($name, 'disk.quota.ensure') > 0)) ?: throw new RuntimeException('no built row after disk.quota.ensure');
        $plannedRow = [['/executor.md', "\n{$built[$after]}\n", "\n$line\n{$built[$after]}\n"]];
        $planned['disk.quota.ensure'] = $line;
    }
    $plannedName = (string) array_key_first($planned);
    $firstLine = "\n{$predating[0]}\n";
    // A new table row goes before the first row whose name sorts after it, so only the case's own problem shows.
    $insert = static function (string $name, string $line) use ($rows): array {
        $next = current(array_filter($rows, static fn (array $row): bool => strcmp($row[2], $name) > 0));

        return $next === false ? ['/action.rs', "\n}\n\n/// How the executor", "\n$line\n}\n\n/// How the executor"] : ['/action.rs', "\n{$next[0]}\n", "\n$line\n{$next[0]}\n"];
    };
    $signed = static fn (string $name): array => ['/ExecutorOrderSigner.php', "public const array Actions = [\n", "public const array Actions = [\n        '$name',\n"];
    $unsigned = static fn (string $name): array => ['/ExecutorOrderSigner.php', "        '$name',\n", ''];
    $builtLine = $built[$builtRow[2]];
    $secondBuilt = (string) current(array_filter(array_keys($built), static fn (string $name): bool => $name !== $builtRow[2]));

    return [
        'the tree as it is' => [[], 0, 'all executor actions ok'],
        'a row indented as the parse cannot read' => [[['/action.rs', "\n{$builtRow[0]}\n", "\n    {$builtRow[0]}\n"]], 1, 'of the actions! table reads as neither a doc comment nor'],
        'a row wrapped over two lines' => [[$insert('disk.trim', "    DiskTrim =\n        \"disk.trim\", Host, Node;")], 1, 'of the actions! table reads as neither a doc comment nor'],
        'a name with an upper-case letter' => [[['/action.rs', "\"{$builtRow[2]}\"", '"'.ucfirst($builtRow[2]).'"']], 1, ucfirst($builtRow[2]).': an action name holds only lower-case letters'],
        'a row out of wire-name order' => [[['/action.rs', "\n}\n\n/// How the executor", "\n    AaaFirst = \"aaa.first\", Host, Node;\n}\n\n/// How the executor"], $signed('aaa.first')], 1, 'aaa.first is not in wire-name order'],
        'a hand-written ALL' => [[['/action.rs', 'pub const ALL: &[Self] = &[$(Self::$variant,)*];', "pub const ALL: &[Self] = &[Self::{$builtRow[1]}];"]], 1, 'the actions! macro no longer expands `pub const ALL'],
        'a name() of one constant' => [[['/action.rs', '$(Self::$variant => $name,)*', "\$(Self::\$variant => \"{$builtRow[2]}\",)*"]], 1, 'the actions! macro no longer expands `$(Self::$variant => $name,)*`'],
        'a concept with a plural or an underscore' => [[$insert('route_publish', '    RoutePublish = "route_publish", Host, Node;'), $signed('route_publish')], 1, 'route_publish: an action is not named after an Orbit concept'],
        'a list line that also has a row' => [[['/executor-actions-predating.txt', $firstLine, $firstLine.$builtRow[2]."\n"]], 1, "{$builtRow[2]} has a catalogue row; remove the line"],
        'an action and its line removed together' => [[
            ['/action.rs', "\n{$listedRow[0]}\n", "\n"],
            $unsigned($listedRow[2]),
            ['/executor-actions-predating.txt', "\n{$listedRow[2]}\n", "\n"],
        ], 0, 'all executor actions ok'],
        'a new action without a row' => [[...$plannedRow, $insert($plannedName, "    PlannedOne = \"$plannedName\", Host, Node;"), $signed($plannedName)], 1, "$plannedName: the catalogue in docs/reference/executor.md still says Planned"],
        'a new action that no row names' => [[$insert('disk.trim', '    DiskTrim = "disk.trim", Host, Node;'), $signed('disk.trim')], 1, 'disk.trim: no catalogue row'],
        'a new action named after an Orbit concept' => [[$insert('instance.rename', '    InstanceRename = "instance.rename", Instance, Instance;'), $signed('instance.rename')], 1, 'instance.rename: an action is not named after an Orbit concept'],
        'a new line in the list' => [[
            $insert('instance.rename', '    InstanceRename = "instance.rename", Instance, Instance;'),
            $signed('instance.rename'),
            ['/executor-actions-predating.txt', $firstLine, $firstLine."instance.rename\n"],
        ], 1, 'instance.rename is new; the list may only shrink'],
        'a line for a deleted action' => [[['/action.rs', "\n{$listedRow[0]}\n", "\n"], $unsigned($listedRow[2])], 1, "{$listedRow[2]} is no action; remove the line"],
        'a planned row marked built' => [[
            ...$plannedRow,
            $insert($plannedName, "    PlannedOne = \"$plannedName\", Host, Node;"),
            $signed($plannedName),
            ['/executor.md', $planned[$plannedName], (string) preg_replace('/\| Planned([^|]*)\|/', '| Built$1|', $planned[$plannedName], 1)],
        ], 0, 'all executor actions ok'],
        'a signer entry commented out' => [[['/ExecutorOrderSigner.php', "        '{$builtRow[2]}',\n", "        // '{$builtRow[2]}',\n"]], 1, "Actions lacks {$builtRow[2]}"],
        'an unknown double-quoted signer entry' => [[['/ExecutorOrderSigner.php', "public const array Actions = [\n", "public const array Actions = [\n        \"disk.trim\",\n"]], 1, 'Actions names disk.trim, which the executor lacks'],
        'a known signer entry double-quoted' => [[['/ExecutorOrderSigner.php', "        '{$builtRow[2]}',\n", "        \"{$builtRow[2]}\",\n"]], 0, 'all executor actions ok'],
        'a signer entry twice' => [[$signed($builtRow[2])], 1, "Actions names {$builtRow[2]} twice"],
        'a catalogue row that names two primitives' => [[['/executor.md', $builtLine, str_replace("| `{$builtRow[2]}` |", "| `{$builtRow[2]}`, `$secondBuilt` |", $builtLine)]], 1, 'a catalogue row names one primitive'],
        'a catalogue row out of name order' => [[['/executor.md', "\n$builtLine\n", "\n"], ['/executor.md', "\n{$built[$secondBuilt]}\n", "\n{$built[$secondBuilt]}\n$builtLine\n"]], 1, 'is not in name order'],
        // The literal check: a fixture placed in an executor crate.
        'an Orbit literal in executor code' => [[], 1, 'apps/agent/crates/host/src/fixture.rs:6: "/etc/orbit/node-name" is an Orbit literal', ['apps/agent/crates/host/src/fixture.rs' => $positive]],
        'Orbit words only in comments, tests and allowed names' => [[], 0, 'all executor actions ok', ['apps/agent/crates/host/src/fixture.rs' => $negative]],
        'an Orbit literal in the predating crate' => [[], 0, 'all executor actions ok', ['apps/agent/crates/instance/src/fixture.rs' => $positive]],
        'an allowed name without a reason' => [[['/executor-literals-allowed.txt', "\n{$allowed[0]}", "\n".strtok($allowed[0], ' ')]], 1, strtok($allowed[0], ' ').' gives no reason'],
        'an allowed name that no literal uses' => [[['/executor-literals-allowed.txt', "\n{$allowed[0]}", "\n{$allowed[0]}\norbit-gone Nothing uses it."]], 1, 'no executor literal is orbit-gone; remove the line'],
        'a literal line that no literal matches' => [[['/executor-literals-predating.txt', "\n{$literals[0]}\n", "\n{$literals[0]}\napps/agent/crates/host/src/lib.rs orbit-gone 1\n"]], 1, 'no executor literal is apps/agent/crates/host/src/lib.rs orbit-gone; remove the line'],
        'a new line in the literal list' => [
            [['/executor-literals-predating.txt', "\n{$literals[0]}\n", "\n{$literals[0]}\napps/agent/crates/host/src/fixture.rs /etc/orbit/node-name 1\n"]],
            1,
            'apps/agent/crates/host/src/fixture.rs /etc/orbit/node-name is new; the list may only shrink',
            ['apps/agent/crates/host/src/fixture.rs' => $positive],
        ],
        // Test items and their children only, never a production sibling.
        'an empty string in a test before a production sibling' => [[], 1, 'apps/agent/crates/host/src/fixture.rs:9: "/etc/orbit/sibling" is an Orbit literal', ['apps/agent/crates/host/src/fixture.rs' => 'apps/docs/tests/Fixtures/ExecutorLiterals/empty-string-in-test.rs']],
        'an inline module made a test by its inner attribute' => [[], 1, 'fixture.rs:13: "/etc/orbit/after-inner" is an Orbit literal', ['apps/agent/crates/host/src/fixture.rs' => 'apps/docs/tests/Fixtures/ExecutorLiterals/inline-inner-test.rs'], 'ORBIT_INNER'],
        'cfg(all(test, ...)) is a test, cfg(any(test, ...)) is not' => [[], 1, 'fixture.rs:10: "/etc/orbit/any-test" is an Orbit literal', ['apps/agent/crates/host/src/fixture.rs' => 'apps/docs/tests/Fixtures/ExecutorLiterals/cfg-all-test.rs'], '/etc/orbit/all-test'],
        'a parameterized tokio::test' => [[], 0, 'all executor actions ok', ['apps/agent/crates/host/src/fixture.rs' => 'apps/docs/tests/Fixtures/ExecutorLiterals/tokio-test.rs']],
        'test modules by #[path], by file and with file-backed children' => [[], 0, 'all executor actions ok', [
            'apps/agent/crates/host/src/fixture.rs' => 'apps/docs/tests/Fixtures/ExecutorLiterals/path-test-parent.rs',
            'apps/agent/crates/host/src/fixture_checks.rs' => 'apps/docs/tests/Fixtures/ExecutorLiterals/path-test-child.rs',
            'apps/agent/crates/host/src/fixture_more_checks.rs' => 'apps/docs/tests/Fixtures/ExecutorLiterals/path-test-child.rs',
            'apps/agent/crates/host/src/fixture/tests.rs' => 'apps/docs/tests/Fixtures/ExecutorLiterals/test-module.rs',
            'apps/agent/crates/host/src/fixture/tests/child.rs' => 'apps/docs/tests/Fixtures/ExecutorLiterals/test-module-child.rs',
            'apps/agent/crates/host/src/fixture/inline/child.rs' => 'apps/docs/tests/Fixtures/ExecutorLiterals/test-module-child.rs',
        ]],
        // Every production file: build.rs, and a module #[path] loads from outside the crate.
        'an Orbit literal in build.rs' => [[], 1, 'apps/agent/crates/host/build.rs:4: "cargo:rustc-env=SETTINGS=/etc/orbit/build" is an Orbit literal', ['apps/agent/crates/host/build.rs' => 'apps/docs/tests/Fixtures/ExecutorLiterals/build.rs']],
        'an Orbit literal in a module #[path] loads' => [[], 1, 'apps/agent/shared/extra.rs:3: "/etc/orbit/extra" is an Orbit literal', [
            'apps/agent/crates/host/src/fixture.rs' => 'apps/docs/tests/Fixtures/ExecutorLiterals/path-production.rs',
            'apps/agent/shared/extra.rs' => 'apps/docs/tests/Fixtures/ExecutorLiterals/path-production-target.rs',
        ]],
        // The matcher: decoded values and the Instance, Node and API patterns.
        'an Orbit literal behind a newline escape' => [[], 1, 'fixture.rs:3: "ORBIT_NODE=7" is an Orbit literal', ['apps/agent/crates/host/src/fixture.rs' => 'apps/docs/tests/Fixtures/ExecutorLiterals/decoded.rs']],
        'an Orbit literal behind a hex escape' => [[], 1, 'fixture.rs:4: "ORBIT_HIDDEN" is an Orbit literal', ['apps/agent/crates/host/src/fixture.rs' => 'apps/docs/tests/Fixtures/ExecutorLiterals/decoded.rs']],
        'a Gateway API path' => [[], 1, 'fixture.rs:3: "/api/v1/nodes" is an Orbit literal', ['apps/agent/crates/host/src/fixture.rs' => 'apps/docs/tests/Fixtures/ExecutorLiterals/patterns.rs']],
        'a Node name pattern' => [[], 1, 'fixture.rs:4: "node-{id}" is an Orbit literal', ['apps/agent/crates/host/src/fixture.rs' => 'apps/docs/tests/Fixtures/ExecutorLiterals/patterns.rs']],
        'an app-instance- prefix' => [[], 1, 'fixture.rs:5: "app-instance-" is an Orbit literal', ['apps/agent/crates/host/src/fixture.rs' => 'apps/docs/tests/Fixtures/ExecutorLiterals/patterns.rs']],
        // An allowed word allows only itself.
        'a path that holds an allowed binary name' => [[], 1, 'fixture.rs:3: "/etc/orbit-agent/settings" is an Orbit literal', ['apps/agent/crates/host/src/fixture.rs' => 'apps/docs/tests/Fixtures/ExecutorLiterals/allowed-words.rs']],
        'a file name that holds an allowed binary name' => [[], 1, 'fixture.rs:4: "orbit-executor.settings" is an Orbit literal', ['apps/agent/crates/host/src/fixture.rs' => 'apps/docs/tests/Fixtures/ExecutorLiterals/allowed-words.rs']],
        // The inventory counts each file's word.
        'one more occurrence of a predating literal' => [[['/'.substr($first[0], strlen('apps/agent/crates/')), "\n", "\npub(crate) fn one_more() -> &'static str { \"{$first[1]}\" }\n"]], 1, "\"{$first[1]}\" is an Orbit literal"],
        'a predating count above the occurrences' => [[['/executor-literals-predating.txt', "\n{$literals[0]}\n", "\n{$first[0]} {$first[1]} ".($first[2] + 1)."\n"]], 1, "{$first[0]} {$first[1]} occurs {$first[2]} time(s), not ".($first[2] + 1)],
    ];
});
