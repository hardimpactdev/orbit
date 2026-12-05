#!/usr/bin/python
"""Download admitted candidates and publish only a checksum-verified artifact."""
import hashlib
import math
import os
import re
import time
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
    description: The seconds this run may spend downloading, shared by its candidates. A mirror leaves the last candidate, the pin, 35
      seconds of them, so a mirror that fails never takes the pin's attempt; a candidate that would get less than 30 seconds is not tried.
    type: int
    default: 600
  deadline:
    description: The host's clock (epoch seconds) by which every fetch of the phase must end, so the work after the fetch still fits. A run
      takes no more than the time left before it, starts no download with less than 30 seconds left, and a failure that leaves less than
      that is not retryable.
    type: float
notes:
  - A transport failure keeps the bytes downloaded for that URL and pin beside the destination, and the next run of the task resumes them with
    `--continue-at -`. The task's own `retries`, `until` and `delay` retry it, and `retryable` in a failed result says whether a retry can pass.
    A failure that cannot pass, such as a 404, a wrong digest or a download over the size limit, removes the bytes.
author: Orbit
'''

# A transfer that moves less than this for this long has stalled: curl ends it (exit 28), and the next run resumes it.
SPEED_LIMIT_BYTES = '10240'
SPEED_TIME_SECONDS = '60'
# curl cannot resume: the server does not support byte ranges for this file, so the next run starts from nothing.
RANGE_NOT_SUPPORTED = 33
# `--fail` makes every HTTP error exit 22; only a timeout, a rate limit and a server error can pass on a retry, never a 404.
RETRYABLE_HTTP = re.compile(r'error: (?:408|429|5\d\d)\b')
# The most one artifact may be, resumed bytes included: curl checks `--max-filesize` against each response, which is the rest of the file.
MAX_FILESIZE = 536870912
# The least a curl attempt is worth: a candidate that the run's time leaves less than this is not tried.
MIN_ATTEMPT_SECONDS = 30
# What a mirror leaves the pin of the run's time: an attempt and a margin for curl's own overrun, so the pin is never skipped after a mirror.
PIN_RESERVE_SECONDS = MIN_ATTEMPT_SECONDS + 5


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


def partial_of(dest, url, pin):
    """The bytes downloaded from one URL for one pin so far, beside the destination: another URL's or another pin's bytes are never resumed."""
    return dest.with_name(f'{dest.name}.{hashlib.sha256(f"{url}\n{pin}".encode()).hexdigest()[:12]}.partial')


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
        if not MIN_ATTEMPT_SECONDS <= max_seconds <= 1600:
            raise ArtifactError('Invalid artifact time limit')
        if dest.exists() and digest(dest, algorithm) == pin:
            result['changed'] = (dest.stat().st_mode & 0o777) != 0o644
            if not module.check_mode:
                dest.chmod(0o644)
            return result
        if module.check_mode:
            return {**result, 'changed': True}
        # A file of this destination's name is a partial of this pin and one of these URLs, or it is no use: a destination named for the
        # tool and not for the pin would otherwise resume a new pin onto the prefix of an old one.
        wanted = {partial_of(dest, url, pin) for url in args['urls']}
        for stale in dest.parent.glob(f'{dest.name}.*.partial'):
            if stale not in wanted:
                stale.unlink(missing_ok=True)
        phase_end = args.get('deadline')
        def phase_left():
            return math.inf if phase_end is None else math.floor(phase_end - time.time())
        if phase_left() < MIN_ATTEMPT_SECONDS:
            raise ArtifactError(f'Artifact download not tried: the phase has {max(phase_left(), 0)} seconds left, under the '
                                f'{MIN_ATTEMPT_SECONDS} of an attempt')
        failures = []
        passable = False
        deadline = time.monotonic() + min(max_seconds, phase_left())
        last = len(args['urls']) - 1
        for index, url in enumerate(args['urls']):
            partial = partial_of(dest, url, pin)
            remaining = math.ceil(deadline - time.monotonic())
            if index < last:
                # A mirror leaves the pin its attempt: after a mirror fails, the pin is still tried in the same run.
                remaining = math.floor(deadline - time.monotonic()) - PIN_RESERVE_SECONDS
                if remaining < MIN_ATTEMPT_SECONDS:
                    failures.append(f'{url}: not tried, the run keeps its time for the pin')
                    continue
            elif remaining < MIN_ATTEMPT_SECONDS:
                failures.append(f'{url}: not tried, the {max_seconds} seconds of this run were used')
                passable = True
                continue
            partial.touch()
            have = partial.stat().st_size
            if have >= MAX_FILESIZE:
                partial.unlink()
                raise ArtifactError(f'Artifact download for {url} is over the {MAX_FILESIZE}-byte limit')
            code, _, stderr = module.run_command([
                'curl', '--fail', '--silent', '--show-error', '--location', '--continue-at', '-',
                '--proto', '=https', '--proto-redir', '=https', '--connect-timeout', '15',
                '--speed-limit', SPEED_LIMIT_BYTES, '--speed-time', SPEED_TIME_SECONDS,
                '--max-time', str(remaining), '--max-filesize', str(MAX_FILESIZE - have), '--output', str(partial), '--', url,
            ])
            size = partial.stat().st_size
            attempts.append({'url': url, 'exit_code': code, 'bytes': size})
            if size > MAX_FILESIZE:
                partial.unlink()
                raise ArtifactError(f'Artifact download for {url} is over the {MAX_FILESIZE}-byte limit')
            if code == 0:
                attempts[-1]['checksum_valid'] = digest(partial, algorithm) == pin
                if not attempts[-1]['checksum_valid']:
                    partial.unlink()
                    raise ArtifactError(f'Artifact {algorithm.upper()} mismatch for {url}')
                os.chmod(partial, 0o644)
                os.replace(partial, dest)
                for other in dest.parent.glob(f'{dest.name}.*.partial'):
                    other.unlink(missing_ok=True)
                result.update(changed=True, published=True)
                return result
            if code not in args['transport_exit_codes'] and code != RANGE_NOT_SUPPORTED:
                partial.unlink()
                raise ArtifactError(f'Artifact download failed without a transport error: curl exit {code} for {url}: {tail(stderr)}')
            can_pass = code == RANGE_NOT_SUPPORTED or retryable(code, stderr)
            if not can_pass or code == RANGE_NOT_SUPPORTED:
                # The bytes are of no use to a later run: a 404 will repeat, and a server without byte ranges cannot resume them.
                partial.unlink()
            failures.append(f'{url}: curl exit {code}: {tail(stderr)}')
            passable = passable or can_pass
        # A retry needs the time of an attempt before the phase ends.
        passable = passable and phase_left() >= MIN_ATTEMPT_SECONDS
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
        'deadline': {'type': 'float'},
    }, required_one_of=[['sha256', 'sha512']], mutually_exclusive=[['sha256', 'sha512']], supports_check_mode=True)
    result = fetch(module)
    if result.pop('failed', False):
        module.fail_json(**result)
    module.exit_json(**result)


if __name__ == '__main__':
    main()
