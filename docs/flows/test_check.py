"""Tests for docs/flows/check.py and build.py: `python3 -m unittest discover -s docs/flows`."""
import io
import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))

import build  # noqa: E402
import check  # noqa: E402

ARROWS = ['-->>', '->>', '--x', '-x', '--)', '-)']
ICONS = {'gateway', 'server'}
TONES = {'blue', 'amber'}
HEAD = 'sequenceDiagram\n  participant G as Hub\n  participant A as Agent\n'


class ChartSyntax(unittest.TestCase):
    def problems(self, body: str, head: str = HEAD) -> list[str]:
        with tempfile.TemporaryDirectory() as root:
            path = Path(root) / 'docs' / 'flows' / 'test' / 'chart.mmd'
            path.parent.mkdir(parents=True)
            path.write_text(head + body)
            with mock.patch.object(check, 'ROOT', Path(root)):
                return check_chart(path)

    def test_every_statement_the_renderer_draws_passes(self):
        body = (
            '  autonumber\n  %% lane G icon=gateway pill=intent tone=blue\n'
            '  G->>A: call<br/>detail\n  %%> Why:\n  A--)G: progress\n  A-)G: event\n  G->>G: to itself\n'
            '  alt ok\n    A-->>G: reply\n  else failed\n    A--xG: error\n    G-xA: stop\n  end\n'
            '  par one\n    Note over G,A: both\n  and two\n    Note over A: one\n  end\n'
        )
        self.assertEqual(self.problems(body), [])

    def test_an_arrow_the_renderer_does_not_draw_is_named(self):
        for arrow in ('->', '-->', '<<->>', '-\\\\'):
            with self.subTest(arrow=arrow):
                found = self.problems(f'  G{arrow}A: dropped\n')
                self.assertEqual(len(found), 1, found)
                self.assertIn(f'arrow `{arrow}` is not drawn by docs/sequence-diagram.js', found[0])
                self.assertTrue(found[0].startswith('docs/flows/test/chart.mmd:4: '), found[0])

    def test_an_undeclared_participant_is_named(self):
        self.assertIn('participant X is not declared', self.problems('  G->>X: lost\n')[0])
        self.assertIn('participant X is not declared', self.problems('  Note over G,X: lost\n')[0])
        self.assertIn('participant X is not declared', self.problems('  %% lane X tone=blue\n')[0])

    def test_blocks_balance(self):
        self.assertIn('never closed', self.problems('  alt a\n    G->>A: x\n')[0])
        self.assertIn('closes no block', self.problems('  end\n')[0])
        self.assertIn('outside a block', self.problems('  else b\n')[0])

    def test_an_unknown_statement_tone_or_icon_is_named(self):
        self.assertIn('does not draw this line', self.problems('  activate G\n')[0])
        self.assertIn('tone `teal`', self.problems('  %% lane G tone=teal\n')[0])
        self.assertIn('icon `cloud`', self.problems('  %% lane G icon=cloud\n')[0])

    def test_a_chart_starts_with_sequence_diagram(self):
        self.assertIn('first statement must be sequenceDiagram', self.problems('', head='  participant G\n')[0])

    def test_invalid_outcomes_report_the_source_line(self):
        valid = '%% outcome: repeat | A | succeeded | rule_exists | Already active'
        for line, error in [
            (valid.replace(':', ''), 'expected %% outcome:'),
            (valid.replace('repeat', 'Bad ID'), 'invalid outcome ID'),
            (valid.replace('repeat', '1st'), 'invalid outcome ID'),
            (valid.replace(' A ', ' X '), 'outcome lane'),
            (valid.replace('succeeded', 'running'), 'invalid outcome status'),
            (valid.replace('succeeded', '202'), 'invalid outcome status'),
            (valid.replace('rule_exists', ''), 'all fields required'),
            (valid.rsplit('|', 1)[0], 'all fields required'),
            (valid + ' | extra', 'expected %% outcome:'),
        ]:
            with self.subTest(line=line):
                found = self.problems(line)
                self.assertEqual(len(found), 1)
                self.assertIn(f'docs/flows/test/chart.mmd:4: {error}', found[0])
        self.assertIn('chart.mmd:5: duplicate outcome ID', self.problems(valid + '\n' + valid)[0])


