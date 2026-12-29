#!/usr/bin/env python3
"""Host checks for the unified UE 5.2-5.4 `-emulatestereo` LWC `dxgi.dll` proxy (`games/ue5-sbs`):
1. `dxgi.def` exports the five forwarded dxgi entry points defined in `src/proxy_dxgi.cpp`.
2. Every `GameProfile` in `include/ue5sbs/build_facts.hpp` has a corresponding Ruling-52 hook map
   under `docs/hooks/<id>.md` whose PE fields, RVAs, struct offsets, and masked `.text` patterns
   match 1:1.
3. Zero `0x14...` absolute image-base addresses appear anywhere in `games/ue5-sbs/{include,src}`.
4. `include/ue5sbs/stereo_math.hpp` compiles and passes 64-bit LWC double stereo math checks under
   the host C++20 compiler.
5. `tools/build-win.sh --ue5-sbs --dry-run` emits the expected CMake and install paths.
"""

from __future__ import annotations

import os
import pathlib
import re
import shutil
import subprocess
import tempfile
import unittest

ROOT = pathlib.Path(__file__).resolve().parents[2]
UE5_DIR = ROOT / "games" / "ue5-sbs"
BUILD_WIN_SH = ROOT / "tools" / "build-win.sh"
HOOKS_DIR = ROOT / "docs" / "hooks"

DXGI_EXPORTS = [
    "CreateDXGIFactory",
    "CreateDXGIFactory1",
    "CreateDXGIFactory2",
    "DXGIDeclareAdapterRemovalSupport",
    "DXGIGetDebugInterface1",
]

HARNESS = r"""
#include "ue5sbs/build_facts.hpp"
#include "ue5sbs/stereo_math.hpp"

#include <cmath>

using namespace ue5sbs::math;

namespace {
bool neard(double a, double b, double eps = 1e-9) { return std::fabs(a - b) <= eps; }

void FakeUe5Matrix(double* m, double fov_deg, double w, double h, double near_z) {
    for (int i = 0; i < 16; ++i) m[i] = 0.0;
    m[0] = 1.0 / std::tan(0.5 * fov_deg * kPi / 180.0);
    m[5] = m[0] * w / h;
    m[11] = 1.0;
    m[14] = near_z;
}

double NdcX(const double* m, double x, double z) { return (x * m[0] + z * m[8]) / z; }
}  // namespace

int main() {
    // UE5 0-based ViewIndex: -1 = mono (0), 0 = left (-1), 1 = right (+1).
    if (EyeSign(0, false) != -1 || EyeSign(1, false) != 1) return 1;
    if (EyeSign(-1, false) != 0 || EyeSign(2, false) != 0) return 2;
    if (EyeSign(0, true) != 1 || EyeSign(1, true) != -1) return 3;

    // Level camera facing +X: right is +Y. 64 mm at WorldToMeters 100 -> +-3.2 cm.
    {
        const Vec3 l = EyeOffset(Rotator{0.0, 0.0, 0.0}, -1, 64.0, 100.0);
        const Vec3 r = EyeOffset(Rotator{0.0, 0.0, 0.0}, 1, 64.0, 100.0);
        if (!neard(l.x, 0.0) || !neard(l.y, -3.2) || !neard(l.z, 0.0)) return 4;
        if (!neard(r.x, 0.0) || !neard(r.y, 3.2) || !neard(r.z, 0.0)) return 5;
    }
    // Arbitrary rotation preserves length ipd/2 and orthogonality to forward vector.
    {
        const Rotator rot{-17.0, 123.0, 31.0};
        const Vec3 o = EyeOffset(rot, -1, 64.0, 100.0);
        const double len = std::sqrt(o.x * o.x + o.y * o.y + o.z * o.z);
        if (!neard(len, 3.2)) return 6;
        const double p = rot.pitch * kPi / 180.0, y = rot.yaw * kPi / 180.0;
        const double fx = std::cos(p) * std::cos(y), fy = std::cos(p) * std::sin(y), fz = std::sin(p);
        if (!neard(o.x * fx + o.y * fy + o.z * fz, 0.0)) return 7;
    }

    // Projection override repairs UE 5.2 640x480 4:3 aspect to per-eye 16:9 + game FOV,
    // and places zero disparity at the convergence plane.
    {
        double l[16], r[16];
        FakeUe5Matrix(l, 90.0, 640.0, 480.0, 10.0);
        FakeUe5Matrix(r, 90.0, 640.0, 480.0, 10.0);
        const ProjectionEdit el = EditProjection(l, -1, 80.0, 85.0, 1920.0 / 1080.0, 64.0, 3.0);
        const ProjectionEdit er = EditProjection(r, 1, 80.0, 85.0, 1920.0 / 1080.0, 64.0, 3.0);
        if (!el.fov_applied || !er.fov_applied) return 8;
        const double m00 = 1.0 / std::tan(40.0 * kPi / 180.0);
        if (!neard(l[0], m00) || !neard(l[5], m00 * 1920.0 / 1080.0)) return 9;
        if (!(l[8] < 0.0 && r[8] > 0.0) || !neard(l[8], -r[8])) return 10;
        if (!neard(NdcX(l, 3.2, 300.0), 0.0) || !neard(NdcX(r, -3.2, 300.0), 0.0)) return 11;
        if (!(NdcX(l, 3.2, 2000.0) < NdcX(r, -3.2, 2000.0))) return 12;
        if (!(NdcX(l, 3.2, 100.0) > NdcX(r, -3.2, 100.0))) return 13;
    }
    // Telephoto zoom clamps |M[2][0]| <= kMaxFarShiftM20 (< 1.0 deg ceiling).
    {
        double l[16], r[16];
        FakeUe5Matrix(l, 90.0, 640.0, 480.0, 10.0);
        FakeUe5Matrix(r, 90.0, 640.0, 480.0, 10.0);
        EditProjection(l, -1, 45.0, 90.0, 1920.0 / 1080.0, 64.0, 3.0);
        EditProjection(r, 1, 45.0, 90.0, 1920.0 / 1080.0, 64.0, 3.0);
        if (!neard(l[8], -kMaxFarShiftM20) || !neard(r[8], kMaxFarShiftM20)) return 20;
    }

    // Vtable slot offsets in UE 5.2 - 5.4.
    if (ue5sbs::facts::kSlotIsStereoEnabled * 8 != 0x08) return 21;
    if (ue5sbs::facts::kSlotIsStereoEnabledOnNextFrame * 8 != 0x10) return 22;
    if (ue5sbs::facts::kSlotAdjustViewRect * 8 != 0x40) return 14;
    if (ue5sbs::facts::kSlotCalculateStereoViewOffset * 8 != 0x58) return 15;
    if (ue5sbs::facts::kSlotGetStereoProjectionMatrix * 8 != 0x60) return 16;
    if (ue5sbs::facts::kProfileCount < 2) return 17;

    if (!neard(DepthToIpdMm(0), 0.0) || !neard(DepthToIpdMm(64), 64.0) || !neard(DepthToIpdMm(100), 100.0)) return 18;
    if (!IsFullSbsSwapchain(3840, 1080) || IsFullSbsSwapchain(1920, 1080)) return 19;
    return 0;
}
"""


