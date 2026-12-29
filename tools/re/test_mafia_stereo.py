"""Host tests for Mafia: The Old Country (`steam:1941540`) dxgi.dll stereo proxy (#500, #534)."""

from __future__ import annotations

from pathlib import Path
import re
import shutil
import subprocess
import tempfile
import unittest


ROOT = Path(__file__).resolve().parents[2]
MAFIA = ROOT / "games" / "mafia-the-old-country"


class MafiaStereoTests(unittest.TestCase):
    def test_build_win_mafia_dry_run(self) -> None:
        res = subprocess.run(
            ["bash", str(ROOT / "tools" / "build-win.sh"), "--mafia", "--dry-run"],
            cwd=ROOT,
            text=True,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            check=False,
        )
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertIn("mafia-the-old-country", res.stdout)
        self.assertIn("dxgi.dll", res.stdout)

    def test_dxgi_def_exports_match_forwarders(self) -> None:
        def_text = (MAFIA / "dxgi.def").read_text(encoding="utf-8")
        exports = [
            line.strip().split()[0]
            for line in def_text.splitlines()
            if line.strip() and not line.strip().startswith(("LIBRARY", "EXPORTS", ";"))
        ]
        self.assertEqual(
            exports,
            [
                "CreateDXGIFactory",
                "CreateDXGIFactory1",
                "CreateDXGIFactory2",
                "DXGIDeclareAdapterRemovalSupport",
                "DXGIGetDebugInterface1",
            ],
        )
        src_text = (MAFIA / "src" / "probe_dxgi.cpp").read_text(encoding="utf-8")
        for sym in exports:
            self.assertRegex(src_text, rf"\b{re.escape(sym)}\b")

    def test_cmake_links_no_dxgi_or_d3d12_import_libs(self) -> None:
        cmake_text = (MAFIA / "CMakeLists.txt").read_text(encoding="utf-8")
        link_block = cmake_text.split("target_link_libraries", 1)[1].split(")", 1)[0].split("PRIVATE", 1)[1].lower()
        self.assertNotIn("dxgi", link_block)
        self.assertNotIn("d3d12", link_block)

    def test_hardening_invariants_zero_rwx_and_present_test_guard(self) -> None:
        probe = (MAFIA / "src" / "probe_dxgi.cpp").read_text(encoding="utf-8")
        ui = (MAFIA / "src" / "ui_sbs.cpp").read_text(encoding="utf-8")
        self.assertNotIn("VirtualAlloc", probe)
        self.assertNotIn("0xAFD2828", probe)
        self.assertIn("FLAT3D_LIVE_CONTROL", probe)
        self.assertIn("FLAT3D_LIVE_DEPTH", probe)
        self.assertIn("_ReturnAddress()", probe)
        self.assertIn("InterlockedCompareExchange", probe)
        self.assertIn("DXGI_PRESENT_TEST", ui)
        self.assertIn("SWP_ASYNCWINDOWPOS", ui)
        self.assertIn("IsKnownArchStereoEnabledStub(g_dev_vtable_copy[1 + 1])", probe)
        self.assertIn("IsKnownArchStereoEnabledStub(g_dev_vtable_copy[1 + 2])", probe)
        self.assertNotIn("g_cmd_lock", ui)
        self.assertNotIn("g_backbuffer_rtvs", ui)

    def test_stereo_math_header_host_suite(self) -> None:
        compiler = shutil.which("clang++") or shutil.which("g++")
        if compiler is None:
            self.skipTest("no host C++20 compiler available")
        harness = r"""
#include "mafia/stereo_math.hpp"
#include <cassert>
#include <cmath>

int main() {
    using namespace mafia::math;
    // EyeSign
    assert(EyeSign(0, false) == -1);
    assert(EyeSign(1, false) == 1);
    assert(EyeSign(0, true) == 1);
    assert(EyeSign(1, true) == -1);
    assert(EyeSign(-1, false) == 0);
    assert(EyeSign(2, false) == 0);

    // Full-SBS swapchain gate (native 3840x1080 + Xwayland 32:9 scaled; rejects Half-SBS)
    assert(IsFullSbsSwapchain(3840, 1080));
    assert(IsFullSbsSwapchain(4800, 1350));
    assert(IsFullSbsSwapchain(5760, 1620));
    assert(IsFullSbsSwapchain(7680, 2160));
    assert(!IsFullSbsSwapchain(1920, 1080));
    assert(!IsFullSbsSwapchain(1920, 1200));
    assert(!IsFullSbsSwapchain(1280, 800));
    assert(!IsFullSbsSwapchain(3840, 2160));

    // SecondaryScreenPctForSwapchain
    assert(std::fabs(SecondaryScreenPctForSwapchain(3840, 1080) - 100.0f) < 1e-3f);
    assert(std::fabs(SecondaryScreenPctForSwapchain(5760, 1620) - 66.6667f) < 0.01f);
    assert(std::fabs(SecondaryScreenPctForSwapchain(1920, 1080) - 100.0f) < 1e-3f);

    // EffectiveIpdMm (depth=64 preserves 64mm, NOT 40.96mm)
    assert(std::fabs(EffectiveIpdMm(64.0f, 64, true, true) - 64.0f) < 1e-3f);
    assert(std::fabs(EffectiveIpdMm(64.0f, 100, true, true) - 100.0f) < 1e-3f);
    assert(std::fabs(EffectiveIpdMm(64.0f, 32, true, true) - 32.0f) < 1e-3f);
    assert(EffectiveIpdMm(64.0f, 0, true, true) == 0.0f);
    assert(EffectiveIpdMm(64.0f, 64, false, true) == 0.0f);
    assert(EffectiveIpdMm(64.0f, 64, true, false) == 0.0f);

    // EditProjection: stereo vs flat 2D preserves live FOV and clears m[8] in flat mode
    double m_stereo[16] = {};
    m_stereo[0] = 1.0;
    m_stereo[5] = 16.0 / 9.0;
    auto e1 = EditProjection(m_stereo, -1, 75.0, 0.032, 2.0, false);
    assert(e1.fov_applied);
    assert(e1.m00 > 1.2 && e1.m11 > 2.2);
    assert(e1.m20 < -0.01);

    double m_flat[16] = {};
    m_flat[0] = 1.0;
    m_flat[5] = 16.0 / 9.0;
    m_flat[8] = 0.05;
    auto e2 = EditProjection(m_flat, -1, 75.0, 0.032, 2.0, true);
    assert(e2.fov_applied);
    assert(std::fabs(e2.m00 - e1.m00) < 1e-9);
    assert(e2.m20 == 0.0);

    // ParseLiveControlText
    auto lc = ParseLiveControlText("# comment\nstereo-3d=0\nsbs=1\ndepth=80\n");
    assert(lc.has_file && !lc.stereo_3d && lc.sbs && lc.depth == 80);
    auto lc2 = ParseLiveControlText("stereo-3d=1\nsbs=0\ndepth=150\n");
    assert(lc2.stereo_3d && !lc2.sbs && lc2.depth == 100);

    // Deterministic S2 readiness gate
    assert(!IsEngineReadyForStereo(true, false, true, 1000, 15000, 60));
    assert(!IsEngineReadyForStereo(true, true, false, 1000, 15000, 60));
    assert(!IsEngineReadyForStereo(true, true, true, 100, 15000, 60));
    assert(!IsEngineReadyForStereo(true, true, true, 1000, 5000, 60));
    assert(!IsEngineReadyForStereo(true, true, true, 1000, 15000, 10));
    assert(IsEngineReadyForStereo(true, true, true, 600, 10000, 30));
    return 0;
}
"""
        with tempfile.TemporaryDirectory() as td:
            src = Path(td) / "test_math.cpp"
            exe = Path(td) / "test_math"
            src.write_text(harness, encoding="utf-8")
            comp = subprocess.run(
                [compiler, "-std=c++20", "-Wall", "-Wextra", "-Werror",
                 f"-I{MAFIA / 'include'}", str(src), "-o", str(exe)],
                text=True,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                check=False,
            )
            self.assertEqual(comp.returncode, 0, comp.stderr)
            run = subprocess.run([str(exe)], text=True, stdout=subprocess.PIPE, stderr=subprocess.PIPE, check=False)
            self.assertEqual(run.returncode, 0, run.stderr)


if __name__ == "__main__":
    unittest.main()
