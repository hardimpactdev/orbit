#!/usr/bin/python
"""Download admitted candidates and publish only a checksum-verified artifact."""
import hashlib
import os
import re
from pathlib import Path

DOCUMENTATION = r'''
module: orbit_artifact
short_description: Fetch an admitted artifact with transport-only fallback
version_added: "1.0.0"
description: Verify cached or downloaded bytes before atomic publication.
options:
  urls:
    description: Ordered HTTPS candidates from the Gateway intent.
    type: list
    elements: str
    required: true
  dest:
    description: Absolute destination path.
    type: path
    required: true
  sha256:
    description: Pinned SHA-256 digest.
    type: str
  sha512:
    description: Pinned SHA-512 digest. Exactly one digest must be supplied.
    type: str
  transport_exit_codes:
    description: Shared curl transport failure policy from the shipped playbook.
    type: list
    elements: int
    required: true
  max_seconds:
    description: The longest one curl attempt may run, sized for the artifact.
    type: int
    default: 600
notes:
  - A transport failure keeps the bytes downloaded for that URL beside the destination, and the next run of the task resumes them with
    `--continue-at -`. The task's own `retries`, `until` and `delay` retry it, and `retryable` in a failed result says whether a retry can pass.
author: Orbit
'''

# A transfer that moves less than this for this long has stalled: curl ends it (exit 28), and the next run resumes it.
SPEED_LIMIT_BYTES = '10240'
SPEED_TIME_SECONDS = '60'
# curl cannot resume: the server does not support byte ranges for this file, so the next run starts from nothing.
RANGE_NOT_SUPPORTED = 33
# `--fail` makes every HTTP error exit 22; only a timeout, a rate limit and a server error can pass on a retry, never a 404.
RETRYABLE_HTTP = re.compile(r'error: (?:408|429|5\d\d)\b')


class ArtifactError(Exception):
    """A failed download or integrity check, with public attempt evidence. `retryable`: a later run of the task can pass."""

    def __init__(self, message, retryable=False):
        super().__init__(message)
        self.retryable = retryable


def digest(path, algorithm='sha256'):
    with open(path, 'rb') as stream:
        return hashlib.file_digest(stream, algorithm).hexdigest()


def tail(text, limit=200):
    """The end of curl's message on one line: what it said went wrong."""
    return ' '.join(str(text).split())[-limit:]


def retryable(code, stderr):
    """Whether a later run can pass: a transport failure, but not an HTTP error that will repeat."""
    return code != 22 or RETRYABLE_HTTP.search(stderr or '') is not None


def partial_of(dest, url):
    """The bytes downloaded from one URL so far, beside the destination: another URL's bytes are never resumed."""
    return dest.with_name(f'{dest.name}.{hashlib.sha256(url.encode()).hexdigest()[:12]}.partial')


def fetch(module):
    args = module.params
    dest = Path(args['dest'])
    algorithm = 'sha256' if args.get('sha256') else 'sha512'
    pin = args.get(algorithm)
    max_seconds = args.get('max_seconds') or 600
    attempts = []
    result = {'changed': False, 'dest': str(dest), 'attempts': attempts, 'published': False}
    try:
        if (not dest.is_absolute() or not isinstance(pin, str)
                or bool(args.get('sha256')) == bool(args.get('sha512'))
                or not re.fullmatch('[a-f0-9]{' + str(hashlib.new(algorithm).digest_size * 2) + '}', pin)):
            raise ArtifactError('Invalid artifact path or checksum pin')
        if not args['urls'] or any(not url.startswith('https://') for url in args['urls']):
            raise ArtifactError('Artifact candidates must be nonempty HTTPS URLs')
        if not 30 <= max_seconds <= 7200:
            raise ArtifactError('Invalid artifact time limit')
        if dest.exists() and digest(dest, algorithm) == pin:
            result['changed'] = (dest.stat().st_mode & 0o777) != 0o644
            if not module.check_mode:
                dest.chmod(0o644)
            return result
        if module.check_mode:
            return {**result, 'changed': True}
        failures = []
        passable = False
        for url in args['urls']:
            partial = partial_of(dest, url)
            partial.touch()
            code, _, stderr = module.run_command([
                'curl', '--fail', '--silent', '--show-error', '--location', '--continue-at', '-',
                '--proto', '=https', '--proto-redir', '=https', '--connect-timeout', '15',
                '--speed-limit', SPEED_LIMIT_BYTES, '--speed-time', SPEED_TIME_SECONDS,
                '--max-time', str(max_seconds), '--max-filesize', '536870912', '--output', str(partial), '--', url,
            ])
            attempts.append({'url': url, 'exit_code': code, 'bytes': partial.stat().st_size})
            if code == 0:
                attempts[-1]['checksum_valid'] = digest(partial, algorithm) == pin
                if not attempts[-1]['checksum_valid']:
                    partial.unlink()
                    raise ArtifactError(f'Artifact {algorithm.upper()} mismatch for {url}')
                os.chmod(partial, 0o644)
                os.replace(partial, dest)
                for stale in dest.parent.glob(f'{dest.name}.*.partial'):
                    stale.unlink(missing_ok=True)
                result.update(changed=True, published=True)
                return result
            if code == RANGE_NOT_SUPPORTED:
                # The next run starts this URL from nothing.
                partial.unlink()
            elif code not in args['transport_exit_codes']:
                partial.unlink()
                raise ArtifactError(f'Artifact download failed without a transport error: curl exit {code} for {url}: {tail(stderr)}')
            failures.append(f'{url}: curl exit {code}: {tail(stderr)}')
            passable = passable or code == RANGE_NOT_SUPPORTED or retryable(code, stderr)
        raise ArtifactError('All artifact candidates failed in transport: ' + '; '.join(failures), retryable=passable)
    except (ArtifactError, OSError) as error:
        return {**result, 'failed': True, 'msg': str(error), 'retryable': getattr(error, 'retryable', False)}


def main():
    from ansible.module_utils.basic import AnsibleModule

    module = AnsibleModule(argument_spec={
        'urls': {'type': 'list', 'elements': 'str', 'required': True},
        'dest': {'type': 'path', 'required': True},
        'sha256': {'type': 'str'},
        'sha512': {'type': 'str'},
        'transport_exit_codes': {'type': 'list', 'elements': 'int', 'required': True},
        'max_seconds': {'type': 'int', 'default': 600},
    }, required_one_of=[['sha256', 'sha512']], mutually_exclusive=[['sha256', 'sha512']], supports_check_mode=True)
    result = fetch(module)
    if result.pop('failed', False):
        module.fail_json(**result)
    module.exit_json(**result)


if __name__ == '__main__':
    main()
