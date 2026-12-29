// SPDX-License-Identifier: GPL-3.0-only
// Flat to 3D — Ruling-52 verified `.text` patterns and build facts for UE 4.26/4.27 `-emulatestereo`
// titles (`Sifu`, `Octopath Traveler II`, `System Shock`).
// All offsets are RVAs from the module base; zero absolute image-base literals appear anywhere.

#pragma once

#include <cstddef>
#include <cstdint>

namespace ue4sbs::facts {

// IStereoRendering vtable slots in UE 4.26 / 4.27 (28-slot FFakeStereoRendering vtable).
inline constexpr std::size_t kSlotIsStereoEnabled = 1;               // byte offset 0x08
inline constexpr std::size_t kSlotIsStereoEnabledOnNextFrame = 2;    // byte offset 0x10
inline constexpr std::size_t kSlotAdjustViewRect = 16;               // byte offset 0x80
inline constexpr std::size_t kSlotCalculateStereoViewOffset = 19;   // byte offset 0x98
inline constexpr std::size_t kSlotGetStereoProjectionMatrix = 20;   // byte offset 0xA0
inline constexpr std::size_t kMinVtableSlots = 24;
inline constexpr std::size_t kMaxVtableSlots = 64;

// FFakeStereoRendering object fields (size 0x18):
// +0x00 vptr, +0x08 float FOV (100.0f), +0x0C int32 Width (640), +0x10 int32 Height (480), +0x14 int32 NumViews (2).
inline constexpr std::size_t kFakeDeviceFovOffset = 0x08;
inline constexpr std::size_t kFakeDeviceWidthOffset = 0x0C;
inline constexpr std::size_t kFakeDeviceHeightOffset = 0x10;

// FReferenceControllerBase: {vtable, int32 SharedReferenceCount (+0x08), int32 WeakReferenceCount (+0x0C)}.
inline constexpr std::size_t kControllerSharedCountOffset = 0x08;
inline constexpr std::size_t kControllerWeakCountOffset = 0x0C;

// FMinimalViewInfo layout (UE 4.26 / 4.27 32-bit float):
// +0x00 FVector Location (12 bytes), +0x0C FRotator Rotation (12 bytes), +0x18 float FOV (4 bytes).
// Even when ULocalPlayer::GetProjectionData copies Location into OutProjectionData->ViewOrigin,
// `view_rotation` points to `FMinimalViewInfo::Rotation` (`+0x0C`), so `view_rotation - 0x0C`
// matches `view_location[0..2]` at entry and `view_rotation + 0x0C` holds `float FOV`.
inline constexpr std::size_t kViewInfoLocBeforeRotBytes = 0x0C;
inline constexpr std::size_t kViewInfoFovAfterRotBytes = 0x0C;
inline constexpr std::size_t kViewInfoAspectAfterRotBytes = 0x20;      // ViewInfo + 0x2C (float AspectRatio)
inline constexpr std::size_t kViewInfoConstrainAfterRotBytes = 0x24;   // ViewInfo + 0x30 (bit 0: bConstrainAspectRatio)

struct MaskedPattern {
    const int* bytes;
    std::size_t len;
};

struct GameProfile {
    const char* id;
    const wchar_t* exe_name;
    std::uint32_t time_date_stamp;
    std::uint32_t size_of_image;
    std::uint32_t checksum;

    // Audited build RVAs (used strictly for diagnostic logging and host hook-doc cross-checks).
    std::uint32_t expected_gengine_rva;
    std::uint32_t expected_ctor_pat_rva;
    std::uint32_t expected_vtable_rva;
    std::uint32_t expected_slot16_rva;
    std::uint32_t expected_slot19_rva;
    std::uint32_t expected_slot20_rva;

    // UEngine::StereoRenderingDevice TSharedPtr<IStereoRendering>: {Object*, FReferenceControllerBase*}.
    std::size_t stereo_device_offset;
    std::size_t stereo_controller_offset;

