#!/usr/bin/env python3
"""Build and check the static PHP CLI and FrankenPHP of the runtime folder. See docs/tech-stack.mdx (Static PHP build).

  tools/static-php/build.py definition [--github-output FILE]  # each version's build id, release tag, asset and URL, as JSON
  tools/static-php/build.py verify-pins                         # exit 1 when a recorded build id is not the definition's
  tools/static-php/build.py build --version X.Y --output DIR    # one static-php-cli build of both binaries, the CLI-only extensions and php.ini-production, packed with SHA256SUMS
  tools/static-php/build.py check [--definition FILE] --version X.Y --bin DIR  # exit 1 unless both binaries, and the CLI with modules/, load exactly the definition's extensions and have mb_split

tools/static-php/definition.json names the PHP release, FrankenPHP, the static-php-cli commit, each version's extensions (as
`php -m` lists them), the extensions left out and the CLI-only extensions. The build id is a digest of those, craft.yml and this
script, so any change to them needs a new build. static-php-cli resolves the library and extension sources at build time;
sources.json in the archive records each one. The published archive's SHA-256, which a later commit records in
`STATIC_PHP` (crates/agent/src/executor/roles/pins.rs), fixes the bytes.

Ported from hardimpactdev/orbit's bin/static-php-build (66bd35c). The one change: mbstring is built with its regex functions
(mbregex, on oniguruma), which Laravel 11 and 12 call as mb_split.
"""
import argparse
import gzip
import hashlib
import json
import os
from pathlib import Path
import re
import runpy
import shutil
import subprocess
import sys
import tarfile

HERE = Path(__file__).resolve().parent
DEFINITION = HERE / 'definition.json'
CRAFT = HERE / 'craft.yml'
CHECK = runpy.run_path(str(HERE / 'check.py'))
RELEASES = 'https://github.com/hardimpactdev/orbit-omega/releases/download'
PLATFORM = 'linux-x86_64'
# static-php-cli's Zig toolchain links everything statically except glibc, against glibc 2.17, so the binaries run on Ubuntu
# 26.04 and every newer glibc. The named CPU keeps the baseline x86_64 instructions; a native target would use the runner's.
TARGET = 'x86_64-linux-gnu.2.17'


VERSION = re.compile(r'[0-9]+\.[0-9]+')
PHP_VERSION = re.compile(r'[0-9]+\.[0-9]+\.[0-9]+')
TAG = re.compile(r'static-php-[0-9]+\.[0-9]+\.[0-9]+-[0-9a-f]{12}')


class BuildError(Exception):
    pass


def definitions(section=None):
    """Every static build the definition names, keyed by PHP version, with its computed build id and release names."""
    section = section or json.loads(DEFINITION.read_text())
    craft = hashlib.sha256(CRAFT.read_bytes()).hexdigest()
    script = hashlib.sha256(Path(__file__).read_bytes()).hexdigest()
    builds = {}
    for version, pin in section['versions'].items():
        # The release workflow passes these to shell commands and `gh release create`; only their strict forms are names.
        if not isinstance(version, str) or not VERSION.fullmatch(version):
            raise BuildError(f'versions has a key that is not X.Y: {version!r}')
        if not isinstance(pin.get('php_version'), str) or not PHP_VERSION.fullmatch(pin['php_version']):
            raise BuildError(f'versions.{version}.php_version is not X.Y.Z: {pin.get("php_version")!r}')
        cli_extensions = section['cli_extensions']
        extensions = [name for name in pin['extensions'] if name not in section['without'] + cli_extensions]
        inputs = {'php_version': pin['php_version'], 'frankenphp': section['frankenphp'], 'static_php_cli': section['static_php_cli'],
                  'extensions': extensions, 'cli_extensions': cli_extensions, 'craft_sha256': craft, 'script_sha256': script}
        build = hashlib.sha256(json.dumps(inputs, sort_keys=True, separators=(',', ':')).encode()).hexdigest()
        tag = f'static-php-{pin["php_version"]}-{build[:12]}'
        if not TAG.fullmatch(tag):
            raise BuildError(f'The release tag {tag!r} is malformed.')
        asset = f'{tag}-{PLATFORM}.tar.gz'
        builds[version] = {**inputs, 'version': version, 'build': build, 'tag': tag, 'asset': asset, 'url': f'{RELEASES}/{tag}/{asset}',
                           'recorded': {'build': pin['build'], 'url': pin['url']}}
    return builds


