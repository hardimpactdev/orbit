"""The route lane's Node scripts work on the Caddyfile's own bytes: `GROUPS` hashes each block of a scope with its trailing spaces and
last newline, and `PARTIAL` edits only the departing site's block inside a clone's shared `app-instance-<id>` group."""
import ast
import json
import re
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

GUEST = Path(__file__).resolve().parents[4] / 'tools' / 'swamp-proof-guest'

HEADER = '# Managed by Orbit: Node Caddy build\n{\n}\n'
# The recorded format (proof run 38031, Op 386's guard read): addresses with a scheme, nested blocks, a dev site on port 444.
MAIN = '# orbit: app-dev app-instance-16\nhttps://owner.proof-clones-95efde14.nested-dev {\n\tlog {\n\t\toutput discard\n\t}\n\treverse_proxy 10.44.0.16:80\n}\n'
WEB_ROOT = '# orbit: app-dev app-instance-16\nhttps://owned-95efde14.proof.test {\n\tlog {\n\t\toutput discard\n\t}\n\troot * /srv/workspace/public\n}\n'
WEB_ROOT_DEV = '# orbit: app-dev app-instance-16-dev\nhttps://owned-95efde14.proof.test:444 {\n\treverse_proxy 10.44.0.16:5173\n}\n'
MERGED = '# orbit: app-dev app-instance-17\nhttps://merged.proof-clones-95efde14.nested-dev {\n\treverse_proxy 10.44.0.17:80\n}\n'
MARK = '\t# proof: a change the Gateway did not render\n'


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
        hashes = [json.loads(self.run_on('GROUPS', text, 'app-instance-17')[0].stdout)
                  for text in (file, file + '\n\n', file[:-1], file[:-2] + '} \n')]

        self.assertEqual(len(hashes[0]), 1)
        # Blank lines after the last block separate it from a next one; its own bytes are the same.
        self.assertEqual(hashes[1], hashes[0])
        self.assertNotEqual(hashes[2], hashes[0])
        self.assertNotEqual(hashes[3], hashes[0])

    def test_partial_edits_only_the_departing_https_block_in_a_shared_group(self):
        # As the Node held it in proof run 38031: the departing web-root site first, beside the main site under one marker.
        file = HEADER + '\n' + WEB_ROOT + '\n' + MAIN + '\n' + WEB_ROOT_DEV + '\n' + MERGED
        answer, edited = self.run_on('PARTIAL', file, 'owned-95efde14.proof.test')

        self.assertEqual(answer.returncode, 0, answer.stderr)
        self.assertEqual(edited, file.replace('https://owned-95efde14.proof.test {\n', 'https://owned-95efde14.proof.test {\n' + MARK))
        self.assertEqual(edited.count(MARK), 1)
        # The case's restore takes the one line out again, byte for byte.
        with tempfile.TemporaryDirectory() as folder:
            path = Path(folder) / 'Caddyfile'
            path.write_text(edited)
            subprocess.run(['sh', '-eu', '-c', 'sed -i "/^\\t# proof: a change the Gateway did not render\\$/d" "$1"', 'sh', str(path)], check=True)
            self.assertEqual(path.read_text(), file)
        # Only the dev site left: the line goes into it. A host no site serves changes nothing.
        self.assertEqual(self.run_on('PARTIAL', HEADER + '\n' + WEB_ROOT_DEV, 'owned-95efde14.proof.test')[1].count(MARK), 1)
        self.assertNotEqual(self.run_on('PARTIAL', file, 'absent.proof.test')[0].returncode, 0)
        self.assertEqual(self.run_on('PARTIAL', file, 'absent.proof.test')[1], file)


    def test_partial_reads_openers_as_caddys_lexer_does(self):
        commented = WEB_ROOT.replace('https://owned-95efde14.proof.test {', 'https://owned-95efde14.proof.test { # keep this upstream until cutover')
        # A comment-only line naming the host, and a quoted `#` and brace in a directive before the site, open nothing.
        note = '# https://owned-95efde14.proof.test {\n'
        quoted = MERGED.replace('\treverse_proxy', '\trespond "#1 { not a block"\n\treverse_proxy')
        file = HEADER + '\n' + quoted + '\n' + note + commented
        answer, edited = self.run_on('PARTIAL', file, 'owned-95efde14.proof.test')

        self.assertEqual(answer.returncode, 0, answer.stderr)
        self.assertEqual(edited, file.replace('until cutover\n', 'until cutover\n' + MARK))
        self.assertNotEqual(self.run_on('PARTIAL', HEADER + '\n' + note, 'owned-95efde14.proof.test')[0].returncode, 0)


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


def layout(blocks):
    return '# Managed by Orbit: Node Caddy build\n{\n}\n' + ''.join(f'\n# orbit: {marker}\n{address}\n}}\n' for marker, address in blocks)


class MergeLayoutTest(unittest.TestCase):
    """route-withdrawal-after-swamp-merge's precondition: the live Caddyfile is in a layout no Gateway whole-file render has."""

    @classmethod
    def setUpClass(cls):
        sys.path.insert(0, str(GUEST))
        from route_lifecycle import merged_out_of_render_order

        cls.check = staticmethod(merged_out_of_render_order)
        cls.runs = json.loads((Path(__file__).parent / 'fixtures' / 'route_merge_layouts.json').read_text())

    def test_the_recorded_merge_layouts_pass_and_the_recorded_render_does_not(self):
        for run in ('37986', '38031'):
            self.assertTrue(self.check(layout(self.runs[run]['live']), self.runs[run]['merged']), run)
        self.assertFalse(self.check(layout(self.runs['38031']['captured']), self.runs['38031']['merged']))

    def test_a_merge_after_a_later_sorting_route_differs_from_every_render_by_construction(self):
        # The Gateway's render: each section's sites sorted by name. Swamp's merge: the new Route's blocks appended at the end.
        def render(blocks):
            sections = {}
            for marker, address in blocks:
                sections.setdefault(re.sub(r'^app-dev app-instance-\d+', '', marker), []).append((marker, address))
            return [block for section in sections.values() for block in sorted(section, key=lambda block: block[1])]

        live = self.runs['38031']['live']
        merged = self.runs['38031']['merged']
        mine = [block for block in live if merged in block[1]]
        before = render([block for block in live if block not in mine])
        self.assertTrue(self.check(layout(before + mine), merged))
        self.assertFalse(self.check(layout(render(before + mine)), merged))
        # A merged name that sorts after every other site would be appended where a render puts it too: the case's names prevent it.
        late = [[marker, address.replace('merged.', 'zz-merged.')] for marker, address in mine]
        self.assertFalse(self.check(layout(before + late), merged.replace('merged.', 'zz-merged.')))
        self.assertLess(merged.split('.')[0], min(address.split('//')[-1] for _, address in before))


if __name__ == '__main__':
    unittest.main()
