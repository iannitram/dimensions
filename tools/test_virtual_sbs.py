#!/usr/bin/env python3
"""Hermetic unit tests for tools/virtual_sbs.py and tools/virtual-sbs.sh (#568)."""

from __future__ import annotations

import json
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

TOOLS_DIR = Path(__file__).resolve().parent
if str(TOOLS_DIR) not in sys.path:
    sys.path.insert(0, str(TOOLS_DIR))

import virtual_sbs as vs  # noqa: E402


SAMPLE_KSCREEN = """\
\x1b[01;32mOutput: \x1b[0;0m1 Virtual-3840x1080@1 c258279c-f870-4761-b26b-ee2c93299071
\tenabled
\tconnected
\tpriority 1
\tModes:  1:3840x1080@60.00*!
\tGeometry: 0,0 3840x1080
\tScale: 1
\x1b[01;32mOutput: \x1b[0;0m2 eDP-1 22dc4f73-0c3d-4d07-94fd-91508c1da7ff
\tenabled
\tconnected
\tpriority 2
\tGeometry: 3840,0 1280x800
\tScale: 1.5
"""


def decode_dtd0(edid: bytes) -> tuple[int, int, int]:
    d = edid[54:72]
    pclk_khz = int.from_bytes(d[0:2], "little") * 10
    width = d[2] | ((d[4] & 0xF0) << 4)
    h_blank = d[3] | ((d[4] & 0x0F) << 8)
    height = d[5] | ((d[7] & 0xF0) << 4)
    v_blank = d[6] | ((d[7] & 0x0F) << 8)
    denom = (width + h_blank) * (height + v_blank)
    hz = round((pclk_khz * 1000) / denom) if denom else 0
    return width, height, hz