def _format_pattern_array(body: str) -> str:
    tokens = [tok.strip() for tok in body.replace("\n", " ").split(",") if tok.strip()]
    out = []
    for tok in tokens:
        if tok == "-1":
            out.append("??")
        else:
            out.append(f"{int(tok, 16):02X}")
    return " ".join(out)


class Ue5SbsTests(unittest.TestCase):
    def test_dxgi_def_exports_match_forwarders(self) -> None:
        def_text = (UE5_DIR / "dxgi.def").read_text(encoding="utf-8")
        self.assertIn("LIBRARY dxgi", def_text)
        names = re.findall(r"^\s+(\w+)\s*$", def_text, re.M)
        self.assertEqual(names, DXGI_EXPORTS)
        src = (UE5_DIR / "src" / "proxy_dxgi.cpp").read_text(encoding="utf-8")
        for name in DXGI_EXPORTS:
            self.assertRegex(src, rf"HRESULT WINAPI {name}\(", name)
            self.assertIn(f'RealDxgiExport("{name}")', src)
        self.assertIn("GetSystemDirectoryW", src)

    def test_profiles_and_patterns_match_hook_docs(self) -> None:
        facts = (UE5_DIR / "include" / "ue5sbs" / "build_facts.hpp").read_text(encoding="utf-8")
        arrays: dict[str, str] = {}
        for m in re.finditer(r"inline constexpr int (\w+)\[\]\s*=\s*\{([^}]*)\};", facts):
            arrays[m.group(1)] = _format_pattern_array(m.group(2))

        profile_re = re.compile(
            r'GameProfile\{\s*"([^"]+)",\s*L"([^"]+)",\s*'
            r"(0x[0-9a-fA-F]+),\s*(0x[0-9a-fA-F]+),\s*(0x[0-9a-fA-F]+),\s*"
            r"(0x[0-9a-fA-F]+),\s*(0x[0-9a-fA-F]+),\s*(0x[0-9a-fA-F]+),\s*"
            r"(0x[0-9a-fA-F]+),\s*(0x[0-9a-fA-F]+),\s*(0x[0-9a-fA-F]+),\s*"
            r"(0x[0-9a-fA-F]+),\s*(0x[0-9a-fA-F]+),\s*"
            r"(0x[0-9a-fA-F]+),\s*(0x[0-9a-fA-F]+),\s*"
            r"\d+,\s*\d+,\s*\d+,\s*\d+,\s*\d+,\s*"
            r"\{(\w+),[^}]+\},\s*\{(\w+),[^}]+\},\s*\{(\w+),[^}]+\},\s*\{(\w+),[^}]+\},\s*\{(\w+),[^}]+\}",
            re.S,
        )
        profiles = list(profile_re.finditer(facts))
        self.assertGreaterEqual(len(profiles), 2)

        for pm in profiles:
            (
                prof_id,
                exe_name,
                tds,
                soi,
                csum,
                geng_rva,
                ctor_rva,
                vtbl_rva,
                s8_rva,
                s11_rva,
                s12_rva,
                dev_off,
                ctrl_off,
                aspect_off,
                constrain_off,
                pat_g,
                pat_c,
                pat_8,
                pat_11,
                pat_12,
            ) = pm.groups()
            doc_path = HOOKS_DIR / f"{prof_id}.md"
            self.assertTrue(doc_path.is_file(), f"missing hook doc {doc_path}")
            doc_raw = doc_path.read_text(encoding="utf-8")
            doc_low = doc_raw.lower()
            self.assertIn(exe_name, doc_raw, prof_id)
            self.assertIn("IsStereoEnabled", doc_raw, prof_id)
            self.assertIn("IsStereoEnabledOnNextFrame", doc_raw, prof_id)
            for hex_val in (
                tds,
                soi,
                csum,
                geng_rva,
                ctor_rva,
                vtbl_rva,
                s8_rva,
                s11_rva,
                s12_rva,
                dev_off,
                ctrl_off,
                aspect_off,
                constrain_off,
            ):
                norm = f"`0x{int(hex_val, 16):x}`"
                norm_padded = f"`0x{int(hex_val, 16):08x}`"
                self.assertTrue(
                    norm in doc_low
                    or norm_padded in doc_low
                    or f"+ 0x{int(hex_val, 16):x}" in doc_low
                    or f"+0x{int(hex_val, 16):x}" in doc_low,
                    f"{prof_id}: missing {hex_val} ({norm}) in {doc_path.name}",
                )
            for pat_name in (pat_g, pat_c, pat_8, pat_11, pat_12):
                self.assertIn(pat_name, arrays, prof_id)
                self.assertIn(arrays[pat_name], doc_raw, f"{prof_id}: pattern {pat_name} mismatch")

    def test_no_absolute_image_addresses(self) -> None:
        for path in [
            *(UE5_DIR / "include").rglob("*.hpp"),
            *(UE5_DIR / "src").rglob("*.cpp"),
            *(UE5_DIR / "src").rglob("*.hpp"),
        ]:
            text = path.read_text(encoding="utf-8")
            self.assertIsNone(re.search(r"0x14[0-9a-fA-F]{7,8}\b", text), f"{path}: absolute address")

    def test_stereo_math_host_cxx20(self) -> None:
        cxx = shutil.which("clang++") or shutil.which("g++")
        if not cxx:
            self.skipTest("no host C++20 compiler (clang++/g++) found")
        with tempfile.TemporaryDirectory() as td:
            tdir = pathlib.Path(td)
            cpp = tdir / "ue5_sbs_math.cpp"
            exe = tdir / "ue5_sbs_math"
            cpp.write_text(HARNESS, encoding="utf-8")
            comp = subprocess.run(
                [
                    cxx,
                    "-std=c++20",
                    "-Wall",
                    "-Wextra",
                    "-Werror",
                    f"-I{UE5_DIR / 'include'}",
                    str(cpp),
                    "-o",
                    str(exe),
                ],
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(comp.returncode, 0, comp.stderr + comp.stdout)
            run = subprocess.run([str(exe)], capture_output=True, text=True, check=False)
            self.assertEqual(run.returncode, 0, f"stereo math check #{run.returncode} failed")

    def test_build_win_ue5_sbs_dry_run(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = pathlib.Path(td)
            env = {
                **os.environ,
                "FLAT3D_XWIN_DIR": str(root / "absent-xwin"),
                "CARGO_TARGET_DIR": str(root / "target-win"),
                "XDG_DATA_HOME": str(root / "xdg-data"),
            }
            res = subprocess.run(
                ["bash", str(BUILD_WIN_SH), "--ue5-sbs", "--install", "--dry-run"],
                cwd=ROOT,
                capture_output=True,
                text=True,
                env=env,
                check=False,
            )
            self.assertEqual(res.returncode, 0, res.stderr + res.stdout)
            self.assertIn("cmake/clang-cl-xwin.cmake", res.stdout)
            self.assertIn("games/ue5-sbs", res.stdout)
            self.assertIn(f"{root / 'target-win'}/ue5-sbs-cmake", res.stdout)
            self.assertIn("dist/games/ue5-sbs/dxgi.dll", res.stdout)
            self.assertIn(f"{root / 'xdg-data'}/flat3d/bin/ue5-sbs/dxgi.dll", res.stdout)


if __name__ == "__main__":
    unittest.main()
