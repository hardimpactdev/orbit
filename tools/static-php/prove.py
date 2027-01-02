#!/usr/bin/env python3
"""Prove one unpacked static PHP build on the CI runner. See docs/tech-stack.mdx (Static PHP build).

  tools/static-php/prove.py build --bin DIR --config DIR [--platform PLATFORM]  # ELF arch, glibc-only linkage, and CLI-only extensions in CLI only

`build` reads the CLI-only extensions from the archive's build.json. It fails unless php, frankenphp and each CLI-only extension
match the target Linux architecture and need only glibc, no newer than Ubuntu 26.04's. It then writes the CLI-only php-cli.ini
that a container has into the config folder DIR, and fails unless `php -m` with it lists each CLI-only extension and a page that
`frankenphp php-server` serves with it loads none.

A manual run from main runs main's copy of this file, not the built branch's, so a branch's change to its own proof is never
what proves it. Only a reviewed ref may run, because the ref's code runs in the same job. This file reads only the unpacked archive
and imports nothing of the ref. `tools/static-php/build.py check` compares the extensions with the ref's definition. This file is
not part of the build id.

Ported from the PHP Orbit's tools/static-php/prove.py (66bd35c), without `coverage`: that proof ran Orbit's Hub Pest
suite, which the Rust Orbit does not have. The workflow serves fresh Laravel 11 and 12 apps instead.
"""
import argparse
import json
import os
from pathlib import Path
import re
import socket
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request

# The shared libraries of glibc itself, the only ones a binary or a CLI-only extension may need: the containers have nothing else.
COMMON_GLIBC_LIBRARIES = {'libc.so.6', 'libm.so.6', 'libpthread.so.0', 'libdl.so.2', 'librt.so.1', 'libresolv.so.2', 'libutil.so.1'}
PLATFORMS = {
    'linux-x86_64': {
        'machine': 'Advanced Micro Devices X86-64',
        'loader': '/lib64/ld-linux-x86-64.so.2',
        'libraries': COMMON_GLIBC_LIBRARIES | {'ld-linux-x86-64.so.2'},
    },
    'linux-aarch64': {
        'machine': 'AArch64',
        'loader': '/lib/ld-linux-aarch64.so.1',
        'libraries': COMMON_GLIBC_LIBRARIES | {'ld-linux-aarch64.so.1'},
    },
}
HOST_PLATFORMS = {'x86_64': 'linux-x86_64', 'aarch64': 'linux-aarch64', 'arm64': 'linux-aarch64'}
# Keep the x86_64 constants for callers that inspect them directly.
GLIBC_LIBRARIES = PLATFORMS['linux-x86_64']['libraries']
LOADER = PLATFORMS['linux-x86_64']['loader']
# Ubuntu 26.04's glibc, which the containers run. It is pinned, not read from the runner with `ldd --version`: the limit is the
# containers' glibc, and a runner image with a newer glibc must not raise it.
GLIBC_CEILING = (2, 43)

# Answers the SAPI that served it and which of the CLI-only extensions it loaded.
SERVED_PROBE = "<?php echo json_encode(['sapi' => PHP_SAPI, 'loaded' => array_values(array_filter(%s, 'extension_loaded'))]);\n"


class ProofError(Exception):
    pass


def default_platform():
    """The Linux platform matching the current runner."""
    machine = os.uname().machine
    if machine not in HOST_PLATFORMS:
        raise ProofError(f'Unsupported host architecture {machine!r}; pass --platform explicitly.')
    return HOST_PLATFORMS[machine]


def platform_spec(platform):
    if platform not in PLATFORMS:
        supported = ', '.join(sorted(PLATFORMS))
        raise ProofError(f'Unsupported platform {platform!r}; expected one of: {supported}.')
    return PLATFORMS[platform]


def linkage_problems(name, readelf, platform='linux-x86_64'):
    """Every way one file mismatches `platform` or needs more than glibc no newer than Ubuntu 26.04's, read from
    `readelf --wide --file-header --program-headers --dynamic --version-info`. A static-pie file has no interpreter and needs nothing."""
    spec = platform_spec(platform)
    found = []
    machine = re.search(r'^\s*Machine:\s+(.+?)\s*$', readelf, re.MULTILINE)
    if not machine:
        found.append(f'{name} reports no ELF machine header.')
    elif machine.group(1).strip() != spec['machine']:
        found.append(f'{name} is for ELF machine {machine.group(1).strip()}, not {spec["machine"]}.')
    interpreter = re.search(r'\[Requesting program interpreter: (.+?)\]', readelf)
    if interpreter and interpreter.group(1) != spec['loader']:
        found.append(f'{name} asks for the program interpreter {interpreter.group(1)}, not {spec["loader"]}.')
    other = sorted(set(re.findall(r'\(NEEDED\)\s+Shared library: \[(.+?)\]', readelf)) - spec['libraries'])
    if other:
        found.append(f'{name} needs {", ".join(other)}; only glibc may stay shared.')
    versions = [tuple(int(part) for part in version.split('.')) for version in re.findall(r'\bGLIBC_(\d+(?:\.\d+)+)\b', readelf)]
    if versions and max(versions) > GLIBC_CEILING:
        found.append(f'{name} needs GLIBC_{".".join(map(str, max(versions)))}, newer than Ubuntu 26.04\'s glibc'
                     f' {".".join(map(str, GLIBC_CEILING))}.')
    return found