def check_chart(path: Path) -> list[str]:
    problems, _ = check.check_chart(path, ARROWS, ICONS, TONES)
    return problems


class Outcomes(unittest.TestCase):
    def export(self, *args):
        return subprocess.run([sys.executable, check.__file__, '--outcomes', *args], text=True, capture_output=True)

    def test_firewall_create(self):
        chart = 'firewall-rule/create'
        result = self.export(chart)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout, self.export(chart).stdout)
        records = json.loads(result.stdout)
        by_id = {row['id']: row for row in records}
        self.assertEqual(len(records), len(by_id))
        for ident, lane, status, code in [
            ('applied-allow', 'N', 'succeeded', 'applied'),
            ('applied-deny', 'N', 'succeeded', 'applied'),
            ('unchanged-repeat', 'N', 'succeeded', 'rule_exists'),
            ('protected-allow', 'N', 'succeeded', 'rule_exists'),
            ('invalid-request', 'GW', '422', 'validation.failed'),
            ('refused-protected-port', 'GW', '422', 'firewall_rule.protected_port'),
            ('agent-protected-port', 'N', 'failed', 'firewall_rule.protected_port'),
            ('offline', 'GW', 'failed', 'node.offline'),
            ('allow-unavailable', 'N', 'failed', 'firewall_rule.allow_unavailable'),
            ('verify-failed', 'N', 'failed', 'firewall_rule.verify_failed'),
            ('store-failed', 'N', 'failed', 'firewall_rule.store_failed'),
        ]:
            row = by_id[ident]
            self.assertEqual((row['lane'], row['status'], row['code']), (lane, status, code))
        self.assertIn('protected=true', by_id['protected-allow']['summary'])
        self.assertIn('rule_id=null', by_id['protected-allow']['summary'])
        self.assertNotIn('%% outcome:', build.load_chart(chart)['src'])

    def test_unannotated_chart(self):
        result = self.export('firewall-rule/list')
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(json.loads(result.stdout), [])

    def test_bad_record_prevents_partial_export(self):
        with tempfile.TemporaryDirectory() as root:
            path = Path(root) / 'chart.mmd'
            path.write_text(HEAD + '%% outcome: ok | A | succeeded | applied | Done\n%% outcome: broken\n')
            with (
                mock.patch.object(check, 'ROOT', Path(root)),
                mock.patch.object(check, 'FLOWS', Path(root)),
                mock.patch.object(sys, 'argv', ['check.py', '--outcomes', 'chart']),
                mock.patch.object(sys, 'stdout', io.StringIO()) as stdout,
                mock.patch.object(sys, 'stderr', io.StringIO()) as stderr,
            ):
                self.assertNotEqual(check.main(), 0)
                self.assertEqual(stdout.getvalue(), '')
                self.assertIn('chart.mmd:5:', stderr.getvalue())

    def test_cli_errors_have_no_json(self):
        for args, message in [
            ((), 'expected one argument'),
            (('missing/chart',), 'unknown chart'),
            (('firewall-rule/create', 'extra'), 'unrecognized arguments'),
        ]:
            with self.subTest(args=args):
                result = self.export(*args)
                self.assertNotEqual(result.returncode, 0)
                self.assertEqual(result.stdout, '')
                self.assertIn(message, result.stderr)


