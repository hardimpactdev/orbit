import json
import os
from pathlib import Path
import subprocess
import tempfile
import unittest


class ProjectCheckCredentialsTest(unittest.TestCase):
    def test_composer_failure_keeps_credentials_out_of_the_fixture_and_pest_output(self):
        docs = Path(__file__).resolve().parents[1]
        token = 'ghs_FAKEFAKEFAKE'
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            # Even a failing tool that prints sensitive text must not put it in a Pest diagnostic.
            composer = root / 'composer'
            composer.write_text(f'''#!/bin/sh
if [ -z "${{GITHUB_TOKEN+x}}${{GH_TOKEN+x}}${{COMPOSER_AUTH+x}}" ] && [ "$COMPOSER_HOME" != "$PROBE" ]; then
    touch "$PROBE/clean-environment"
fi
echo "Authorization: Bearer {token}" >&2
exit 42
''')
            composer.chmod(0o755)
            result = subprocess.run(
                ['vendor/bin/pest', '--colors=never', 'tests/Unit/ProjectCheckPreparationTest.php', '--filter', 'stale output'],
                cwd=docs, capture_output=True, timeout=30,
                env={'PATH': directory + os.pathsep + os.environ['PATH'], 'PROBE': directory,
                     'HOME': directory, 'COMPOSER_HOME': directory, 'GITHUB_TOKEN': token, 'GH_TOKEN': token,
                     'COMPOSER_AUTH': json.dumps({'github-oauth': {'github.com': token}})},
            )
            self.assertEqual(result.returncode, 1)
            self.assertFalse(token.encode() in result.stdout + result.stderr, 'Pest disclosed the fixture credential')
            self.assertTrue((root / 'clean-environment').is_file(), 'Composer inherited credentials or its parent configuration directory')
