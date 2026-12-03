"""CI builds Rust with the version that the shared runtime folder pins (tools/check_rust_pins.py), and not by finding nothing."""
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parent))
import check_rust_pins as pins  # noqa: E402

ROOT = Path(__file__).resolve().parents[1]
CACHE = '.github/actions/agent-cargo-cache/action.yml'
CARGO = '.github/actions/rust-gateway-cargo/action.yml'
WORKFLOW = '.github/workflows/rust-gateway.yml'
NEXTEST = '.github/actions/nextest/action.yml'


class RustPinsTest(unittest.TestCase):
    def setUp(self):
        self.root = Path(self.enterContext(tempfile.TemporaryDirectory()))
        recipe = self.root / pins.RECIPE
        recipe.parent.mkdir(parents=True)
        shutil.copyfile(ROOT / pins.RECIPE, recipe)
        self.recipe = pins.recipe_pins(self.root)
        self.rust, self.nextest = self.recipe['rust'], self.recipe['cargo-nextest']

    def write(self, name, text):
        path = self.root / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text)

    def problems(self):
        return pins.check(self.root)[0]

    def test_the_repository_ties_ci_to_the_recipe_with_at_least_one_pin_read(self):
        problems, _ = pins.check(ROOT)
        self.assertEqual([], problems)
        self.assertTrue([found for found in pins.selections(ROOT) if found[1] == 'rust'], 'a check that reads no CI pin is no check')

    def test_the_recipe_pins_the_toolchain_and_nextest_as_exact_versions(self):
        self.assertEqual(['cargo-nextest', 'rust'], sorted(self.recipe))
        for version in self.recipe.values():
            self.assertRegex(version, r'^\d+\.\d+\.\d+$')

    def test_no_ci_file_that_selects_a_toolchain_fails(self):
        problems = self.problems()
        self.assertEqual(1, len(problems))
        self.assertIn('no CI file selects a Rust toolchain', problems[0])

    def test_a_channel_fails(self):
        self.write(CACHE, 'run: |\n  rustup toolchain install stable --profile minimal --component clippy\n  rustup default stable\n')
        problems = self.problems()
        self.assertEqual(2, len(problems), problems)
        self.assertTrue(all("selects rust 'stable'" in problem for problem in problems))

    def test_a_value_that_cannot_be_traced_fails(self):
        self.write(CACHE, 'run: |\n  rustup toolchain install "$toolchain"\n')
        self.assertIn("selects rust 'toolchain'", ' '.join(self.problems()).replace('$', ''))
        self.write(CACHE, 'run: |\n  toolchain=$(curl https://example.test/rust)\n  rustup toolchain install "$toolchain"\n')
        self.assertTrue([problem for problem in self.problems() if 'which is not an exact version' in problem])

    def test_the_shared_pin_satisfies_it_in_each_form(self):
        self.write(CACHE, 'run: |\n  toolchain=$(bin/rust-pin rust)\n  rustup toolchain install "$toolchain" --profile minimal\n  rustup default "$toolchain"\n')
        self.assertEqual([], self.problems())
        self.assertEqual([(CACHE, 'rust', 'shared', None)] * 2, pins.selections(self.root))
        self.write(CACHE, 'run: |\n  toolchain=$( bin/rust-pin rust )\n  rustup default ${toolchain}\n')
        self.assertEqual([], self.problems())

    def test_the_shared_pin_of_another_tool_does_not_satisfy_it(self):
        self.write(CACHE, 'run: |\n  toolchain=$(bin/rust-pin cargo-nextest)\n  rustup default "$toolchain"\n')
        self.assertTrue([problem for problem in self.problems() if 'not an exact version' in problem])

    def test_every_form_of_an_exact_toolchain_pin_is_read(self):
        self.write(CARGO, f'run: |\n  rustup toolchain install {self.rust} --profile minimal --component clippy\n  rustup default {self.rust}\n')
        self.write(WORKFLOW, f'env:\n  RUSTUP_TOOLCHAIN: {self.rust}\n')
        self.assertEqual([(CARGO, 'rust', 'exact', self.rust)] * 2 + [(WORKFLOW, 'rust', 'exact', self.rust)], pins.selections(self.root))
        self.assertEqual([], self.problems())

    def test_a_different_or_loose_toolchain_fails_in_each_file(self):
        loose = '.'.join(self.rust.split('.')[:2])
        self.write(CARGO, 'run: rustup toolchain install 1.99.0 --profile minimal\n')
        self.write(WORKFLOW, 'env:\n  RUSTUP_TOOLCHAIN: 1.99.0\n')
        self.write(CACHE, f'run: rustup default {loose}\n')
        problems = self.problems()
        self.assertEqual(3, len(problems), problems)
        self.assertIn(f'the recipe pins {self.rust}', problems[0])

    def test_one_stale_pin_fails_beside_a_shared_one(self):
        self.write(CACHE, 'run: |\n  toolchain=$(bin/rust-pin rust)\n  rustup default "$toolchain"\n')
        self.write(WORKFLOW, 'env:\n  RUSTUP_TOOLCHAIN: 1.99.0\n')
        self.assertEqual(1, len(self.problems()))

    def test_without_a_ci_that_runs_nextest_it_has_nothing_to_tie_and_says_so(self):
        self.write(CACHE, 'run: |\n  toolchain=$(bin/rust-pin rust)\n  rustup default "$toolchain"\n')
        problems, notes = pins.check(self.root)
        self.assertEqual([], problems)
        self.assertEqual(1, len(notes))
        self.assertIn('no CI file runs cargo nextest', notes[0])

    def test_a_ci_that_runs_nextest_must_pin_it(self):
        self.write(CACHE, 'run: |\n  toolchain=$(bin/rust-pin rust)\n  rustup default "$toolchain"\n')
        self.write(WORKFLOW, 'steps:\n  - run: cargo nextest run --locked\n')
        problems = self.problems()
        self.assertEqual(1, len(problems), problems)
        self.assertIn('runs cargo nextest, but no CI file installs it', problems[0])
        self.write(NEXTEST, f'run: curl https://get.nexte.st/{self.nextest}/linux | tar -xz\n')
        self.assertEqual([], self.problems())
        self.write(NEXTEST, 'run: |\n  version=$(bin/rust-pin cargo-nextest)\n  curl https://get.nexte.st/$version/linux | tar -xz\n')
        self.assertEqual([], pins.check(self.root)[0])

    def test_a_different_nextest_fails(self):
        self.write(CACHE, 'run: |\n  toolchain=$(bin/rust-pin rust)\n  rustup default "$toolchain"\n')
        self.write(NEXTEST, 'run: curl https://get.nexte.st/0.9.1/linux | tar -xz\n')
        self.assertEqual([f'{NEXTEST} pins cargo-nextest 0.9.1, the recipe pins {self.nextest} ({pins.RECIPE})'], self.problems())

    def test_the_command_exits_one_with_each_problem_and_zero_when_tied(self):
        command = [sys.executable, str(ROOT / 'tools/check_rust_pins.py'), str(self.root)]
        run = subprocess.run(command, capture_output=True, text=True)
        self.assertEqual(1, run.returncode)
        self.assertIn('no CI file selects a Rust toolchain', run.stderr)
        self.write(CACHE, 'run: |\n  toolchain=$(bin/rust-pin rust)\n  rustup default "$toolchain"\n')
        run = subprocess.run(command, capture_output=True, text=True)
        self.assertEqual(0, run.returncode, run.stderr)
        self.assertIn('1 CI pin(s) read', run.stdout)

    def test_bin_rust_pin_prints_the_recipes_version_and_refuses_anything_else(self):
        for tool, version in self.recipe.items():
            self.assertEqual(version + '\n', subprocess.run([sys.executable, str(ROOT / 'bin/rust-pin'), tool], capture_output=True, text=True).stdout)
        refused = subprocess.run([sys.executable, str(ROOT / 'bin/rust-pin'), 'node'], capture_output=True, text=True)
        self.assertEqual(1, refused.returncode)
        self.assertIn('Usage: bin/rust-pin', refused.stderr)


if __name__ == '__main__':
    unittest.main()
