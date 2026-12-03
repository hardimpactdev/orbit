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
RELEASE = '.github/workflows/orbit-cli-release.yml'
PIN_SCRIPT = (
    '          set -euo pipefail\n'
    '          if [ -x bin/rust-pin ]; then\n            rust=$(bin/rust-pin rust)\n          else\n            rust="$ORBIT_RUST_FALLBACK"\n          fi\n'
    '          [[ "$rust" =~ ^[0-9]+\\.[0-9]+\\.[0-9]+$ ]] || { echo "No exact Rust version: $rust" >&2; exit 1; }\n'
    '          echo "rust=$rust" >> "$GITHUB_OUTPUT"\n')
PIN_STEP = '      - name: Read the pinned Rust version\n        id: pin\n        run: |\n' + PIN_SCRIPT
ACTION_STEP = '      - name: Install the Rust toolchain\n        uses: dtolnay/rust-toolchain@b725eda525362e7cf34af9a7243cac1e3f01a7ec\n        with:\n{inputs}'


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

    def release(self, *steps, fallback=True):
        """A release workflow whose one job has the steps; `fallback` is its ORBIT_RUST_FALLBACK value, or True for the recipe's, or None."""
        self.jobs({'agent-linux': steps}, fallback=fallback)

    def jobs(self, jobs, fallback=True):
        self.write(CACHE, 'run: |\n  toolchain=$(bin/rust-pin rust)\n  rustup default "$toolchain"\n')
        constant = self.rust if fallback is True else fallback
        env = f'env:\n  ORBIT_RUST_FALLBACK: {constant}\n' if constant else ''
        self.write(RELEASE, env + 'jobs:\n' + ''.join(f'  {name}:\n    steps:\n' + ''.join(steps) for name, steps in jobs.items()))

    def action(self, **inputs):
        return ACTION_STEP.format(inputs=''.join(f'          {name}: {value}\n' for name, value in inputs.items()))

    def test_the_real_release_workflow_installs_the_recipes_rust_in_both_jobs(self):
        release = [found for found in pins.selections(ROOT) if found[0] == RELEASE]
        self.assertEqual([(RELEASE, 'rust', 'exact', self.rust)] + [(RELEASE, 'rust', 'shared', None)] * 2, release)

    def test_the_release_workflow_may_take_the_shared_pin_or_the_exact_version(self):
        shared = '${{ steps.pin.outputs.rust }}'
        self.release(PIN_STEP, self.action(toolchain=shared, targets='x86_64-unknown-linux-musl'))
        self.assertEqual([(RELEASE, 'rust', 'exact', self.rust), (RELEASE, 'rust', 'shared', None)],
                         [found for found in pins.selections(self.root) if found[0] == RELEASE])
        self.assertEqual([], self.problems())
        self.release(self.action(toolchain=self.rust))
        self.assertEqual([], self.problems())

    def test_the_release_workflow_fails_without_a_toolchain_input_which_floats_to_stable(self):
        self.release(PIN_STEP, self.action(targets='x86_64-unknown-linux-musl'))
        problems = self.problems()
        self.assertEqual(1, len(problems), problems)
        self.assertIn('no `toolchain` input, which floats to stable', problems[0])

    def test_the_release_workflow_fails_with_a_channel_or_another_version(self):
        for toolchain in ('stable', 'nightly', '1.99.0', '1.100'):
            with self.subTest(toolchain=toolchain):
                self.release(self.action(toolchain=toolchain))
                self.assertEqual(1, len(self.problems()), self.problems())

    def test_the_release_workflow_fails_when_the_step_output_is_not_the_recipes_pin(self):
        stale = '      - name: Read a Rust version\n        id: pin\n        run: echo "rust=1.99.0" >> "$GITHUB_OUTPUT"\n'
        use = self.action(toolchain='${{ steps.pin.outputs.rust }}')
        for steps in ((use,),  # no step with that id
                      (stale, use),  # an id that reads no pin
                      (PIN_STEP, self.action(toolchain='${{ steps.pin.outputs.other }}')),  # another output
                      (use, PIN_STEP)):  # a step after the install
            with self.subTest(steps=steps):
                self.release(*steps)
                self.assertEqual(1, len(self.problems()), self.problems())

    def test_a_step_output_of_another_job_is_not_read(self):
        use = self.action(toolchain='${{ steps.pin.outputs.rust }}')
        self.jobs({'agent-linux': [PIN_STEP, use], 'agent-macos': [use]})
        problems = self.problems()
        self.assertEqual(1, len(problems), problems)
        self.assertIn('no earlier step of the job has that id', problems[0])
        self.jobs({'agent-linux': [PIN_STEP, use], 'agent-macos': [PIN_STEP, use]})
        self.assertEqual([], self.problems())

    def test_a_later_job_cannot_borrow_the_pin_step_of_an_earlier_one_even_with_the_same_step_name(self):
        use = self.action(toolchain='${{ steps.pin.outputs.rust }}')
        self.jobs({'agent-macos': [use], 'agent-linux': [PIN_STEP, use]})
        self.assertEqual(1, len(self.problems()))

    def test_a_pin_step_must_fail_on_a_failed_or_inexact_read_and_have_the_fallback(self):
        use = self.action(toolchain='${{ steps.pin.outputs.rust }}')
        weaker = {
            'no strict shell': PIN_STEP.replace('          set -euo pipefail\n', ''),
            'no exact-version test': PIN_STEP.replace('=~ ^[0-9]', '== ^[0-9]'),
            'no fallback for an old release commit': PIN_STEP.replace('rust="$ORBIT_RUST_FALLBACK"', 'rust=""'),
            'no read of the recipe pin': PIN_STEP.replace('$(bin/rust-pin rust)', '$(echo 1.100.1)'),
            'emits a different version': PIN_STEP.replace('echo "rust=$rust"', 'echo "rust=stable"'),
            'validates another variable': PIN_STEP.replace('"$rust" =~', '"$other" =~'),
            'no output': PIN_STEP.replace('echo "rust=$rust" >> "$GITHUB_OUTPUT"', 'echo "$rust"'),
        }
        for reason, step in weaker.items():
            with self.subTest(reason):
                self.release(step, use)
                self.assertEqual(1, len(self.problems()), self.problems())

    def test_the_fallback_constant_must_exist_and_equal_the_recipes_pin(self):
        use = self.action(toolchain='${{ steps.pin.outputs.rust }}')
        self.release(PIN_STEP, use, fallback='1.99.0')
        problems = self.problems()
        self.assertEqual(1, len(problems), problems)
        self.assertIn(f'pins rust 1.99.0, the recipe pins {self.rust}', problems[0])
        self.release(PIN_STEP, use, fallback='stable')
        self.assertEqual(1, len([problem for problem in self.problems() if "selects rust 'stable'" in problem]))
        self.release(PIN_STEP, use, fallback=None)
        self.assertTrue([problem for problem in self.problems() if 'no earlier step' in problem or 'ORBIT_RUST_FALLBACK' in problem], self.problems())
        self.release(PIN_STEP, use)
        self.assertEqual([], self.problems())

    def workflow(self, jobs, env=True):
        """A release workflow from YAML text: the jobs as written (comments and all), and the workflow-level env of the fallback."""
        self.write(CACHE, 'run: |\n  toolchain=$(bin/rust-pin rust)\n  rustup default "$toolchain"\n')
        constant = f'env:\n  ORBIT_RUST_FALLBACK: {self.rust}\n' if env is True else (env or '')
        self.write(RELEASE, constant + 'jobs:\n' + jobs)

    def test_a_comment_on_a_job_key_does_not_move_a_step_to_another_job(self):
        use = self.action(toolchain='${{ steps.pin.outputs.rust }}')
        linux = '  agent-linux:\n    steps:\n' + PIN_STEP + use
        # The macOS job has no pin step. A comment on its key must not make the Linux job's step count for it.
        self.workflow(linux + '  agent-macos:  # the macOS agent\n    steps:\n' + use)
        problems = self.problems()
        self.assertEqual(1, len(problems), problems)
        self.assertIn('no earlier step of the job has that id', problems[0])
        # With its own pin step, the same commented key passes.
        self.workflow(linux + '  agent-macos:  # the macOS agent\n    steps:\n' + PIN_STEP + use)
        self.assertEqual([], self.problems())

    def test_a_producer_of_another_output_key_does_not_write_the_one_that_is_read(self):
        use = self.action(toolchain='${{ steps.pin.outputs.rust }}')
        for key in ('pinned_rust', 'xrust', 'rust_version', 'RUST'):
            with self.subTest(key=key):
                self.release(PIN_STEP.replace('echo "rust=$rust"', f'echo "{key}=$rust"'), use)
                problems = self.problems()
                self.assertEqual(1, len(problems), problems)
                self.assertIn('writes no output `rust`', problems[0])
        # The key as a value, a variable name or a comment is no write either.
        for line in ('echo "x=rust=$rust" >> "$GITHUB_OUTPUT"', '# echo "rust=$rust" >> "$GITHUB_OUTPUT"', 'echo "rust=$rust"'):
            with self.subTest(line=line):
                self.release(PIN_STEP.replace('echo "rust=$rust" >> "$GITHUB_OUTPUT"', line), use)
                self.assertEqual(1, len(self.problems()), self.problems())

    def test_the_fallback_must_be_workflow_level_env_and_not_overridden_below_it(self):
        use = self.action(toolchain='${{ steps.pin.outputs.rust }}')
        job = '  agent-linux:\n    steps:\n' + PIN_STEP + use
        # Moved into one job's env: the workflow level has none.
        self.workflow(f'  agent-linux:\n    env:\n      ORBIT_RUST_FALLBACK: {self.rust}\n    steps:\n' + PIN_STEP + use, env=False)
        problems = self.problems()
        self.assertEqual(1, len(problems), problems)
        self.assertIn('has no workflow-level `env` ORBIT_RUST_FALLBACK', problems[0])
        # Overridden by a job's or a step's env under a correct workflow-level constant.
        self.workflow(f'  agent-linux:\n    env:\n      ORBIT_RUST_FALLBACK: 1.99.0\n    steps:\n' + PIN_STEP + use)
        self.assertIn('overrides ORBIT_RUST_FALLBACK', ' '.join(self.problems()))
        self.workflow(job.replace('        id: pin\n', f'        id: pin\n        env:\n          ORBIT_RUST_FALLBACK: 1.99.0\n'))
        self.assertIn('overrides ORBIT_RUST_FALLBACK', ' '.join(self.problems()))
        # A workflow-level constant that differs from the recipe still fails.
        self.workflow(job, env='env:\n  ORBIT_RUST_FALLBACK: 1.99.0\n')
        self.assertTrue([problem for problem in self.problems() if f'pins rust 1.99.0, the recipe pins {self.rust}' in problem])
        self.workflow(job)
        self.assertEqual([], self.problems())

    def test_the_pin_step_does_not_count_lines_that_are_shell_comments(self):
        use = self.action(toolchain='${{ steps.pin.outputs.rust }}')
        commented = PIN_STEP.replace('          set -euo pipefail\n', '          # set -euo pipefail\n')
        self.release(commented, use)
        self.assertIn('lacks `set -euo pipefail`', ' '.join(self.problems()))

    def test_a_workflow_that_is_not_valid_yaml_fails(self):
        self.write(CACHE, 'run: |\n  toolchain=$(bin/rust-pin rust)\n  rustup default "$toolchain"\n')
        self.write(RELEASE, 'jobs:\n  agent-linux:\n    steps:\n      - name: [unclosed\n')
        self.assertTrue([problem for problem in self.problems() if 'not valid YAML' in problem], self.problems())

    def test_each_toolchain_step_of_the_release_workflow_is_checked(self):
        self.release(PIN_STEP, self.action(toolchain='${{ steps.pin.outputs.rust }}'), self.action(targets='aarch64-apple-darwin'))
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