def verify_pins():
    stale = [f'versions.{version}.{key} is {item["recorded"][key]}, but the definition gives {item[key]}.'
             for version, item in definitions().items() for key in ('build', 'url') if item['recorded'][key] != item[key]]
    if stale:
        raise BuildError('Record the new build id and URL in definition.json; point STATIC_PHP at them once main publishes the build:\n  ' + '\n  '.join(stale))
    print('Every static PHP pin names its definition.')


def run(argv, **kwargs):
    print('+', ' '.join(str(arg) for arg in argv), flush=True)
    subprocess.run([str(arg) for arg in argv], check=True, stdin=subprocess.DEVNULL, **kwargs)


def fetch(repository, ref, destination):
    """One commit or tag of a GitHub repository, without history."""
    destination.mkdir(parents=True)
    run(['git', 'init', '--quiet', destination])
    run(['git', '-C', destination, 'fetch', '--quiet', '--depth', '1', f'https://github.com/{repository}.git', ref])
    run(['git', '-C', destination, 'checkout', '--quiet', 'FETCH_HEAD'])


def craft(item, frankenphp):
    text = CRAFT.read_text()
    for key, value in {'PHP_VERSION': item['php_version'], 'EXTENSIONS': ','.join(spc_names(item['extensions'])),
                       'SHARED_EXTENSIONS': ','.join(spc_names(item['cli_extensions'])), 'FRANKENPHP_SOURCE': str(frankenphp)}.items():
        text = text.replace(f'@{key}@', value)
    if re.search(r'@[A-Z_]+@', text):
        raise BuildError('craft.yml has a value the build does not fill.')
    return text


def spc_names(extensions):
    """The definition lists modules as `php -m` does; static-php-cli names the extensions to build. Built-in modules need no name.

    `php -m` shows mbstring's regex functions (mb_split, mb_ereg) as part of mbstring, but static-php-cli configures PHP with
    --disable-mbregex unless the extension `mbregex` is named too. Laravel 11 and 12 call mb_split, so mbstring always brings it."""
    builtin = {'core', 'date', 'hash', 'json', 'lexbor', 'libxml', 'pcre', 'random', 'reflection', 'spl', 'standard', 'uri'}
    renamed = {'zend opcache': ['opcache'], 'mbstring': ['mbstring', 'mbregex']}
    return [spc for name in extensions if name not in builtin for spc in renamed.get(name, [name])]


def build_env(environ):
    """The environment of `spc craft`: static-php-cli picks its toolchain from SPC_TARGET before it reads craft.yml."""
    return {**environ, 'SPC_TARGET': TARGET, 'SPC_TOOLCHAIN': ''}


