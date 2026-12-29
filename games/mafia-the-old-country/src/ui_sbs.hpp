// SPDX-License-Identifier: GPL-3.0-only
// Flat to 3D — Mafia: The Old Country (`steam:1941540`) D3D12 backbuffer UI dual-viewport pass (#500, #534).
#pragma once

#include <cstdint>

namespace mafia {

using LogFn = void (*)(const char* fmt, ...);

void InitUiSbs(LogFn log_fn, bool enabled, bool ui_16_9_shift);
void SetStereoActive(bool active);
void SetUiShiftMode(bool ui_16_9_shift);
void OnFactoryCreated(void* factory);

// Lock-free telemetry/state readers used by probe_dxgi.cpp readiness & Full-SBS swapchain gate.
void GetSwapchainSize(std::uint32_t* out_width, std::uint32_t* out_height);
std::uint64_t GetRealPresentCount();
bool IsFullSbsSwapchainActive();
bool IsLiveSbsWanted();

}  // namespace mafia
