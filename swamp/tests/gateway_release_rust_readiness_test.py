"""A failed Rust start blocks activation only for a configured Rust family."""
import subprocess
import unittest
from pathlib import Path

RELEASE = Path(__file__).resolve().parents[1] / "scripts" / "gateway-release-container.sh"


class RustReadinessTest(unittest.TestCase):
    def readiness(self, policy, action, unit_status=1):
        script = RELEASE.read_text()
        functions = script[script.index("start_rust()"):script.index("verify_candidate()")]
        return subprocess.run(
            ["bash", "-ec", functions + """
                rust_units=(orbit-gateway-rust.service orbit-gateway-rust-worker.service)
                rust_release_policy() { echo "$test_policy"; }
                enter() { shift; echo "$*"; return "$unit_status"; }
                fail() { echo "$*" >&2; exit 1; }
                test_policy=$1 unit_status=$3
                start_rust candidate "$2"
                echo php-ready
            """, "readiness-test", policy, action, str(unit_status)],
            capture_output=True, text=True, check=False,
        )

    def test_php_release_continues_and_logs_failed_start(self):
        for action in ("start", "restart"):
            with self.subTest(action=action):
                result = self.readiness("optional", action)
                self.assertEqual(result.returncode, 0)
                self.assertIn("optional Rust Gateway failed to start", result.stderr)
                self.assertIn("php-ready", result.stdout)

    def test_enabled_family_requires_both_units(self):
        for action in ("start", "restart"):
            with self.subTest(action=action):
                result = self.readiness("required", action)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("enabled Rust Gateway failed readiness", result.stderr)
                self.assertNotIn("php-ready", result.stdout)
                self.assertIn(f"systemctl {action} orbit-gateway-rust.service orbit-gateway-rust-worker.service",
                              result.stdout)
                self.assertIn("php-ready", self.readiness("required", action, 0).stdout)


if __name__ == "__main__":
    unittest.main()
