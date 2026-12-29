#!/usr/bin/env python3
"""Host checks for the unified UE 4.26 / 4.27 `-emulatestereo` `dxgi.dll` proxy (`games/ue4-sbs`):
1. `dxgi.def` exports the five forwarded dxgi entry points defined in `src/proxy_dxgi.cpp`.
2. Every `GameProfile` in `include/ue4sbs/build_facts.hpp` has a corresponding Ruling-52 hook map
   under `docs/hooks/<id>.md` whose PE fields, RVAs, struct offsets, and masked `.text` patterns
   match 1:1.
3. Zero `0x14...` absolute image-base addresses appear anywhere in `games/ue4-sbs/{include,src}`.
4. `include/ue4sbs/stereo_math.hpp` compiles and passes 32-bit float stereo math checks under the
   host C++20 compiler.
5. `tools/build-win.sh --ue4-sbs --dry-run` emits the expected CMake and install paths.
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
UE4_DIR = ROOT / "games" / "ue4-sbs"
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
#include "ue4sbs/build_facts.hpp"
#include "ue4sbs/stereo_math.hpp"

#include <cmath>

using namespace ue4sbs::math;

namespace {
bool nearf(float a, float b, float eps = 1e-4f) { return std::fabs(a - b) <= eps; }

void FakeUe4Matrix(float* m, float fov_deg, float w, float h, float near_z) {
    for (int i = 0; i < 16; ++i) m[i] = 0.0f;
    m[0] = 1.0f / std::tan(0.5f * fov_deg * kPi / 180.0f);
    m[5] = m[0] * w / h;
    m[11] = 1.0f;
    m[14] = near_z;
}

float NdcX(const float* m, float x, float z) { return (x * m[0] + z * m[8]) / z; }
}  // namespace

int main() {
    // UE4 EStereoscopicPass: 0 = eSSP_FULL, 1 = eSSP_LEFT_EYE (-1), 2 = eSSP_RIGHT_EYE (+1).
    if (EyeSign(1, false) != -1 || EyeSign(2, false) != 1) return 1;
    if (EyeSign(0, false) != 0 || EyeSign(-1, false) != 0 || EyeSign(3, false) != 0) return 2;
    if (EyeSign(1, true) != 1 || EyeSign(2, true) != -1) return 3;

    // Level camera facing +X: right is +Y. 64 mm at WorldToMeters 100 -> +-3.2 cm.
    {
        const Vec3 l = EyeOffset(Rotator{0.0f, 0.0f, 0.0f}, -1, 64.0f, 100.0f);
        const Vec3 r = EyeOffset(Rotator{0.0f, 0.0f, 0.0f}, 1, 64.0f, 100.0f);
        if (!nearf(l.x, 0.0f) || !nearf(l.y, -3.2f) || !nearf(l.z, 0.0f)) return 4;
        if (!nearf(r.x, 0.0f) || !nearf(r.y, 3.2f) || !nearf(r.z, 0.0f)) return 5;
    }
    // Arbitrary rotation preserves length ipd/2 and orthogonality to forward vector.
    {
        const Rotator rot{-17.0f, 123.0f, 31.0f};
        const Vec3 o = EyeOffset(rot, -1, 64.0f, 100.0f);
        const float len = std::sqrt(o.x * o.x + o.y * o.y + o.z * o.z);
        if (!nearf(len, 3.2f)) return 6;
        const float p = rot.pitch * kPi / 180.0f, y = rot.yaw * kPi / 180.0f;
        const float fx = std::cos(p) * std::cos(y), fy = std::cos(p) * std::sin(y), fz = std::sin(p);
        if (!nearf(o.x * fx + o.y * fy + o.z * fz, 0.0f)) return 7;
    }

    // Projection override repairs stock 640x480 4:3 aspect + 100 deg FOV to per-eye 16:9 + game FOV,
    // and places zero disparity at the convergence plane.
    {
        float l[16], r[16];
        FakeUe4Matrix(l, 100.0f, 640.0f, 480.0f, 10.0f);
        FakeUe4Matrix(r, 100.0f, 640.0f, 480.0f, 10.0f);
        const ProjectionEdit el = EditProjection(l, -1, 80.0f, 85.0f, 1920.0f / 1080.0f, 64.0f, 3.0f);
        const ProjectionEdit er = EditProjection(r, 1, 80.0f, 85.0f, 1920.0f / 1080.0f, 64.0f, 3.0f);
        if (!el.fov_applied || !er.fov_applied) return 8;
        const float m00 = 1.0f / std::tan(40.0f * kPi / 180.0f);
        if (!nearf(l[0], m00) || !nearf(l[5], m00 * 1920.0f / 1080.0f)) return 9;
        if (!(l[8] < 0.0f && r[8] > 0.0f) || !nearf(l[8], -r[8])) return 10;
        // Zero screen disparity at Z = 300 cm (3.0 m) for eyes at +-3.2 cm.
        if (!nearf(NdcX(l, 3.2f, 300.0f), 0.0f) || !nearf(NdcX(r, -3.2f, 300.0f), 0.0f)) return 11;
        // Farther than convergence -> uncrossed; nearer -> crossed.
        if (!(NdcX(l, 3.2f, 2000.0f) < NdcX(r, -3.2f, 2000.0f))) return 12;
        if (!(NdcX(l, 3.2f, 100.0f) > NdcX(r, -3.2f, 100.0f))) return 13;
    }
    // Telephoto / CineCamera zoom (e.g. 50.83 deg) clamps |M[2][0]| <= kMaxFarShiftM20 (< 1.0 deg ceiling).
    {
        float l[16], r[16];
        FakeUe4Matrix(l, 100.0f, 640.0f, 480.0f, 10.0f);
        FakeUe4Matrix(r, 100.0f, 640.0f, 480.0f, 10.0f);
        EditProjection(l, -1, 50.83f, 90.0f, 1920.0f / 1080.0f, 64.0f, 3.5f);
        EditProjection(r, 1, 50.83f, 90.0f, 1920.0f / 1080.0f, 64.0f, 3.5f);
        if (!nearf(l[8], -kMaxFarShiftM20, 1e-6f) || !nearf(r[8], kMaxFarShiftM20, 1e-6f)) return 20;
    }

    // Vtable slot offsets in UE 4.26 / 4.27.
    if (ue4sbs::facts::kSlotIsStereoEnabled * 8 != 0x08) return 21;
    if (ue4sbs::facts::kSlotIsStereoEnabledOnNextFrame * 8 != 0x10) return 22;
    if (ue4sbs::facts::kSlotAdjustViewRect * 8 != 0x80) return 14;
    if (ue4sbs::facts::kSlotCalculateStereoViewOffset * 8 != 0x98) return 15;
    if (ue4sbs::facts::kSlotGetStereoProjectionMatrix * 8 != 0xA0) return 16;
    if (ue4sbs::facts::kProfileCount < 3) return 17;

    // M41 live depth mapping and Full-SBS predicate.
    if (!nearf(DepthToIpdMm(0), 0.0f) || !nearf(DepthToIpdMm(64), 64.0f) || !nearf(DepthToIpdMm(100), 100.0f)) return 18;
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


class Ue4SbsTests(unittest.TestCase):
    def test_dxgi_def_exports_match_forwarders(self) -> None:
        def_text = (UE4_DIR / "dxgi.def").read_text(encoding="utf-8")
        self.assertIn("LIBRARY dxgi", def_text)
        names = re.findall(r"^\s+(\w+)\s*$", def_text, re.M)
        self.assertEqual(names, DXGI_EXPORTS)
        src = (UE4_DIR / "src" / "proxy_dxgi.cpp").read_text(encoding="utf-8")
        for name in DXGI_EXPORTS:
            self.assertRegex(src, rf"HRESULT WINAPI {name}\(", name)
            self.assertIn(f'RealDxgiExport("{name}")', src)
        self.assertIn("GetSystemDirectoryW", src)

    def test_profiles_and_patterns_match_hook_docs(self) -> None:
        facts = (UE4_DIR / "include" / "ue4sbs" / "build_facts.hpp").read_text(encoding="utf-8")
        arrays: dict[str, str] = {}
        for m in re.finditer(r"inline constexpr int (\w+)\[\]\s*=\s*\{([^}]*)\};", facts):
            arrays[m.group(1)] = _format_pattern_array(m.group(2))

        profile_re = re.compile(
            r'GameProfile\{\s*"([^"]+)",\s*L"([^"]+)",\s*'
            r"(0x[0-9a-fA-F]+),\s*(0x[0-9a-fA-F]+),\s*(0x[0-9a-fA-F]+),\s*"
            r"(0x[0-9a-fA-F]+),\s*(0x[0-9a-fA-F]+),\s*(0x[0-9a-fA-F]+),\s*"
            r"(0x[0-9a-fA-F]+),\s*(0x[0-9a-fA-F]+),\s*(0x[0-9a-fA-F]+),\s*"
            r"(0x[0-9a-fA-F]+),\s*(0x[0-9a-fA-F]+),\s*"
            r"\d+,\s*\d+,\s*\d+,\s*\d+,\s*\d+,\s*"
            r"\{(\w+),[^}]+\},\s*\{(\w+),[^}]+\},\s*\{(\w+),[^}]+\},\s*\{(\w+),[^}]+\},\s*\{(\w+),[^}]+\}",
            re.S,
        )
        profiles = list(profile_re.finditer(facts))
        self.assertGreaterEqual(len(profiles), 3)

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
                s16_rva,
                s19_rva,
                s20_rva,
                dev_off,
                ctrl_off,
                pat_g,
                pat_c,
                pat_16,
                pat_19,
                pat_20,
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
                s16_rva,
                s19_rva,
                s20_rva,
                dev_off,
                ctrl_off,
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
            for pat_name in (pat_g, pat_c, pat_16, pat_19, pat_20):
                self.assertIn(pat_name, arrays, prof_id)
                self.assertIn(arrays[pat_name], doc_raw, f"{prof_id}: pattern {pat_name} mismatch")

    def test_no_absolute_image_addresses(self) -> None:
        for path in [*(UE4_DIR / "include").rglob("*.hpp"), *(UE4_DIR / "src").rglob("*.cpp"), *(UE4_DIR / "src").rglob("*.hpp")]:
            text = path.read_text(encoding="utf-8")
            self.assertIsNone(re.search(r"0x14[0-9a-fA-F]{7,8}\b", text), f"{path}: absolute address")

    def test_stereo_math_host_cxx20(self) -> None:
        cxx = shutil.which("clang++") or shutil.which("g++")
        if not cxx:
            self.skipTest("no host C++20 compiler (clang++/g++) found")
        with tempfile.TemporaryDirectory() as td:
            tdir = pathlib.Path(td)
            cpp = tdir / "ue4_sbs_math.cpp"
            exe = tdir / "ue4_sbs_math"
            cpp.write_text(HARNESS, encoding="utf-8")
            comp = subprocess.run(
                [
                    cxx,
                    "-std=c++20",
                    "-Wall",
                    "-Wextra",
                    "-Werror",
                    f"-I{UE4_DIR / 'include'}",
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

    def test_build_win_ue4_sbs_dry_run(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = pathlib.Path(td)
            env = {
                **os.environ,
                "FLAT3D_XWIN_DIR": str(root / "absent-xwin"),
                "CARGO_TARGET_DIR": str(root / "target-win"),
                "XDG_DATA_HOME": str(root / "xdg-data"),
            }
            res = subprocess.run(
                ["bash", str(BUILD_WIN_SH), "--ue4-sbs", "--install", "--dry-run"],
                cwd=ROOT,
                capture_output=True,
                text=True,
                env=env,
                check=False,
            )
            self.assertEqual(res.returncode, 0, res.stderr + res.stdout)
            self.assertIn("cmake/clang-cl-xwin.cmake", res.stdout)
            self.assertIn("games/ue4-sbs", res.stdout)
            self.assertIn(f"{root / 'target-win'}/ue4-sbs-cmake", res.stdout)
            self.assertIn("dist/games/ue4-sbs/dxgi.dll", res.stdout)
            self.assertIn(f"{root / 'xdg-data'}/flat3d/bin/ue4-sbs/dxgi.dll", res.stdout)


if __name__ == "__main__":
    unittest.main()
