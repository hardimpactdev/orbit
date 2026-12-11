"""Check that the static PHP CLI and FrankenPHP of one build load exactly the definition's extensions, the CLI its CLI-only ones,
and that both have mbstring's regex functions."""
import argparse
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile

VERSION = re.compile(r'[0-9]+\.[0-9]+')
PHP_VERSION = re.compile(r'[0-9]+\.[0-9]+\.[0-9]+')

# Prints a marker, the PHP version, the ini files PHP read, and what `php -m` prints, so both binaries are read the same way.
# PHP prints its startup warnings, such as an extension it cannot load, before the marker. FrankenPHP before PHP 8.6 runs
# PHP only from a script.
MARKER = 'orbit-static-php-probe'
PROBE = ("<?php echo '" + MARKER + "', \"\\n\", PHP_VERSION, \"\\n\", implode(', ', array_filter(array_map('trim', explode(',', php_ini_loaded_file() . ','"
         " . php_ini_scanned_files())))), \"\\n\"; foreach (get_loaded_extensions() as $e) echo $e, \"\\n\";"
         " foreach (get_loaded_extensions(true) as $e) echo $e, \"\\n\";\n")


# mbstring's regex functions, which `php -m` does not list apart from mbstring. Laravel 11 and 12 call mb_split.
REGEX_PROBE = "<?php echo function_exists('mb_split') && mb_split('\\s+', 'a  b') === ['a', 'b'] ? 'mb_split' : 'no mb_split', \"\\n\";\n"


# Under `php-cli`, FrankenPHP registers its own SAPI module. It is FrankenPHP, not an extension.
FRANKENPHP_MODULE = 'frankenphp-cli'


class StaticPhpError(Exception):
    """A binary that does not run, or reports another PHP or other extensions."""


def loaded(argv):
    """What PHP printed before the probe, the PHP_VERSION, the ini files read, and the sorted, lower-case extension names that
    one binary reports for the probe.

    It runs in an empty folder: `frankenphp php-cli` also looks for its ini file in the working folder."""
    with tempfile.TemporaryDirectory() as folder:
        script = os.path.join(folder, 'probe.php')
        with open(script, 'w', encoding='utf-8') as handle:
            handle.write(PROBE)
        run = subprocess.run([*argv, script], capture_output=True, text=True, check=False, stdin=subprocess.DEVNULL, timeout=60, cwd=folder)
    if run.returncode != 0:
        raise StaticPhpError(f'{" ".join(argv)} exited {run.returncode}: {run.stderr.strip() or run.stdout.strip()}')
    before, marker, after = run.stdout.partition(MARKER + '\n')
    lines = after.splitlines()
    if not marker or len(lines) < 2:
        raise StaticPhpError(f'{" ".join(argv)} did not run the probe: {run.stdout.strip() or run.stderr.strip()}')
    return ' '.join(before.split()), lines[0].strip(), lines[1].strip(), sorted({line.strip().lower() for line in lines[2:] if line.strip()})


def regex_problems(name, argv):
    """Why one binary lacks mbstring's regex functions: empty when mb_split splits on a regular expression."""
    with tempfile.TemporaryDirectory() as folder:
        script = os.path.join(folder, 'regex.php')
        with open(script, 'w', encoding='utf-8') as handle:
            handle.write(REGEX_PROBE)
        run = subprocess.run([*argv, script], capture_output=True, text=True, check=False, stdin=subprocess.DEVNULL, timeout=60, cwd=folder)
    answer = run.stdout.strip().splitlines()[-1:] if run.returncode == 0 else []
    return [] if answer == ['mb_split'] else [f'{name} lacks mb_split: mbstring was built without mbregex.']


def problems(name, startup, version, ini, extensions, php_version, expected):
    found = []
    if startup:
        found.append(f'{name} printed at startup: {startup}')
    # `frankenphp php-cli` takes the SAPI name `cli`, so it reads `php-cli.ini` and the scan folder, and it has no `-n`.
    # Its list is the build's only where its config path does not exist, as on a Node.
    if ini:
        found.append(f'{name} read {ini}; run the check where the build\'s config path does not exist.')
    if version != php_version:
        found.append(f'{name} reports PHP {version}, expected {php_version}.')
    missing = sorted(set(expected) - set(extensions))
    extra = sorted(set(extensions) - set(expected))
    if missing:
        found.append(f'{name} lacks {", ".join(missing)}.')
    if extra:
        found.append(f'{name} also loads {", ".join(extra)}.')
    return found


def check(php, frankenphp, php_version, extensions, modules, cli_extensions):
    """Every difference between the two binaries and the definition, as readable lines. Empty means the build matches.

    Both binaries load exactly the static extensions. The CLI, given each CLI-only extension from `modules`, loads exactly
    the static extensions and those: FrankenPHP never loads one, because only the CLI's ini names them."""
    expected = sorted({name.lower() for name in extensions})
    runs = [('php', [php, '-n'], expected), ('frankenphp', [frankenphp, 'php-cli'], expected)]
    if cli_extensions:
        files = [os.path.join(modules, f'{name}.so') for name in cli_extensions]
        runs.append((f'php with {", ".join(files)}', [php, '-n', *[arg for path in files for arg in ('-d', f'extension={path}')]],
                     sorted(set(expected) | {name.lower() for name in cli_extensions})))
    found = []
    for name, argv, wanted in runs:
        startup, version, ini, names = loaded(argv)
        if name == 'frankenphp':
            names = [module for module in names if module != FRANKENPHP_MODULE]
        found.extend(problems(name, startup, version, ini, names, php_version, wanted))
    for name, argv, _ in runs[:2]:
        found.extend(regex_problems(name, argv))
    return found


def check_definition(version, folder, definition):
    """Read another commit's definition.json strictly as data and verify both binaries against it.

    Lives in check.py (not build.py) so hardening the proof check does not perturb build.py's build id hash."""
    if not isinstance(version, str) or not VERSION.fullmatch(version):
        raise StaticPhpError(f'The version is not X.Y: {version!r}.')
    section = json.loads(Path(definition).read_text())
    versions = section.get('versions')
    if not isinstance(versions, dict) or version not in versions:
        raise StaticPhpError(f'The definition has no version {version!r}.')
    pin = versions[version]
    php_version = pin.get('php_version') if isinstance(pin, dict) else None
    if not isinstance(php_version, str) or not PHP_VERSION.fullmatch(php_version):
        raise StaticPhpError(f'versions.{version}.php_version is not X.Y.Z: {php_version!r}.')
    cli_extensions = section['cli_extensions']
    without = set(section['without']) | set(cli_extensions)
    extensions = [name for name in pin['extensions'] if name not in without]
    folder = Path(folder).resolve()
    problems_found = check(str(folder / 'php'), str(folder / 'frankenphp'), php_version, extensions,
                           str(folder.parent / 'modules'), cli_extensions)
    if problems_found:
        raise StaticPhpError('\n'.join(problems_found))


def main():
    parser = argparse.ArgumentParser(description='Check static PHP binaries against a definition.json read only as data.')
    parser.add_argument('--definition', required=True, type=Path)
    parser.add_argument('--version', required=True)
    parser.add_argument('--bin', required=True, type=Path)
    args = parser.parse_args()
    try:
        check_definition(args.version, args.bin, args.definition)
    except (StaticPhpError, KeyError, json.JSONDecodeError, OSError) as error:
        print(f'static-php-check: {error}', file=sys.stderr)
        return 1
    print(f'Static PHP {args.version} matches {args.definition}.')
    return 0


if __name__ == '__main__':
    sys.exit(main())


