"""Stand-in vendor release feeds for `provider:check`.

`provider_feeds` serves every feed the Hub reads (crates/provider-releases) from one stub on the `gateway` guest, points
the clone Hub at it with ORBIT_PROVIDER_FEEDS_URL and restarts it. Each vendor offers the version this checkout approves,
in crates/core-yaml/core.yaml and Conn Server's SDK lock, and each one in `newer` a later patch. So approving a release
never edits a case. At cleanup the setting goes and the Hub restarts again. No request reaches a vendor.
"""

import base64
import json
import os
import re

import registry
import steps
import yaml

from step_ops.github_fixture import HUB_ENV, REPO, restart_hub

SETTING = 'ORBIT_PROVIDER_FEEDS_URL'
NPM = '/registry.npmjs.org/@anthropic-ai'
MANIFESTS = '/antigravity-cli-auto-updater-974169037036.us-central1.run.app/manifests'
CLIS = {'claude-code': 'CLAUDE_CODE', 'codex': 'CODEX', 'agy': 'AGY', 'grok': 'GROK'}
VENDORS = (*CLIS, 'claude-agent-sdk', 'ai-router')


def approved(root=REPO):
    """By vendor: the approved version, and the (URL, digest) of each platform, Linux first."""
    with open(os.path.join(root, 'crates', 'core-yaml', 'core.yaml')) as source:
        recipe = yaml.safe_load(source)
    with open(os.path.join(root, 'conn', 'apps', 'server', 'helpers', 'sdk-host', 'package-lock.json')) as source:
        sdk = json.load(source)['packages']['node_modules/@anthropic-ai/claude-agent-sdk']
    pins = {}
    for name, key in CLIS.items():
        package = recipe['packages'][name]
        files = [package['artifacts'][k] for k in (key, f'{key}_DARWIN_ARM64')]
        pins[name] = (package['version'], [(f['url'], 'sha256:' + f['sha256']) for f in files])
    router = recipe['approved']['ai-router']
    pins['ai-router'] = (router['version'], [(router['url'], 'sha256:' + router['sha256'])])
    pins['claude-agent-sdk'] = (sdk['version'], [(sdk['resolved'], sdk['integrity'])])
    return pins


def later(version):
    head, patch = version.rsplit('.', 1)
    return f'{head}.{int(patch) + 1}'


def sri(byte):
    return 'sha512-' + base64.b64encode(bytes([byte]) * 64).decode()


def feed(name, pin, newer):
    """The routes of one vendor, for the approved version or a later one."""
    current, files = pin
    version = later(current) if newer else current
    urls = [url.replace(current, version) for url, _ in files]
    digests = ['sha256:' + fill * 64 for fill in 'ab'] if newer else [digest for _, digest in files]

    def github(tag):
        return {'tag_name': tag + version, 'draft': False, 'prerelease': False, 'assets': [
            {'name': url.rsplit('/', 1)[1], 'browser_download_url': url, 'digest': digest}
            for url, digest in zip(urls, digests)]}

    def npm(package, url, integrity, **platform):
        return {'name': f'@anthropic-ai/{package}', 'version': version, **platform,
                'dist': {'tarball': url, 'integrity': integrity}}

    if name == 'codex':
        return {'/api.github.com/repos/openai/codex/releases/latest': github('rust-v')}
    if name == 'ai-router':
        return {'/api.github.com/repos/router-for-me/CLIProxyAPI/releases/latest': github('v')}
    if name == 'claude-agent-sdk':
        return {f'{NPM}/{name}/latest': npm(name, urls[0], sri(3) if newer else digests[0])}
    if name == 'claude-code':
        return {
            f'{NPM}/claude-code-linux-x64/latest':
                npm('claude-code-linux-x64', urls[0], sri(1), os=['linux'], cpu=['x64'], libc=['glibc']),
            f'{NPM}/claude-code-darwin-arm64/latest':
                npm('claude-code-darwin-arm64', urls[1], sri(2), os=['darwin'], cpu=['arm64'])}
    if name == 'grok':
        routes = {'/x.ai/cli/unified/latest': version}
        for url, digest in zip(urls, digests):
            file = url.rsplit('/', 1)[1]
            routes[f'/x.ai/cli/unified/{file}.sha256'] = f"{digest.removeprefix('sha256:')}  {file}\n"
        return routes
    return {f'{MANIFESTS}/{file}.json': {'version': version, 'url': url, 'sha512': fill * 128}
            for file, url, fill in (('linux_amd64', urls[0], 'c'), ('darwin_arm64', urls[1], 'd'))}


def routes(newer, root=REPO):
    unknown = set(newer) - set(VENDORS)
    if unknown:
        raise steps.Infra(f'provider_feeds: newer names no vendor: {sorted(unknown)}')
    answers = {}
    for name, pin in approved(root).items():
        answers.update(feed(name, pin, name in newer))
    return {f'GET {path}': {'status': 200, 'body': body} for path, body in answers.items()}


class FeedsCleanup:
    """Remove the setting, whatever state the case left."""

    def __init__(self, run):
        self.run = run

    def finish(self, _timeout):
        self.run.fleet.sh('gateway', f"sed -i '/^{SETTING}=/d' {HUB_ENV}", timeout=30)
        problem = restart_hub(self.run)
        if problem:
            raise steps.Infra(f'provider_feeds cleanup: {problem}')


def binds(args):
    return tuple(f"{args['as']}.{re.sub('-', '_', name)}" for name in args.get('newer') or [])


@registry.step('provider_feeds', ('setup', 'act'), {'as'}, {'newer'}, lock='global', binds=binds)
def provider_feeds(run, args):
    """Serve the vendors' feeds, with a later version of each vendor in `newer`, whose item ID binds `${as}.<vendor>`."""
    newer = args.get('newer') or []
    failures = steps.http_stub(run, {'as': args['as'], 'routes': routes(newer)})
    if failures:
        return failures
    if not any(isinstance(item, FeedsCleanup) for item in run.background):
        run.background.append(FeedsCleanup(run))
    url = run.names[f"{args['as']}.url"]
    done = run.fleet.sh('gateway', f"sed -i '/^{SETTING}=/d' {HUB_ENV} && echo {SETTING}={url} >> {HUB_ENV}", timeout=30)
    if done.returncode:
        return [f'provider_feeds: set {SETTING}: {done.stderr.strip()[-240:]}']
    problem = restart_hub(run)
    if problem:
        return [f'provider_feeds: {problem}']
    pins = approved()
    for name, bound in zip(newer, binds(args)):
        run.names[bound] = f'{name}@{later(pins[name][0])}'
    return []