def build(version, output):
    item = definitions()[version]
    output = output.resolve()
    work = output / 'work'
    if work.exists():
        shutil.rmtree(work)
    fetch('crazywhalecc/static-php-cli', item['static_php_cli'], work / 'static-php-cli')
    fetch('php/frankenphp', f'refs/tags/v{item["frankenphp"]}', work / 'frankenphp')
    run(['composer', 'install', '--no-dev', '--no-interaction', '--prefer-dist', '--working-dir', work / 'static-php-cli'])
    (work / 'craft.yml').write_text(craft(item, work / 'frankenphp'))
    run(['php', work / 'static-php-cli/bin/spc', 'craft', work / 'craft.yml'], cwd=work, env=build_env(os.environ))

    stage = work / 'stage'
    (stage / 'bin').mkdir(parents=True)
    for name in ('php', 'frankenphp'):
        shutil.copy2(work / 'buildroot/bin' / name, stage / 'bin' / name)
    # static-php-cli writes each shared extension to buildroot/modules; the part keeps them beside bin/.
    (stage / 'modules').mkdir()
    for name in item['cli_extensions']:
        shutil.copy2(work / 'buildroot/modules' / f'{name}.so', stage / 'modules' / f'{name}.so')
    # PHP's own production settings, which a release container installs as its php.ini (hardimpactdev/orbit docs/reference/php-runtime.md#production-safe-settings).
    shutil.copy2(work / 'source/php-src/php.ini-production', stage / 'php.ini-production')
    manifest = {key: item[key] for key in ('version', 'php_version', 'frankenphp', 'static_php_cli', 'extensions', 'cli_extensions', 'build', 'tag')}
    (stage / 'build.json').write_text(json.dumps(manifest, indent=2) + '\n')
    # static-php-cli's record of each source it fetched: the version, file or Git commit, and its hash.
    shutil.copy2(work / 'downloads/.cache.json', stage / 'sources.json')
    archive = output / item['asset']
    with archive.open('wb') as raw, gzip.GzipFile(filename='', mode='wb', fileobj=raw, mtime=0) as packed, \
            tarfile.open(fileobj=packed, mode='w') as tar:
        for path in sorted(stage.rglob('*')):
            info = tar.gettarinfo(path, path.relative_to(stage).as_posix())
            info.uid = info.gid = 0
            info.uname = info.gname = ''
            info.mtime = 0
            if path.is_file():
                with path.open('rb') as handle:
                    tar.addfile(info, handle)
            else:
                tar.addfile(info)
    digest = hashlib.sha256(archive.read_bytes()).hexdigest()
    (output / 'SHA256SUMS').write_text(f'{digest}  {item["asset"]}\n')
    print(f'{item["asset"]} {digest}')


def check(version, folder, definition=None):
    """`definition` is another commit's definition.json, read only as data: the proof job checks a ref's build with main's script."""
    section = json.loads(definition.read_text()) if definition else None
    builds = definitions(section)
    if version not in builds:
        raise BuildError(f'The definition has no version {version!r}.')
    item = builds[version]
    folder = folder.resolve()
    problems = CHECK['check'](str(folder / 'php'), str(folder / 'frankenphp'), item['php_version'], item['extensions'],
                              str(folder.parent / 'modules'), item['cli_extensions'])
    if problems:
        raise BuildError('The static PHP build does not match the definition:\n  ' + '\n  '.join(problems))
    print(f'php and frankenphp report PHP {item["php_version"]} with the {len(item["extensions"])} static extensions and mb_split;'
          f' the CLI also loads {", ".join(item["cli_extensions"]) or "nothing"} from modules/.')


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    commands = parser.add_subparsers(dest='command', required=True)
    definition = commands.add_parser('definition')
    definition.add_argument('--github-output', type=Path)
    commands.add_parser('verify-pins')
    build_command = commands.add_parser('build')
    build_command.add_argument('--version', required=True)
    build_command.add_argument('--output', required=True, type=Path)
    check_command = commands.add_parser('check')
    check_command.add_argument('--definition', type=Path)
    check_command.add_argument('--version', required=True)
    check_command.add_argument('--bin', required=True, type=Path)
    args = parser.parse_args()
    try:
        if args.command == 'definition':
            builds = definitions()
            if args.github_output:
                with args.github_output.open('a') as handle:
                    handle.write(f'builds={json.dumps(list(builds.values()), separators=(",", ":"))}\n')
            print(json.dumps(builds, indent=2))
        elif args.command == 'verify-pins':
            verify_pins()
        elif args.command == 'build':
            build(args.version, args.output)
        else:
            check(args.version, args.bin, args.definition)
    except (BuildError, CHECK['StaticPhpError'], subprocess.CalledProcessError) as error:
        print(f'static-php-build: {error}', file=sys.stderr)
        return 1
    return 0


if __name__ == '__main__':
    sys.exit(main())
