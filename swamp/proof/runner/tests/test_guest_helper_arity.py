"""The host Instance fixture modes of the clone guest helper take exactly the arguments their lanes send.

`host-instance` keeps its six-argument contract for the process lanes (`process:start`, `process:restart`); only
`host-route-instance`, the access lane's, takes the checkout's branch and starting commit."""
import ast
import re
import unittest
from pathlib import Path

GUEST = Path(__file__).resolve().parents[4] / 'tools' / 'swamp-proof-guest'


def helper_arity(mode):
    """The `count($argv)` a mode of clone-lifecycle.php requires: the script, the mode and its arguments."""
    found = re.findall(r"\$mode === '" + re.escape(mode) + r"' && count\(\$argv\) === (\d+)", (GUEST / 'clone-lifecycle.php').read_text())
    assert len(found) == 1, f'{mode}: {found}'
    return int(found[0])


def caller_arities(module, mode):
    """Each `self.helper(mode, ...)` call of a lane module, as the `$argv` count it makes (script and mode included)."""
    counts = []
    for node in ast.walk(ast.parse((GUEST / module).read_text())):
        if isinstance(node, ast.Call) and isinstance(node.func, ast.Attribute) and node.func.attr == 'helper' and node.args \
                and isinstance(node.args[0], ast.Constant) and node.args[0].value == mode:
            counts.append(1 + len(node.args))
    return counts


class GuestHelperArity(unittest.TestCase):
    def test_host_instance_keeps_its_six_arguments_for_the_process_lanes(self):
        self.assertEqual(helper_arity('host-instance'), 6)
        self.assertEqual(caller_arities('process_control.py', 'host-instance'), [6])

    def test_host_route_instance_takes_the_branch_and_commit(self):
        self.assertEqual(helper_arity('host-route-instance'), 8)
        self.assertEqual(caller_arities('route_access.py', 'host-route-instance'), [8])

    def test_host_instance_records_no_branch_or_commit_argument(self):
        body = (GUEST / 'clone-lifecycle.php').read_text().split("$mode === 'host-instance' &&", 1)[1].split('} elseif', 1)[0]
        self.assertNotIn('$argv[6]', body)
        self.assertNotIn('$argv[7]', body)


if __name__ == '__main__':
    unittest.main()
