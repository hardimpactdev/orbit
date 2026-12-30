#!/usr/bin/env python3
"""Multi-architecture Linux build support for the static PHP CLI and FrankenPHP.

Lives alongside build.py without modifying build.py so the existing x86_64 build id and pinned
release tag stay unchanged while adding native linux-aarch64 builds for the same definition.

  tools/static-php/targets.py definition [--platform PLATFORM] [--github-output FILE]
  tools/static-php/targets.py build --version X.Y --platform PLATFORM --output DIR
"""
import argparse
import gzip
import hashlib
import importlib.machinery
import importlib.util
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tarfile

HERE = Path(__file__).resolve().parent
RELEASES = 'https://github.com/hardimpactdev/orbit/releases/download'

# static-php-cli's Zig toolchain links everything statically except glibc, against glibc 2.17, so the binaries run on
# Ubuntu 24.04, Ubuntu 26.04 and every newer glibc. Each target names its baseline ISA instead of the runner's CPU.
TARGETS = {
    'linux-x86_64': {
        'platform': 'linux-x86_64',
        'spc_target': 'x86_64-linux-gnu.2.17',
        'machine': 'x86_64',
    },
    'linux-aarch64': {
        'platform': 'linux-aarch64',
        'spc_target': 'aarch64-linux-gnu.2.17',
        'machine': 'aarch64',
    },
}


def _load_build():
    loader = importlib.machinery.SourceFileLoader('static_php_build_base', str(HERE / 'build.py'))
    spec = importlib.util.spec_from_loader(loader.name, loader)
    module = importlib.util.module_from_spec(spec)
    loader.exec_module(module)
    return module


BUILD = _load_build()
BuildError = BUILD.BuildError


def target_spec(platform):
    """Return the build specification for one supported Linux platform."""
    if platform not in TARGETS:
        supported = ', '.join(sorted(TARGETS))
        raise BuildError(f'Unsupported platform {platform!r}; expected one of: {supported}.')
    return TARGETS[platform]


def host_machine():
    """Normalized host CPU architecture (x86_64 or aarch64)."""
    machine = os.uname().machine
    return 'aarch64' if machine == 'arm64' else machine


def definitions(platform='linux-aarch64', section=None):
    """Every static PHP build for one Linux platform, reusing build.py's unchanged build id and tag."""
    spec = target_spec(platform)
    builds = {}
    for version, item in BUILD.definitions(section).items():
        asset = f'{item["tag"]}-{spec["platform"]}.tar.gz'
        url = item['url'] if spec['platform'] == BUILD.PLATFORM else f'{RELEASES}/{item["tag"]}/{asset}'
        builds[version] = {
            **item,
            'platform': spec['platform'],
            'target': spec['spc_target'],
            'asset': asset,
            'checksum_asset': f'{asset}.sha256',
            'url': url,
        }
    return builds


def build_env(environ, platform='linux-aarch64'):
    """The environment of `spc craft` for one Linux platform."""
    spec = target_spec(platform)
    return {**environ, 'SPC_TARGET': spec['spc_target'], 'SPC_TOOLCHAIN': ''}


def require_native_host(platform):
    """static-php-cli only supports native Linux builds; refuse cross-architecture invocations early."""
    spec = target_spec(platform)
    actual = host_machine()
    if actual != spec['machine']:
        raise BuildError(
            f'Platform {platform} requires a native {spec["machine"]} Linux host, but this host is {actual}.'
        )


def build(version, platform, output):
    """Build php, frankenphp, CLI-only shared extensions and php.ini-production for one Linux platform."""
    spec = target_spec(platform)
    require_native_host(platform)
    if platform == BUILD.PLATFORM:
        return BUILD.build(version, output)

    builds = definitions(platform=platform)
    if version not in builds:
        raise BuildError(f'The definition has no version {version!r}.')
    item = builds[version]
    output = output.resolve()
    work = output / 'work'
    if work.exists():
        shutil.rmtree(work)
    BUILD.fetch('crazywhalecc/static-php-cli', item['static_php_cli'], work / 'static-php-cli')
    BUILD.fetch('php/frankenphp', f'refs/tags/v{item["frankenphp"]}', work / 'frankenphp')
    BUILD.run(['composer', 'install', '--no-dev', '--no-interaction', '--prefer-dist', '--working-dir', work / 'static-php-cli'])
    (work / 'craft.yml').write_text(BUILD.craft(item, work / 'frankenphp'))
    BUILD.run(['php', work / 'static-php-cli/bin/spc', 'craft', work / 'craft.yml'], cwd=work, env=build_env(os.environ, platform))

    stage = work / 'stage'
    (stage / 'bin').mkdir(parents=True)
    for name in ('php', 'frankenphp'):
        shutil.copy2(work / 'buildroot/bin' / name, stage / 'bin' / name)
    # static-php-cli writes each shared extension to buildroot/modules; the archive keeps them beside bin/.
    (stage / 'modules').mkdir()
    for name in item['cli_extensions']:
        shutil.copy2(work / 'buildroot/modules' / f'{name}.so', stage / 'modules' / f'{name}.so')
    shutil.copy2(work / 'source/php-src/php.ini-production', stage / 'php.ini-production')
    manifest = {
        key: item[key]
        for key in ('version', 'php_version', 'frankenphp', 'static_php_cli', 'extensions', 'cli_extensions', 'build', 'tag', 'platform', 'target')
    }
    (stage / 'build.json').write_text(json.dumps(manifest, indent=2) + '\n')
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
    checksum_line = f'{digest}  {item["asset"]}\n'
    (output / 'SHA256SUMS').write_text(checksum_line)
    (output / item['checksum_asset']).write_text(checksum_line)
    print(f'{item["asset"]} {digest}')


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    commands = parser.add_subparsers(dest='command', required=True)

    definition = commands.add_parser('definition')
    definition.add_argument('--platform', default='linux-aarch64', choices=sorted(TARGETS))
    definition.add_argument('--github-output', type=Path)

    build_command = commands.add_parser('build')
    build_command.add_argument('--version', required=True)
    build_command.add_argument('--platform', required=True, choices=sorted(TARGETS))
    build_command.add_argument('--output', required=True, type=Path)

    args = parser.parse_args()
    try:
        if args.command == 'definition':
            builds = definitions(platform=args.platform)
            if args.github_output:
                with args.github_output.open('a') as handle:
                    handle.write(f'builds={json.dumps(list(builds.values()), separators=(",", ":"))}\n')
            print(json.dumps(builds, indent=2))
        else:
            build(args.version, args.platform, args.output)
    except (BuildError, subprocess.CalledProcessError) as error:
        print(f'static-php-targets: {error}', file=sys.stderr)
        return 1
    return 0


if __name__ == '__main__':
    sys.exit(main())
