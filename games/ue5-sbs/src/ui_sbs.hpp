// SPDX-License-Identifier: GPL-3.0-only
// Flat to 3D — UE5 Full-SBS D3D11 + D3D12 backbuffer UI dual-viewport pass.

#pragma once

#include <cstdint>

namespace ue5sbs {

using LogFn = void (*)(const char* fmt, ...);

void InitUiSbs(LogFn log_fn, bool enabled, bool ui_16_9_shift = false);
void SetUiShiftMode(bool ui_16_9_shift);
void SetStereoActive(bool active);
void OnFactoryCreated(void* factory);
void GetSwapchainSize(std::uint32_t* out_width, std::uint32_t* out_height);
std::uint64_t GetRealPresentCount();
bool IsFullSbsSwapchainActive();

}  // namespace ue5sbs