def readelf(path):
    return subprocess.run(['readelf', '--wide', '--file-header', '--program-headers', '--dynamic', '--version-info', str(path)], check=True,
                          capture_output=True, text=True, stdin=subprocess.DEVNULL).stdout


def cli_ini(modules, cli_extensions):
    """The CLI-only php-cli.ini that a container has: one `extension=` line for each CLI-only extension of the build."""
    return ''.join(f'extension={modules / name}.so\n' for name in cli_extensions)


def cli_problems(listed, cli_extensions):
    """What `php -m` with the CLI ini lacks of the CLI-only extensions."""
    modules = {line.strip().lower() for line in listed.splitlines()}
    missing = [name for name in cli_extensions if name.lower() not in modules]
    return [f'php -m with php-cli.ini lacks {", ".join(missing)}.'] if missing else []


def served_problems(answer):
    """What the served probe shows wrong: it must run under FrankenPHP's own SAPI and load no CLI-only extension."""
    found = []
    if answer['sapi'] != 'frankenphp':
        found.append(f'The served probe ran under the SAPI {answer["sapi"]}, not frankenphp.')
    if answer['loaded']:
        found.append(f'frankenphp php-server loads {", ".join(answer["loaded"])}; only the PHP CLI may.')
    return found


def serve(frankenphp, env, cli_extensions):
    """The answer of the probe page that `frankenphp php-server`, with the environment `env`, serves from an empty root."""
    # The probe is local: no proxy of the environment may answer it.
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
    with tempfile.TemporaryDirectory() as root, socket.socket() as probe:
        probe.bind(('127.0.0.1', 0))
        port = probe.getsockname()[1]
        probe.close()  # Free the port for the server.
        Path(root, 'index.php').write_text(SERVED_PROBE % json.dumps(cli_extensions))
        server = subprocess.Popen([str(frankenphp), 'php-server', '--root', root, '--listen', f'127.0.0.1:{port}'], cwd=root, env=env,
                                  stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
        body = None
        try:
            for _ in range(30):
                try:
                    with opener.open(f'http://127.0.0.1:{port}/', timeout=5) as response:
                        body = response.read().decode()
                    break
                except urllib.error.HTTPError as error:
                    body = f'HTTP {error.code}: {error.read().decode()}'
                    break
                except OSError:
                    if server.poll() is not None:
                        break
                    time.sleep(1)
        finally:
            server.terminate()
            try:
                log = server.communicate(timeout=30)[0]
            except subprocess.TimeoutExpired:
                server.kill()
                log = server.communicate()[0]
    try:
        answer = json.loads(body or '')
    except ValueError:
        answer = None
    if not isinstance(answer, dict) or not isinstance(answer.get('loaded'), list):
        raise ProofError(f'frankenphp php-server did not answer the probe: {body or "no answer"}\n{log}') from None
    return answer


def prove(folder, config, platform=None):
    """The CI proof of one unpacked build, whose `bin` folder is `folder`."""
    platform = platform or default_platform()
    platform_spec(platform)
    folder = folder.resolve()
    manifest = json.loads((folder.parent / 'build.json').read_text())
    recorded_platform = manifest.get('platform')
    if recorded_platform is not None and recorded_platform != platform:
        raise ProofError(f'build.json names platform {recorded_platform!r}, expected {platform!r}.')
    cli_extensions = manifest.get('cli_extensions')
    if not isinstance(cli_extensions, list):
        raise ProofError('build.json names no cli_extensions list: the archive is not a glibc build with CLI-only extensions.')
    modules = folder.parent / 'modules'
    files = [folder / 'php', folder / 'frankenphp', *(modules / f'{name}.so' for name in cli_extensions)]
    problems = [problem for path in files for problem in linkage_problems(path.relative_to(folder.parent), readelf(path), platform)]
    if problems:
        raise ProofError('The static PHP build needs more than glibc:\n  ' + '\n  '.join(problems))
    print(f'php, frankenphp and the CLI-only extensions match {platform} and need only glibc, no newer than Ubuntu 26.04\'s.')

    # As in a container, the config folder holds php-cli.ini. The CLI reads it (SAPI name cli); the FrankenPHP server
    # (SAPI name frankenphp) never does.
    config = config.resolve()
    config.mkdir(parents=True, exist_ok=True)
    (config / 'php-cli.ini').write_text(cli_ini(modules, cli_extensions))
    env = {**os.environ, 'PHPRC': str(config)}
    listed = subprocess.run([str(folder / 'php'), '-m'], check=True, capture_output=True, text=True, env=env, stdin=subprocess.DEVNULL)
    problems = cli_problems(listed.stdout, cli_extensions) + served_problems(serve(folder / 'frankenphp', env, cli_extensions))
    if problems:
        raise ProofError('Only the PHP CLI may load the CLI-only extensions:\n  ' + '\n  '.join(problems))
    print(f'With {config / "php-cli.ini"}, php -m lists {", ".join(cli_extensions) or "nothing more"},'
          ' and frankenphp php-server loads none of them.')


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    commands = parser.add_subparsers(dest='command', required=True)
    build_command = commands.add_parser('build')
    build_command.add_argument('--bin', required=True, type=Path)
    build_command.add_argument('--config', required=True, type=Path)
    build_command.add_argument('--platform', choices=sorted(PLATFORMS))
    args = parser.parse_args()
    try:
        prove(args.bin, args.config, args.platform)
    except (ProofError, OSError, KeyError, ValueError, subprocess.CalledProcessError) as error:
        print(f'static-php prove: {error}', file=sys.stderr)
        return 1
    return 0


if __name__ == '__main__':
    sys.exit(main())