class VirtualSbsTests(unittest.TestCase):
    def test_parse_mode_defaults_and_shorthand(self) -> None:
        self.assertEqual(vs.parse_mode("3840x1080"), vs.DisplayMode(3840, 1080, 60))
        self.assertEqual(vs.parse_mode("3840x1080@90"), vs.DisplayMode(3840, 1080, 90))
        self.assertEqual(vs.parse_mode("2560x1080@60", 120), vs.DisplayMode(2560, 1080, 120))
        with self.assertRaises(ValueError):
            vs.parse_mode("not-a-res")
        with self.assertRaises(ValueError):
            vs.parse_mode("3840x1080@999")
        with self.assertRaises(ValueError):
            vs.parse_mode("100x100")

    def test_edid_default_and_custom_mode_checksum_and_timing(self) -> None:
        base = bytes(vs.load_edid_hex(vs.DEFAULT_EDID_HEX))
        self.assertEqual(len(base), 128)

        edid_default = vs.build_edid_for_mode(base, vs.DisplayMode(3840, 1080, 60))
        self.assertEqual(len(edid_default), 128)
        self.assertEqual(sum(edid_default) % 256, 0)
        self.assertEqual(decode_dtd0(edid_default), (3840, 1080, 60))

        edid_custom = vs.build_edid_for_mode(base, vs.DisplayMode(2560, 1080, 90))
        self.assertEqual(len(edid_custom), 128)
        self.assertEqual(sum(edid_custom) % 256, 0)
        self.assertEqual(decode_dtd0(edid_custom), (2560, 1080, 90))
        # Preserve vendor/product identity bytes from the captured Xreal EDID.
        self.assertEqual(edid_custom[8:12], base[8:12])

    def test_stage_drm_dir_creates_valid_sysfs_tree(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            drm = vs.stage_drm_dir(Path(td) / "drm", vs.DisplayMode(3840, 1080, 60))
            conn = drm / "card0-DP-1"
            self.assertEqual((conn / "status").read_text(encoding="utf-8").strip(), "connected")
            self.assertEqual((conn / "modes").read_text(encoding="utf-8").splitlines(), ["3840x1080"])
            edid = (conn / "edid").read_bytes()
            self.assertEqual(len(edid), 128)
            self.assertEqual(sum(edid) % 256, 0)

    def test_gamescope_command_headless_and_windowed(self) -> None:
        mode = vs.DisplayMode(3840, 1080, 60)
        headless = vs.gamescope_command(mode, ["echo", "hi"], windowed=False)
        self.assertEqual(
            headless,
            [
                "gamescope",
                "--backend",
                "headless",
                "-w",
                "3840",
                "-h",
                "1080",
                "-W",
                "3840",
                "-H",
                "1080",
                "-r",
                "60",
                "--force-windows-fullscreen",
                "--",
                "echo",
                "hi",
            ],
        )
        windowed = vs.gamescope_command(mode, ["glxgears"], windowed=True)
        self.assertEqual(windowed[2], "wayland")
        self.assertEqual(windowed[-2:], ["--", "glxgears"])

    def test_parse_kscreen_outputs(self) -> None:
        outputs = vs.parse_kscreen_outputs(SAMPLE_KSCREEN)
        self.assertEqual(len(outputs), 2)
        self.assertEqual(outputs[0].name, "Virtual-3840x1080@1")
        self.assertEqual((outputs[0].x, outputs[0].y, outputs[0].width, outputs[0].height), (0, 0, 3840, 1080))
        self.assertEqual(outputs[0].priority, 1)
        self.assertEqual(outputs[0].scale, 1.0)
        self.assertEqual(outputs[1].name, "eDP-1")
        self.assertEqual((outputs[1].x, outputs[1].y, outputs[1].width, outputs[1].height), (3840, 0, 1280, 800))
        self.assertEqual(outputs[1].scale, 1.5)

    def test_format_env_exports_for_both_backends(self) -> None:
        kwin_env = vs.format_env_exports(
            {
                "backend": "kwin",
                "res": "3840x1080",
                "hz": 60,
                "drm_dir": "/tmp/drm",
                "output_name": "Virtual-3840x1080@1",
            }
        )
        self.assertIn("export FLAT3D_DRM_DIR=/tmp/drm", kwin_env)
        self.assertIn("export FLAT3D_VIRTUAL_OUTPUT=Virtual-3840x1080@1", kwin_env)

        gs_env = vs.format_env_exports(
            {
                "backend": "gamescope",
                "res": "3840x1080",
                "hz": 90,
                "drm_dir": "/tmp/drm",
            }
        )
        self.assertIn("export ENABLE_GAMESCOPE_WSI=0", gs_env)
        self.assertIn("FLAT3D_VIRTUAL_GAMESCOPE=", gs_env)
        self.assertIn("-r 90", gs_env)

    def test_gamescope_start_env_status_stop_lifecycle_hermetic(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            state = Path(td) / "state"
            with (
                mock.patch.object(vs.shutil, "which", return_value="/usr/bin/gamescope"),
                mock.patch.object(vs, "probe_glasses_status", return_value={"ok": True, "data": {"glasses": "3d", "message": "ok"}}),
                mock.patch.object(vs, "find_gamescope_pw_node", return_value=42),
            ):
                rc = vs.main(["start", "--backend", "gamescope", "--res", "3840x1080@60", "--state-dir", str(state), "--json"])
                self.assertEqual(rc, 0)
                session = json.loads((state / "session.json").read_text(encoding="utf-8"))
                self.assertEqual(session["backend"], "gamescope")
                self.assertTrue((state / "drm/card0-DP-1/edid").is_file())
                self.assertTrue((state / "env.sh").is_file())

                rc_status = vs.main(["status", "--state-dir", str(state), "--json"])
                self.assertEqual(rc_status, 0)

                rc_stop = vs.main(["stop", "--state-dir", str(state)])
                self.assertEqual(rc_stop, 0)
                self.assertFalse(state.exists())

    def test_wrapper_script_help_runs(self) -> None:
        wrapper = TOOLS_DIR / "virtual-sbs.sh"
        self.assertTrue(wrapper.is_file())
        self.assertTrue(os.access(wrapper, os.X_OK))
        proc = subprocess.run([str(wrapper), "--help"], capture_output=True, text=True, check=False)
        self.assertEqual(proc.returncode, 0)
        self.assertIn("virtual-sbs", proc.stdout)


if __name__ == "__main__":
    unittest.main()
