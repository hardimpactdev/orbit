"""Cross-product consistency test between Orbit proto CEF constants and Conn's chromium-pin.json.

Kept under tools/ci-plan/ so crates/proto stays independently buildable and testable without
reading across the Orbit/Conn product boundary.
"""

from __future__ import annotations

import json
from pathlib import Path
import re
import unittest

ROOT = Path(__file__).resolve().parents[2]
PROTO_SIGNING_RS = ROOT / "crates/proto/src/macos_signing.rs"
CHROMIUM_PIN_JSON = ROOT / "conn/apps/gpui/scripts/chromium-pin.json"


def _extract_str_const(source: str, name: str) -> str:
    matches = re.findall(
        rf'(?m)^pub const {re.escape(name)}:\s*&str\s*=\s*"([^"]+)";',
        source,
    )
    if len(matches) != 1:
        raise AssertionError(
            f"expected exactly 1 `pub const {name}: &str` in {PROTO_SIGNING_RS}, found {len(matches)}"
        )
    return matches[0]


def _extract_u64_const(source: str, name: str) -> int:
    matches = re.findall(
        rf"(?m)^pub const {re.escape(name)}:\s*u64\s*=\s*([0-9][0-9_]*);",
        source,
    )
    if len(matches) != 1:
        raise AssertionError(
            f"expected exactly 1 `pub const {name}: u64` in {PROTO_SIGNING_RS}, found {len(matches)}"
        )
    return int(matches[0].replace("_", ""))


class ChromiumPinConsistencyTests(unittest.TestCase):
    def test_orbit_proto_cef_constants_match_checked_in_chromium_pin_json(self) -> None:
        source = PROTO_SIGNING_RS.read_text(encoding="utf-8")
        pin = json.loads(CHROMIUM_PIN_JSON.read_text(encoding="utf-8"))

        self.assertEqual(
            set(pin.keys()),
            {"cef_version", "platform", "upstream_sha256", "upstream_bytes"},
            "chromium-pin.json schema changed unexpectedly",
        )
        self.assertEqual(
            _extract_str_const(source, "CEF_VERSION"),
            pin["cef_version"],
            "CEF_VERSION must match conn/apps/gpui/scripts/chromium-pin.json",
        )
        self.assertEqual(
            _extract_str_const(source, "CEF_PLATFORM"),
            pin["platform"],
            "CEF_PLATFORM must match conn/apps/gpui/scripts/chromium-pin.json",
        )
        self.assertEqual(
            _extract_str_const(source, "CEF_UPSTREAM_SHA256"),
            pin["upstream_sha256"],
            "CEF_UPSTREAM_SHA256 must match conn/apps/gpui/scripts/chromium-pin.json",
        )
        self.assertEqual(
            _extract_u64_const(source, "CEF_UPSTREAM_BYTES"),
            pin["upstream_bytes"],
            "CEF_UPSTREAM_BYTES must match conn/apps/gpui/scripts/chromium-pin.json",
        )


if __name__ == "__main__":
    unittest.main()