    // RIP-relative operand layout inside `pat_gengine` and `pat_fake_ctor`.
    std::size_t gengine_rip_off;
    std::size_t gengine_insn_len;
    std::size_t ctor_vtable_lea_off;
    std::size_t ctor_vtable_rip_off;
    std::size_t ctor_vtable_insn_len;

    MaskedPattern pat_gengine;
    MaskedPattern pat_fake_ctor;
    MaskedPattern pat_slot16_rect;
    MaskedPattern pat_slot19_offset;
    MaskedPattern pat_slot20_proj;
};

// ---- 1. Sifu (`steam:2138710`, UE 4.26, `docs/hooks/2138710-sifu.md`) -----------------------

inline constexpr int kSifuPatGEngine[] = {
    0x48, 0x8B, 0x05, -1,   -1,   -1,   -1,   0x48, 0x8B, 0x88, 0x10, 0x0B, 0x00, 0x00, 0x48,
    0x85, 0xC9, 0x74, 0x07, 0x48, 0x8B, 0x01, 0x48, 0xFF, 0x60, 0x78, 0x33, 0xC0, 0xC3,
};
inline constexpr int kSifuPatFakeCtor[] = {
    0x48, 0x8D, 0x05, -1,   -1,   -1,   -1,   0x48, 0x89, 0x01, 0x33, 0xDB,
    0x65, 0x48, 0x8B, 0x04, 0x25, 0x58, 0x00, 0x00, 0x00, 0x48, 0x8B, 0xF9,
    0xC7, 0x41, 0x08, 0x00, 0x00, 0xC8, 0x42, 0xC7, 0x41, 0x0C, 0x80, 0x02,
    0x00, 0x00,
};
inline constexpr int kSifuPatSlot16[] = {
    0x48, 0x89, 0x5C, 0x24, 0x08, 0x57, 0x48, 0x83, 0xEC, 0x20, 0x48, 0x8B, 0x5C,
    0x24, 0x50, 0x44, 0x8B, 0xCA, 0x33, 0xD2, 0x49, 0x8B, 0xF8, 0x8B, 0x03, 0xF7,
    0x71, 0x14, 0x41, 0x8B, 0xD1, 0x89, 0x03, 0x48, 0x8B, 0x01, 0xFF, 0x50, 0x30,
};
inline constexpr int kSifuPatSlot19[] = {
    0x48, 0x83, 0xEC, 0x78, 0x85, 0xD2, 0x0F, 0x84, -1,   -1,   -1,   -1,   0x0F, 0x29,
    0x74, 0x24, 0x60, 0x0F, 0x29, 0x7C, 0x24, 0x50, 0x44, 0x0F, 0x29, 0x44, 0x24, 0x40,
    0x44, 0x0F, 0x29, 0x4C, 0x24, 0x30, 0x83, 0xFA, 0x01, 0x75, 0x0B,
};
inline constexpr int kSifuPatSlot20[] = {
    0x48, 0x89, 0x5C, 0x24, 0x08, 0x57, 0x48, 0x83, 0xEC, 0x30, 0xF3, 0x0F, 0x10, 0x41, 0x08,
    0x48, 0x8B, 0xFA, 0xF3, 0x0F, 0x59, 0x05, -1,   -1,   -1,   -1,   0x48, 0x8B, 0xD9, 0x0F,
    0x29, 0x74, 0x24, 0x20, 0xF3, 0x0F, 0x10, 0x35, -1,   -1,   -1,   -1,
};

// ---- 2. Octopath Traveler II (`steam:1971650`, UE 4.27, `docs/hooks/1971650-octopath-traveler-2.md`)

inline constexpr int kOctoPatGEngine[] = {
    0x48, 0x8B, 0x05, -1,   -1,   -1,   -1,   0x48, 0x8B, 0x88, 0xF8, 0x0A, 0x00, 0x00, 0x48,
    0x85, 0xC9, 0x74, 0x07, 0x48, 0x8B, 0x01, 0x48, 0xFF, 0x60, 0x78, 0x33, 0xC0, 0xC3,
};
inline constexpr int kOctoPatFakeCtor[] = {
    0x48, 0x8D, 0x05, -1,   -1,   -1,   -1,   0x48, 0x89, 0x01, 0x33, 0xDB,
    0x65, 0x48, 0x8B, 0x04, 0x25, 0x58, 0x00, 0x00, 0x00, 0x48, 0x8B, 0xF9,
    0xC7, 0x41, 0x08, 0x00, 0x00, 0xC8, 0x42, 0xC7, 0x41, 0x0C, 0x80, 0x02,
    0x00, 0x00,
};
inline constexpr int kOctoPatSlot16[] = {
    0x48, 0x89, 0x5C, 0x24, 0x08, 0x57, 0x48, 0x83, 0xEC, 0x20, 0x48, 0x8B, 0x5C,
    0x24, 0x50, 0x44, 0x8B, 0xCA, 0x33, 0xD2, 0x49, 0x8B, 0xF8, 0x8B, 0x03, 0xF7,
    0x71, 0x14, 0x41, 0x8B, 0xD1, 0x89, 0x03, 0x48, 0x8B, 0x01, 0xFF, 0x50, 0x30,
};
inline constexpr int kOctoPatSlot19[] = {
    0x48, 0x83, 0xEC, 0x78, 0x85, 0xD2, 0x0F, 0x84, -1,   -1,   -1,   -1,   0x0F, 0x29,
    0x74, 0x24, 0x60, 0x0F, 0x29, 0x7C, 0x24, 0x50, 0x44, 0x0F, 0x29, 0x44, 0x24, 0x40,
    0x44, 0x0F, 0x29, 0x4C, 0x24, 0x30, 0x83, 0xFA, 0x01, 0x75, 0x0B,
};
inline constexpr int kOctoPatSlot20[] = {
    0x48, 0x89, 0x5C, 0x24, 0x08, 0x57, 0x48, 0x83, 0xEC, 0x30, 0xF3, 0x0F, 0x10, 0x41, 0x08,
    0x48, 0x8B, 0xFA, 0xF3, 0x0F, 0x59, 0x05, -1,   -1,   -1,   -1,   0x48, 0x8B, 0xD9, 0x0F,
    0x29, 0x74, 0x24, 0x20, 0xF3, 0x0F, 0x10, 0x35, -1,   -1,   -1,   -1,
};

// ---- 3. System Shock (`steam:482400`, UE 4.27, `docs/hooks/482400-system-shock.md`) ----------

inline constexpr int kSyssPatGEngine[] = {
    0x48, 0x8B, 0x05, -1,   -1,   -1,   -1,   0x48, 0x8B, 0x88, 0xF8, 0x0A, 0x00, 0x00, 0x48,
    0x85, 0xC9, 0x74, 0x07, 0x48, 0x8B, 0x01, 0x48, 0xFF, 0x60, 0x78, 0x33, 0xC0, 0xC3,
};
inline constexpr int kSyssPatFakeCtor[] = {
    0xC7, 0x41, 0x08, 0x00, 0x00, 0xC8, 0x42, 0x48, 0x8D, 0x05, -1, -1, -1, -1, 0x48, 0x89, 0x01,
};
inline constexpr int kSyssPatSlot16[] = {
    0x48, 0x89, 0x5C, 0x24, 0x08, 0x57, 0x48, 0x83, 0xEC, 0x20, 0x4C, 0x8B, 0x4C, 0x24,
    0x50, 0x44, 0x8B, 0xD2, 0x33, 0xD2, 0x49, 0x8B, 0xF8, 0x41, 0x8B, 0x01, 0xF7, 0x71,
    0x14,
};
inline constexpr int kSyssPatSlot19[] = {
    0x48, 0x83, 0xEC, 0x68, 0x85, 0xD2, 0x0F, 0x84, -1,   -1,   -1,   -1,   0x0F, 0x29,
    0x74, 0x24, 0x50, 0x0F, 0x29, 0x7C, 0x24, 0x40, 0x44, 0x0F, 0x29, 0x44, 0x24, 0x30,
    0x83, 0xFA, 0x01, 0x75, 0x0B,
};
inline constexpr int kSyssPatSlot20[] = {
    0x48, 0x89, 0x5C, 0x24, 0x08, 0x57, 0x48, 0x83, 0xEC, 0x30, 0xF3, 0x0F, 0x10, 0x41, 0x08,
    0x48, 0x8B, 0xFA, 0xF3, 0x0F, 0x59, 0x05, -1,   -1,   -1,   -1,   0x48, 0x8B, 0xD9, 0x0F,
    0x29, 0x74, 0x24, 0x20, 0xF3, 0x0F, 0x10, 0x35, -1,   -1,   -1,   -1,
};

// ---- 4. Little Nightmares Enhanced Edition (`steam:2149010`, UE 4.27 custom `+0xb08`) ---------

inline constexpr int kLnPatGEngine[] = {
    0x48, 0x8B, 0x05, -1,   -1,   -1,   -1,   0x48, 0x8B, 0x88, 0x08, 0x0B, 0x00, 0x00, 0x48,
    0x85, 0xC9, 0x74, 0x07, 0x48, 0x8B, 0x01, 0x48, 0xFF, 0x60, 0x78, 0x33, 0xC0, 0xC3,
};
inline constexpr int kLnPatFakeCtor[] = {
    0xC7, 0x41, 0x08, 0x00, 0x00, 0xC8, 0x42, 0x48, 0x8D, 0x05, -1,   -1,   -1,
    -1,   0x48, 0x89, 0x01, 0x48, 0x8B, 0xF9, 0x65, 0x48, 0x8B, 0x04, 0x25, 0x58,
    0x00, 0x00, 0x00, 0x33, 0xDB, 0xC7, 0x41, 0x0C, 0x80, 0x02, 0x00, 0x00,
};

inline constexpr GameProfile kProfiles[] = {
    GameProfile{
        "2138710-sifu",
        L"Sifu-Win64-Shipping.exe",
        0x68409ab0,
        0x6295000,
        0x05fdd6ab,
        0x5c98fa8,
        0x3723010,
        0x4e5d8a8,
        0x37254b0,
        0x3726bf0,
        0x37313f0,
        0xB10,
        0xB18,
        3,
        7,
        0,
        3,
        7,
        {kSifuPatGEngine, sizeof(kSifuPatGEngine) / sizeof(int)},
        {kSifuPatFakeCtor, sizeof(kSifuPatFakeCtor) / sizeof(int)},
        {kSifuPatSlot16, sizeof(kSifuPatSlot16) / sizeof(int)},
        {kSifuPatSlot19, sizeof(kSifuPatSlot19) / sizeof(int)},
        {kSifuPatSlot20, sizeof(kSifuPatSlot20) / sizeof(int)},
    },
    GameProfile{
        "1971650-octopath-traveler-2",
        L"Octopath_Traveler2-Win64-Shipping.exe",
        0x65c1bc60,
        0x5a1f000,
        0x05453ccc,
        0x51cbd78,
        0x2f9ca10,
        0x448ba98,
        0x2f9f540,
        0x2fa0c80,
        0x2fabda0,
        0xAF8,
        0xB00,
        3,
        7,
        0,
        3,
        7,
        {kOctoPatGEngine, sizeof(kOctoPatGEngine) / sizeof(int)},
        {kOctoPatFakeCtor, sizeof(kOctoPatFakeCtor) / sizeof(int)},
        {kOctoPatSlot16, sizeof(kOctoPatSlot16) / sizeof(int)},
        {kOctoPatSlot19, sizeof(kOctoPatSlot19) / sizeof(int)},
        {kOctoPatSlot20, sizeof(kOctoPatSlot20) / sizeof(int)},
    },
    GameProfile{
        "482400-system-shock",
        L"SystemReShock-Win64-Shipping.exe",
        0x69a3909b,
        0x55f1000,
        0x05332d8f,
        0x50de558,
        0x306ed1a,
        0x43e53f8,
        0x3071530,
        0x3072d00,
        0x307d8e0,
        0xAF8,
        0xB00,
        3,
        7,
        7,
        10,
        7,
        {kSyssPatGEngine, sizeof(kSyssPatGEngine) / sizeof(int)},
        {kSyssPatFakeCtor, sizeof(kSyssPatFakeCtor) / sizeof(int)},
        {kSyssPatSlot16, sizeof(kSyssPatSlot16) / sizeof(int)},
        {kSyssPatSlot19, sizeof(kSyssPatSlot19) / sizeof(int)},
        {kSyssPatSlot20, sizeof(kSyssPatSlot20) / sizeof(int)},
    },
    GameProfile{
        "2149010-little-nightmares-enhanced",
        L"Atlas-Win64-Shipping.exe",
        0x68ad801e,
        0x51ae000,
        0x04f009d8,
        0x4cef1c8,
        0x2dd54ca,
        0x4070638,
        0x2dd7ce0,
        0x2dd93f0,
        0x2de4140,
        0xB08,
        0xB10,
        3,
        7,
        7,
        10,
        7,
        {kLnPatGEngine, sizeof(kLnPatGEngine) / sizeof(int)},
        {kLnPatFakeCtor, sizeof(kLnPatFakeCtor) / sizeof(int)},
        {kSyssPatSlot16, sizeof(kSyssPatSlot16) / sizeof(int)},
        {kSyssPatSlot19, sizeof(kSyssPatSlot19) / sizeof(int)},
        {kSyssPatSlot20, sizeof(kSyssPatSlot20) / sizeof(int)},
    },
    GameProfile{
        "695330-season",
        L"Sea-Win64-Shipping.exe",
        0x6aaca830,
        0x5ad2000,
        0x057c6dbc,
        0x5534450,
        0x322fa30,
        0x4761888,
        0x3232560,
        0x3233ca0,
        0x323eef0,
        0xAF8,
        0xB00,
        3,
        7,
        0,
        3,
        7,
        {kOctoPatGEngine, sizeof(kOctoPatGEngine) / sizeof(int)},
        {kOctoPatFakeCtor, sizeof(kOctoPatFakeCtor) / sizeof(int)},
        {kOctoPatSlot16, sizeof(kOctoPatSlot16) / sizeof(int)},
        {kOctoPatSlot19, sizeof(kOctoPatSlot19) / sizeof(int)},
        {kOctoPatSlot20, sizeof(kOctoPatSlot20) / sizeof(int)},
    },
    GameProfile{
        "2272400-station-to-station",
        L"StationToStation-Win64-Shipping.exe",
        0x66a3a0d2,
        0x55aa000,
        0x052c10b6,
        0x4ff6d18,
        0x2f242c0,
        0x4272ab8,
        0x2f26e10,
        0x2f28580,
        0x2f33290,
        0xAF8,
        0xB00,
        3,
        7,
        0,
        3,
        7,
        {kOctoPatGEngine, sizeof(kOctoPatGEngine) / sizeof(int)},
        {kOctoPatFakeCtor, sizeof(kOctoPatFakeCtor) / sizeof(int)},
        {kOctoPatSlot16, sizeof(kOctoPatSlot16) / sizeof(int)},
        {kOctoPatSlot19, sizeof(kOctoPatSlot19) / sizeof(int)},
        {kOctoPatSlot20, sizeof(kOctoPatSlot20) / sizeof(int)},
    },
};

inline constexpr std::size_t kProfileCount = sizeof(kProfiles) / sizeof(kProfiles[0]);

}  // namespace ue4sbs::facts