class Renderer(unittest.TestCase):
    def test_the_lists_come_from_the_renderer_and_the_stylesheet(self):
        source = (build.DOCS / 'sequence-diagram.js').read_text()
        self.assertEqual(check.renderer_arrows(source), ARROWS)
        self.assertLessEqual({'gateway', 'server', 'terminal', 'workflow', 'database', 'cloud', 'desktop', 'mobile', 'browser', 'lsp'}, check.renderer_icons(source))
        tones = check.stylesheet_tones((build.DOCS / 'flow.css').read_text())
        self.assertLessEqual({'gray', 'blue', 'green', 'amber', 'purple', 'indigo', 'teal', 'red'}, tones)

    def test_a_tone_needs_both_themes(self):
        css = '.flow{\n  --gray:#000;--blue:#00f;--teal:#0ff}\n.dark .flow{\n  --gray:#fff;--blue:#99f}\n'
        self.assertEqual(check.stylesheet_tones(css), {'gray', 'blue'})


class Proofs(unittest.TestCase):
    def run_check(self, catalog: str, listed: str, charts: set[str]) -> list[str]:
        with tempfile.TemporaryDirectory() as root:
            run, uncharted = Path(root) / 'run.ts', Path(root) / 'uncharted.txt'
            run.write_text(catalog)
            uncharted.write_text(listed)
            with mock.patch.object(check, 'CATALOG', run), mock.patch.object(check, 'UNCHARTED', uncharted):
                return check.check_proofs(charts)

    def test_a_proof_names_existing_or_listed_charts(self):
        catalog = '{ test: "node/a", chart: "node/add", covers: [\n  "node/list",\n  "vault/manage",\n], seconds: 1 },'
        charts = {'node/add', 'node/list'}
        self.assertEqual(self.run_check(catalog, '# no chart yet\nvault/manage\n', charts), [])
        for missing in ('node/add', 'node/list'):
            found = self.run_check(catalog, 'vault/manage\n', charts - {missing})
            self.assertEqual(len(found), 1, found)
            self.assertIn(f'proofs/run.ts: chart {missing} does not exist', found[0])
        self.assertIn('no proof names a chart', self.run_check('', '', charts)[0])

    def test_the_list_only_shrinks(self):
        catalog = '{ test: "node/a", chart: "node/add", seconds: 1 },'
        self.assertIn('chart node/add exists now; remove the line', self.run_check(catalog, 'node/add\n', {'node/add'})[0])
        self.assertIn('no proof names gone/chart', self.run_check(catalog, 'gone/chart\n', {'node/add'})[0])


class Data(unittest.TestCase):
    def test_one_script_per_chart_and_cleanup(self):
        chart = {'kind': 'example', 'src': 'sequenceDiagram'}
        charts = {'task/z': chart, 'overview': chart, 'task/sub/a': chart}
        with tempfile.TemporaryDirectory() as root, mock.patch.object(build, 'DOCS', Path(root)), \
                mock.patch.object(build, 'collect_placed', return_value=charts):
            output = Path(root) / 'flows-data'
            self.assertEqual(build.main([]), 0)
            task = output / 'task/z.js'
            self.assertEqual({path.relative_to(output).as_posix() for path in output.rglob('*.js')},
                             {'task/z.js', 'overview.js', 'task/sub/a.js'})
            for name in charts:
                self.assertEqual((output / f'{name}.js').read_text(), build.render(name, chart))
            self.assertEqual(build.main(['--check']), 0)

            for path, content in [(task, None), (task, b'stale'), (output / 'task.js', b'old bundle'),
                                  (output / 'gone/chart.js', b'extra'),
                                  (Path(root) / 'flows-data.js', b'old')]:
                with self.subTest(path=path, content=content):
                    if content is None:
                        path.unlink()
                    else:
                        path.parent.mkdir(exist_ok=True)
                        path.write_bytes(content)
                    self.assertEqual(build.main(['--check']), 1)
                    self.assertEqual(path.read_bytes() if path.exists() else None, content)
                    self.assertEqual(build.main([]), 0)
                    self.assertEqual(build.main(['--check']), 0)


if __name__ == '__main__':
    unittest.main()
