// SPDX-License-Identifier: GPL-3.0-only
// Flat to 3D — Shared runtime declarations for the UE5 `-emulatestereo` `dxgi.dll` proxy.

#pragma once

#include "ue5sbs/build_facts.hpp"

namespace ue5sbs {

struct Config {
    float ipd_mm = 64.0f;
    float convergence_m = 3.0f;
    float fallback_fov_deg = 85.0f;
    bool enabled = true;
    bool fov_from_game = true;
    bool swap_eyes = false;
    bool hud_sbs = true;
    bool hud_16_9_shift = false;
};

void Log(const char* fmt, ...);
Config LoadConfig();

// Finds the matching `facts::GameProfile` for `exe_basename`, or nullptr for non-target processes.
const facts::GameProfile* MatchProfileForExe(const wchar_t* exe_basename);

// Scans `.text` for the profile's 5 Ruling-52 unique patterns and resolves GEngine + vtable RVAs.
bool ResolvePatternsForProfile(const facts::GameProfile* profile);

// Attempts data-only vtable takeover on `GEngine->StereoRenderingDevice` once UE5 initializes it.
void TryPatchStereoDevice();

// True when M41 live control currently requests Full-SBS output (`sbs == 1`).
bool IsLiveSbsWanted();

// Worker loop polling M41 `FLAT3D_LIVE_CONTROL`, `F8`/`F9` hotkeys, and stereo device readiness.
void RunStereoWorker(const Config& config);

}  // namespace ue5sbs
