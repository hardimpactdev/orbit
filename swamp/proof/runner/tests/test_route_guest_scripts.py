"""The route lane's Node scripts work on the Caddyfile's own bytes: `GROUPS` hashes each block of a scope with its trailing spaces and
last newline, and `PARTIAL` edits only the departing site's block inside a clone's shared `app-instance-<id>` group."""
import ast
import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

GUEST = Path(__file__).resolve().parents[4] / 'tools' / 'swamp-proof-guest'

HEADER = '# Managed by Orbit: Node Caddy build\n{\n}\n'
MAIN = '# orbit: app-dev app-instance-7\nclone.orbit {\n}\n'
WEB_ROOT = '# orbit: app-dev app-instance-7\ntests.clone.orbit {\n\troot * /srv/workspace/tests\n}\n'
MERGED = '# orbit: app-dev app-instance-8\nmerged.orbit {\n}\n'


def script(name):
    tree = ast.parse((GUEST / 'route_lifecycle.py').read_text())
    return next(node.value.value for node in tree.body if isinstance(node, ast.Assign) and node.targets[0].id == name)


class RouteGuestScriptsTest(unittest.TestCase):
    def run_on(self, name, content, *args):
        with tempfile.TemporaryDirectory() as folder:
            path = Path(folder) / 'Caddyfile'
            path.write_bytes(content.encode())
            answer = subprocess.run([sys.executable, '-I', '-c', script(name), str(path), *args], capture_output=True, text=True, check=False)
            return answer, path.read_bytes().decode()

    def test_groups_sees_a_trailing_space_and_a_missing_last_newline(self):
        file = HEADER + '\n' + MAIN + '\n' + MERGED
        hashes = [json.loads(self.run_on('GROUPS', text, 'app-instance-8')[0].stdout)
                  for text in (file, file + '\n\n', file[:-1], file.replace('{\n}\n', '{\n} \n'))]

        self.assertEqual(len(hashes[0]), 1)
        # Blank lines after the last block separate it from a next one; its own bytes are the same.
        self.assertEqual(hashes[1], hashes[0])
        self.assertNotEqual(hashes[2], hashes[0])
        self.assertNotEqual(hashes[3], hashes[0])

    def test_partial_edits_only_the_departing_sites_block_in_a_shared_group(self):
        file = HEADER + '\n' + MAIN + '\n' + WEB_ROOT + '\n' + MERGED
        answer, edited = self.run_on('PARTIAL', file, 'tests.clone.orbit')

        self.assertEqual(answer.returncode, 0, answer.stderr)
        self.assertEqual(edited, file.replace('tests.clone.orbit {\n', 'tests.clone.orbit {\n\t# proof: a change the Gateway did not render\n'))
        self.assertNotEqual(self.run_on('PARTIAL', file, 'absent.orbit')[0].returncode, 0)


class RouteInTldTest(unittest.TestCase):
    def test_a_route_inside_the_tld_answers_without_a_record_line_of_its_own(self):
        sys.path.insert(0, str(GUEST))
        from route_lifecycle import RouteLane

        # The merged clone's own Route in the nested proof (Op 37986): the TLD's `address=/.nested-dev/` line answers it.
        state = {'caddy_lines': 4, 'caddy_admin': True, 'leaf_paths': 1, 'dns_record_lines': 0, 'dns_answers': 1, 'dns_rcode': 0,
                 'dns_address': '10.45.0.2', 'https': '200'}

        self.assertFalse(RouteLane.present(state))
        self.assertTrue(RouteLane.present_in_tld(state, '10.45.0.2'))
        for broken in ({'dns_answers': 0}, {'dns_address': '10.45.0.3'}, {'caddy_admin': False}, {'leaf_paths': 0}, {'https': '000'}):
            self.assertFalse(RouteLane.present_in_tld({**state, **broken}, '10.45.0.2'), broken)


if __name__ == '__main__':
    unittest.main()
