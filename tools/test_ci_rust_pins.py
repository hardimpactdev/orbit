"""The Rust pins of CI and of the shared runtime folder name one version (tools/check_rust_pins.py)."""
import json
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parent))
import check_rust_pins as pins  # noqa: E402

ROOT = Path(__file__).resolve().parents[1]


class RustPinsTest(unittest.TestCase):
    def setUp(self):
        self.root = Path(self.enterContext(tempfile.TemporaryDirectory()))
        recipe = self.root / pins.RECIPE
        recipe.parent.mkdir(parents=True)
        shutil.copyfile(ROOT / pins.RECIPE, recipe)
        self.recipe = pins.recipe_pins(self.root)

    def write(self, name, text):
        path = self.root / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text)

    def test_the_repository_pins_agree(self):
        self.assertEqual([], pins.mismatches(ROOT))

    def test_the_recipe_pins_the_toolchain_and_nextest_as_exact_versions(self):
        self.assertEqual(['cargo-nextest', 'rust'], sorted(self.recipe))
        for version in self.recipe.values():
            self.assertRegex(version, r'^\d+\.\d+\.\d+$')

    def test_no_ci_file_is_no_pin(self):
        self.assertEqual([], pins.ci_pins(self.root))
        self.assertEqual([], pins.mismatches(self.root))

    def test_a_channel_pins_nothing(self):
        self.write('.github/actions/agent-cargo-cache/action.yml',
                   'run: |\n  rustup toolchain install stable --profile minimal --component clippy\n  rustup default stable\n')
        self.assertEqual([], pins.ci_pins(self.root))

    def test_every_form_of_the_toolchain_pin_is_read(self):
        version = self.recipe['rust']
        self.write('.github/actions/rust-gateway-cargo/action.yml',
                   f'run: |\n  rustup toolchain install {version} --profile minimal --component clippy\n  rustup default {version}\n')
        self.write('.github/workflows/rust-gateway.yml', f'env:\n  RUSTUP_TOOLCHAIN: {version}\n')
        self.write('.github/actions/agent-cargo-cache/action.yml', f'run: |\n  toolchain={version}\n')
        self.assertEqual([('.github/actions/rust-gateway-cargo/action.yml', 'rust', version)] * 2
                         + [('.github/workflows/rust-gateway.yml', 'rust', version),
                            ('.github/actions/agent-cargo-cache/action.yml', 'rust', version)], pins.ci_pins(self.root))
        self.assertEqual([], pins.mismatches(self.root))

    def test_a_different_toolchain_fails_in_each_file(self):
        self.write('.github/actions/rust-gateway-cargo/action.yml', 'run: rustup toolchain install 1.99.0 --profile minimal\n')
        self.write('.github/workflows/rust-gateway.yml', 'env:\n  RUSTUP_TOOLCHAIN: 1.99.0\n')
        self.write('.github/actions/agent-cargo-cache/action.yml', 'run: toolchain=1.99.0\n')
        self.assertEqual(3, len(pins.mismatches(self.root)))
        self.assertIn(f"the recipe pins {self.recipe['rust']}", pins.mismatches(self.root)[0])

    def test_a_loose_version_is_not_the_recipes_exact_one(self):
        loose = '.'.join(self.recipe['rust'].split('.')[:2])
        self.write('.github/workflows/rust-gateway.yml', f'env:\n  RUSTUP_TOOLCHAIN: {loose}\n')
        self.assertEqual(1, len(pins.mismatches(self.root)))

    def test_nextest_must_match_too(self):
        self.write('.github/actions/nextest/action.yml', 'run: curl https://get.nexte.st/0.9.1/linux | tar -xz\n')
        self.assertEqual([f"nextest/action.yml pins cargo-nextest 0.9.1, the recipe pins {self.recipe['cargo-nextest']} ({pins.RECIPE})"],
                         [problem.replace('.github/actions/', '') for problem in pins.mismatches(self.root)])
        self.write('.github/actions/nextest/action.yml', f"run: curl https://get.nexte.st/{self.recipe['cargo-nextest']}/linux | tar -xz\n")
        self.assertEqual([], pins.mismatches(self.root))

    def test_the_command_exits_one_with_each_difference(self):
        self.write('.github/workflows/rust-gateway.yml', 'env:\n  RUSTUP_TOOLCHAIN: 1.99.0\n')
        run = subprocess.run([sys.executable, str(ROOT / 'tools/check_rust_pins.py'), str(self.root)], capture_output=True, text=True)
        self.assertEqual(1, run.returncode)
        self.assertIn('rust-gateway.yml pins rust 1.99.0', run.stderr)
        self.assertIn('1 differ', run.stdout)
        json.loads((self.root / pins.RECIPE).read_text())


if __name__ == '__main__':
    unittest.main()
