// SPDX-License-Identifier: GPL-3.0-only
// Flat to 3D — Mafia: The Old Country (`steam:1941540`) `dxgi.dll` stereo proxy (#500, #534).
//
// Strictly data-only hooks (zero executable .arch patches, zero RWX shellcode):
//   - S1: PE build gate + verified 1-hit .arch signature scanner resolving all engine RVAs.
//   - S2: Single static .bss UGameEngine vtable copy hooking UEngine::Tick (slot 95) gated on
//         live GameViewport + real non-test Present count + post-viewport settle time.
//   - S3: Slot-11 CalculateStereoViewOffset live FOV capture gated on _ReturnAddress() and
//         latched once per eye pair at view_index == 0.
//   - S4: TSharedPtr shared-reference pinning on GEngine->StereoRenderingDevice (+0xE38 -> +0x8).
//   - S5: Clean flat 2D bypass (F9 / stereo-3d=0): eye_offset=0, m[8]=0, live FOV kept, HUD stays active.
//   - S6: Full-SBS swapchain gate (rejects Half-SBS <3000px cleanly with M40 warning).
//   - S7: Ruling 79 / SPEC M41 FLAT3D_LIVE_CONTROL + FLAT3D_LIVE_DEPTH polling (depth/64 scaling).
//   - Noesis::IView::SetSize (slot 9 in Noesis.dll) halving 32:9 UI layout width to true 16:9.
//   - IConsoleManager runtime CVar helper compensating Xwayland 5760x1620 internal render scaling
//     and applying stereo-safe CVar fixes.

#include <windows.h>
#include <intrin.h>

#include "mafia/stereo_math.hpp"
#include "ui_sbs.hpp"

#include <algorithm>
#include <atomic>
#include <cmath>
#include <cstdarg>
#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <cwchar>
#include <limits>
#include <mutex>
#include <string>
#include <vector>

namespace mafia {
namespace {

// PE64 build fingerprint & section invariants (S1).
constexpr DWORD kExpectedTimeDateStamp = 0x6a903f49;
constexpr DWORD kExpectedSizeOfImage = 0x21b48000;
constexpr DWORD kExpectedCheckSum = 0x2167c907;

constexpr std::size_t kStereoDeviceOffset = 0xE30;
constexpr std::size_t kStereoControllerOffset = 0xE38;
constexpr std::size_t kControllerSharedCountOffset = 0x08;
constexpr std::size_t kGameViewportOffset = 0xA80;
constexpr std::size_t kEngineTickSlot = 95;
constexpr std::size_t kMaxEngineVtableSlots = 200;

constexpr std::size_t kConsoleFindVarSlot = 23;  // +0xB8
constexpr std::size_t kConsoleVarSetSlot = 17;   // +0x88
constexpr std::uint32_t kEcvfSetByConsole = 0x0A000000u;

constexpr std::uintptr_t kNoesisIViewVtableRva = 0x32CDE8;
constexpr std::size_t kNoesisSetSizeSlot = 9;
constexpr std::uintptr_t kNoesisSetSizeFuncRva = 0x1C7DD0;

struct Range {
    std::uintptr_t begin = 0;
    std::uintptr_t end = 0;
    bool Contains(std::uintptr_t p, std::size_t n = 1) const noexcept {
        return p >= begin && p + n <= end && p + n >= p;
    }
};

struct Resolved {
    bool ok = false;
    std::uintptr_t g_engine_rva = 0;
    std::uintptr_t get_proj_ret_rva = 0;
    std::uintptr_t init_hmd_rva = 0;
    std::uintptr_t cmd_ready_rva = 0;
    std::uintptr_t cmd_line_rva = 0;
    std::uintptr_t fake_vtable_rva = 0;
    std::uintptr_t settings_getter_rva = 0;
    std::uintptr_t slot11_rva = 0;
    std::uintptr_t slot12_rva = 0;
    std::uintptr_t console_mgr_rva = 0;
};

struct CVarOverride {
    std::wstring name;
    std::wstring value;
};

std::wstring g_dir;
std::atomic<bool> g_game{false};
SRWLOCK g_log_lock = SRWLOCK_INIT;
std::once_flag g_real_once;
HMODULE g_real = nullptr;

std::uintptr_t g_base = 0;
Range g_image{};
Range g_arch{};
Range g_data1{};
Range g_data2{};
Resolved g_resolved{};

DWORD g_main_tid = 0;
std::uintptr_t g_engine = 0;
std::uintptr_t g_orig_engine_vtable = 0;
std::uintptr_t g_engine_vtable_copy[1 + kMaxEngineVtableSlots]{};

using EngineTickFn = void (*)(void* self, float delta_seconds, bool idle_mode);
EngineTickFn g_orig_engine_tick = nullptr;

std::atomic<bool> g_init_done{false};
std::atomic<bool> g_init_attempted{false};
std::atomic<bool> g_m40_sbs_logged{false};
std::atomic<bool> g_m40_size_logged{false};

// Readiness tracking inside HookedEngineTick (game thread only).
ULONGLONG g_vp_first_seen_ms = 0;
std::uint32_t g_stable_ticks = 0;
std::uint64_t g_min_ready_presents = 600;
std::uint64_t g_min_post_vp_ms = 10000;

// Config & live-control state.
float g_base_ipd_mm = math::kDefaultBaseIpdMm;
double g_ini_fov_deg = 0.0;
double g_convergence_m = 2.0;
bool g_ui_fix_aspect = true;
std::vector<CVarOverride> g_ini_cvars;

// Requested state updated by watcher thread; latched once per eye pair at view_index == 0.
std::atomic<bool> g_req_swap_eyes{false};
std::atomic<bool> g_req_f9_bypass{false};
std::atomic<bool> g_req_live_3d{true};
std::atomic<bool> g_req_live_sbs{true};
std::atomic<int> g_req_live_depth{math::kDepthDefault};

// Latched per-pair state read by slot 11 + slot 12 on the game thread.
std::atomic<bool> g_pair_swap{false};
std::atomic<bool> g_pair_flat{false};
std::atomic<float> g_pair_eye_offset_m{0.032f};
std::atomic<float> g_pair_game_fov{std::numeric_limits<float>::quiet_NaN()};

// Device vtable hook state.
float* g_eye_offset_m_ptr = nullptr;
std::uintptr_t g_dev_vtable_copy[1 + 64]{};
std::uintptr_t g_hooked_device = 0;
using CalcOffsetFn = void (*)(void*, int, double*, float, double*);
using GetProjFn = double* (*)(void*, double*, int);
CalcOffsetFn g_orig_calc = nullptr;
GetProjFn g_orig_proj = nullptr;
std::atomic<std::uint64_t> g_calc_logs{0};
std::atomic<std::uint64_t> g_proj_logs{0};
std::atomic<std::uint64_t> g_fov_captures{0};

// Noesis::IView::SetSize hook state (data-only vtable swap in Noesis.dll).
using NoesisSetSizeFn = void (*)(void* self, std::uint32_t width, std::uint32_t height);
NoesisSetSizeFn g_orig_noesis_set_size = nullptr;
std::atomic<bool> g_noesis_hooked{false};
std::atomic<std::uint64_t> g_noesis_logs{0};

void Log(const char* fmt, ...) {
    if (!g_game.load(std::memory_order_acquire)) return;
    AcquireSRWLockExclusive(&g_log_lock);
    if (FILE* f = _wfopen((g_dir + L"flat3d-mafia.log").c_str(), L"ab")) {
        SYSTEMTIME st{};
        GetLocalTime(&st);
        std::fprintf(f, "[%02u:%02u:%02u.%03u] ", st.wHour, st.wMinute, st.wSecond, st.wMilliseconds);
        va_list a;
        va_start(a, fmt);
        std::vfprintf(f, fmt, a);
        va_end(a);
        std::fputc('\n', f);
        std::fclose(f);
    }
    ReleaseSRWLockExclusive(&g_log_lock);
}

bool Readable(std::uintptr_t a, std::size_t n) {
    MEMORY_BASIC_INFORMATION mbi{};
    if (VirtualQuery(reinterpret_cast<void*>(a), &mbi, sizeof(mbi)) == 0) return false;
    if (mbi.State != MEM_COMMIT || (mbi.Protect & (PAGE_NOACCESS | PAGE_GUARD)) != 0) return false;
    return a + n <= reinterpret_cast<std::uintptr_t>(mbi.BaseAddress) + mbi.RegionSize;
}

std::uintptr_t LoadPtr(std::uintptr_t a) {
    if (!Readable(a, 8)) return 0;
    std::uintptr_t v = 0;
    std::memcpy(&v, reinterpret_cast<const void*>(a), 8);
    return v;
}

std::int32_t ReadRel32(std::uintptr_t addr) {
    std::int32_t d = 0;
    std::memcpy(&d, reinterpret_cast<const void*>(addr), sizeof(d));
    return d;
}

std::uintptr_t ResolveRipTargetRva(std::uintptr_t instr_rva, std::size_t disp_off, std::size_t instr_len) {
    const std::int32_t rel = ReadRel32(g_base + instr_rva + disp_off);
    return static_cast<std::uintptr_t>(static_cast<std::int64_t>(instr_rva + instr_len) + rel);
}

// Scans .arch for a masked byte pattern (`-1` = wildcard); requires exactly 1 match.
bool FindUniquePattern(const int* pat, std::size_t len, std::uintptr_t* out_rva) {
    if (g_arch.begin == 0 || g_arch.end <= g_arch.begin + len) return false;
    const auto* bytes = reinterpret_cast<const std::uint8_t*>(g_arch.begin);
    const std::size_t size = g_arch.end - g_arch.begin;
    std::size_t hits = 0;
    std::uintptr_t match_rva = 0;

    // Anchor on the first concrete byte for fast scanning.
    std::size_t anchor = 0;
    while (anchor < len && pat[anchor] < 0) ++anchor;
    if (anchor == len) return false;
    const std::uint8_t anchor_b = static_cast<std::uint8_t>(pat[anchor]);

    const std::size_t limit = size - len;
    std::size_t i = anchor;
    while (i <= limit + anchor) {
        const void* found = std::memchr(bytes + i, anchor_b, (limit + anchor - i) + 1);
        if (!found) break;
        const std::size_t pos = static_cast<const std::uint8_t*>(found) - bytes;
        const std::size_t start = pos - anchor;
        bool ok = true;
        for (std::size_t k = 0; k < len; ++k) {
            if (pat[k] >= 0 && bytes[start + k] != static_cast<std::uint8_t>(pat[k])) {
                ok = false;
                break;
            }
        }
        if (ok) {
            ++hits;
            match_rva = (g_arch.begin - g_base) + start;
            if (hits > 1) return false;
        }
        i = pos + 1;
    }
    if (hits != 1) return false;
    *out_rva = match_rva;
    return true;
}

// S1: Validate PE64 build headers and resolve every RVA via verified 1-hit .arch patterns.
bool ValidateBuildAndResolve() {
    const auto* dos = reinterpret_cast<const IMAGE_DOS_HEADER*>(g_base);
    if (!Readable(g_base, sizeof(IMAGE_DOS_HEADER)) || dos->e_magic != IMAGE_DOS_SIGNATURE) return false;
    const auto* nt = reinterpret_cast<const IMAGE_NT_HEADERS64*>(g_base + dos->e_lfanew);
    if (!Readable(reinterpret_cast<std::uintptr_t>(nt), sizeof(IMAGE_NT_HEADERS64)) ||
        nt->Signature != IMAGE_NT_SIGNATURE ||
        nt->OptionalHeader.Magic != IMAGE_NT_OPTIONAL_HDR64_MAGIC) {
        return false;
    }
    const DWORD ts = nt->FileHeader.TimeDateStamp;
    const DWORD soi = nt->OptionalHeader.SizeOfImage;
    const DWORD csum = nt->OptionalHeader.CheckSum;
    Log("build: base=%p ts=0x%08lx soi=0x%lx csum=0x%08lx",
        reinterpret_cast<void*>(g_base), ts, soi, csum);
    if (ts != kExpectedTimeDateStamp || soi != kExpectedSizeOfImage || csum != kExpectedCheckSum) {
        Log("build: PE fingerprint mismatch; stereo disabled safely");
        return false;
    }

    g_image = Range{g_base, g_base + soi};
    const IMAGE_SECTION_HEADER* sec = IMAGE_FIRST_SECTION(nt);
    for (WORD i = 0; i < nt->FileHeader.NumberOfSections; ++i, ++sec) {
        char name[9]{};
        std::memcpy(name, sec->Name, 8);
        const Range r{g_base + sec->VirtualAddress,
                      g_base + sec->VirtualAddress + sec->Misc.VirtualSize};
        if (std::strcmp(name, ".arch") == 0) g_arch = r;
        else if (std::strcmp(name, ".data1") == 0) g_data1 = r;
        else if (std::strcmp(name, ".data2") == 0) g_data2 = r;
    }
    if (g_arch.begin == 0 || g_data1.begin == 0 || g_data2.begin == 0) {
        Log("build: required PE sections missing; stereo disabled");
        return false;
    }

    constexpr int kPatProj11[] = {
        0x48,0x8B,0x05,-1,-1,-1,-1, 0x4C,0x8B,0xB8,0x30,0x0E,0x00,0x00,
        0x49,0x8B,0x06, 0x4C,0x89,0xF1, 0xFF,0x90,0x88,0x01,0x00,0x00,
        0x48,0x8B,0x40,0x30, 0x48,0x8B,0x80,0xA8,0x02,0x00,0x00,
        0xF3,0x0F,0x10,0x98,0x08,0x03,0x00,0x00,
        0x4C,0x8D,0x84,0x24,0x68,0x01,0x00,0x00,
        0x49,0x8B,0x07, 0x48,0x8D,0x8C,0x24,0xA0,0x00,0x00,0x00,
        0x48,0x89,0x4C,0x24,0x20, 0x4C,0x89,0xF9, 0x89,0xFA, 0xFF,0x50,0x58
    };
    constexpr int kPatProj12[] = {
        0x48,0x8B,0x05,-1,-1,-1,-1, 0x48,0x8B,0x88,0x30,0x0E,0x00,0x00,
        0x48,0x8B,0x01, 0x48,0x8D,0xB4,0x24,0xD0,0x00,0x00,0x00,
        0x48,0x89,0xF2, 0x41,0x89,0xF8, 0xFF,0x50,0x60
    };
    constexpr int kPatEngineTick[] = {
        0x48,0x8B,0x0D,-1,-1,-1,-1, 0x0F,0x57,0xC9,
        0xF2,0x0F,0x5A,0x0D,-1,-1,-1,-1, 0x48,0x8B,0x01,
        0x41,0x89,0xE8, 0xFF,0x90,0xF8,0x02,0x00,0x00
    };
    constexpr int kPatInitHmd[] = {
        0x41,0x57,0x41,0x56,0x41,0x55,0x41,0x54,0x56,0x57,0x55,0x53,
        0x48,0x81,0xEC,0xA8,0x00,0x00,0x00,
        0x0F,0x29,0xB4,0x24,0x90,0x00,0x00,0x00,
        0x48,0x89,0xCE, 0x48,0x8B,0x05,-1,-1,-1,-1, 0x48,0x31,0xE0,
        0x48,0x89,0x84,0x24,0x88,0x00,0x00,0x00,
        0x80,0x3D,-1,-1,-1,-1,0x00, 0x0F,0x85,0x79,0x03,0x00,0x00
    };
    constexpr int kPatCmdLine[] = {
        0x48,0x8D,0x0D,-1,-1,-1,-1, 0xE8,-1,-1,-1,-1,
        0x80,0x3D,-1,-1,-1,-1,0x00, 0x0F,0x84,0xC9,0x03,0x00,0x00,
        0x48,0x8D,0x0D,-1,-1,-1,-1, 0x48,0x8D,0x15,-1,-1,-1,-1,
        0xE8,-1,-1,-1,-1, 0x84,0xC0, 0x0F,0x85,0x0E,0x03,0x00,0x00
    };
    constexpr int kPatFakeCtor[] = {
        0x48,0x8D,0x05,-1,-1,-1,-1, 0x48,0x89,0x01,
        0xE8,-1,-1,-1,-1, 0x49,0x89,0xC6, 0x48,0x8B,0x80,0x10,0x01,0x00,0x00
    };
    constexpr int kPatSlot11[] = {
        0x41,0x56,0x56,0x57,0x53, 0x48,0x81,0xEC,0xA8,0x00,0x00,0x00,
        0x44,0x0F,0x29,0x94,0x24,0x90,0x00,0x00,0x00,
        0x66,0x44,0x0F,0x29,0x8C,0x24,0x80,0x00,0x00,0x00,
        0x44,0x0F,0x29,0x44,0x24,0x70, 0x0F,0x29,0x7C,0x24,0x60, 0x0F,0x29,0x74,0x24,0x50
    };
    constexpr int kPatSlot12[] = {
        0x56,0x57, 0x48,0x83,0xEC,0x68,
        0x44,0x0F,0x29,0x4C,0x24,0x50, 0x44,0x0F,0x29,0x44,0x24,0x40,
        0x0F,0x29,0x7C,0x24,0x30, 0x0F,0x29,0x74,0x24,0x20,
        0xF3,0x0F,0x10,0x71,0x08, 0xF3,0x0F,0x59,0x35,-1,-1,-1,-1,
        0xF3,0x0F,0x59,0x35,-1,-1,-1,-1
    };
    constexpr int kPatConsoleMgr[] = {
        0x48,0x8B,0x0D,-1,-1,-1,-1, 0x48,0x85,0xC9, 0x74,-1,
        0x45,0x8B,0x06, 0x48,0x8B,0x01, 0x89,0x6C,0x24,0x20,
        0x48,0x89,0xDA, 0x49,0x89,0xF9, 0xFF,0x50,0x18
    };

    std::uintptr_t p11 = 0, p12 = 0, ptick = 0, pinit = 0, pcmd = 0, pctor = 0, ps11 = 0, ps12 = 0, pcm = 0;
    if (!FindUniquePattern(kPatProj11, sizeof(kPatProj11) / sizeof(int), &p11) ||
        !FindUniquePattern(kPatProj12, sizeof(kPatProj12) / sizeof(int), &p12) ||
        !FindUniquePattern(kPatEngineTick, sizeof(kPatEngineTick) / sizeof(int), &ptick) ||
        !FindUniquePattern(kPatInitHmd, sizeof(kPatInitHmd) / sizeof(int), &pinit) ||
        !FindUniquePattern(kPatCmdLine, sizeof(kPatCmdLine) / sizeof(int), &pcmd) ||
        !FindUniquePattern(kPatFakeCtor, sizeof(kPatFakeCtor) / sizeof(int), &pctor) ||
        !FindUniquePattern(kPatSlot11, sizeof(kPatSlot11) / sizeof(int), &ps11) ||
        !FindUniquePattern(kPatSlot12, sizeof(kPatSlot12) / sizeof(int), &ps12)) {
        Log("build: .arch signature resolution failed (p11=%llx p12=%llx tick=%llx init=%llx cmd=%llx ctor=%llx s11=%llx s12=%llx)",
            static_cast<unsigned long long>(p11), static_cast<unsigned long long>(p12),
            static_cast<unsigned long long>(ptick), static_cast<unsigned long long>(pinit),
            static_cast<unsigned long long>(pcmd), static_cast<unsigned long long>(pctor),
            static_cast<unsigned long long>(ps11), static_cast<unsigned long long>(ps12));
        return false;
    }

    const std::uintptr_t ge1 = ResolveRipTargetRva(p11, 3, 7);
    const std::uintptr_t ge2 = ResolveRipTargetRva(p12, 3, 7);
    const std::uintptr_t ge3 = ResolveRipTargetRva(ptick, 3, 7);
    if (ge1 != ge2 || ge1 != ge3 || !g_data1.Contains(g_base + ge1, 8)) {
        Log("build: GEngine RVA cross-check failed (%llx vs %llx vs %llx)",
            static_cast<unsigned long long>(ge1), static_cast<unsigned long long>(ge2),
            static_cast<unsigned long long>(ge3));
        return false;
    }

    g_resolved.g_engine_rva = ge1;
    g_resolved.get_proj_ret_rva = p11 + (sizeof(kPatProj11) / sizeof(int));
    g_resolved.init_hmd_rva = pinit;
    g_resolved.cmd_ready_rva = ResolveRipTargetRva(pcmd + 12, 2, 7);
    g_resolved.cmd_line_rva = ResolveRipTargetRva(pcmd + 25, 3, 7);
    g_resolved.fake_vtable_rva = ResolveRipTargetRva(pctor, 3, 7);
    g_resolved.settings_getter_rva = ResolveRipTargetRva(pctor + 10, 1, 5);
    g_resolved.slot11_rva = ps11;
    g_resolved.slot12_rva = ps12;
    if (FindUniquePattern(kPatConsoleMgr, sizeof(kPatConsoleMgr) / sizeof(int), &pcm)) {
        const std::uintptr_t cm_rva = ResolveRipTargetRva(pcm, 3, 7);
        if (g_data1.Contains(g_base + cm_rva, 8)) g_resolved.console_mgr_rva = cm_rva;
    }
    g_resolved.ok = true;
    Log("build: .arch patterns verified (GEngine=0x%llx ret=0x%llx init=0x%llx fake_vt=0x%llx cvar_mgr=0x%llx)",
        static_cast<unsigned long long>(g_resolved.g_engine_rva),
        static_cast<unsigned long long>(g_resolved.get_proj_ret_rva),
        static_cast<unsigned long long>(g_resolved.init_hmd_rva),
        static_cast<unsigned long long>(g_resolved.fake_vtable_rva),
        static_cast<unsigned long long>(g_resolved.console_mgr_rva));
    return true;
}

std::wstring Utf8ToWide(const std::string& s) {
    if (s.empty()) return {};
    const int n = MultiByteToWideChar(CP_UTF8, 0, s.c_str(), static_cast<int>(s.size()), nullptr, 0);
    if (n <= 0) return {};
    std::wstring w(static_cast<std::size_t>(n), L'\0');
    MultiByteToWideChar(CP_UTF8, 0, s.c_str(), static_cast<int>(s.size()), w.data(), n);
    return w;
}

void LoadIniConfig() {
    FILE* f = _wfopen((g_dir + L"flat3d-mafia.ini").c_str(), L"rb");
    if (!f) return;
    char buf[512];
    while (std::fgets(buf, sizeof(buf), f)) {
        std::string line(buf);
        while (!line.empty() && (line.back() == '\r' || line.back() == '\n' || line.back() == ' ')) {
            line.pop_back();
        }
        std::size_t s = 0;
        while (s < line.size() && (line[s] == ' ' || line[s] == '\t')) ++s;
        if (s >= line.size() || line[s] == ';' || line[s] == '#') continue;
        const std::size_t eq = line.find('=', s);
        if (eq == std::string::npos) continue;
        const std::string k = line.substr(s, eq - s);
        const std::string v = line.substr(eq + 1);
        if (k == "ipd_mm") {
            g_base_ipd_mm = std::clamp(static_cast<float>(std::atof(v.c_str())), 20.0f, 200.0f);
        } else if (k == "fov_deg") {
            g_ini_fov_deg = std::atof(v.c_str());
        } else if (k == "convergence_m") {
            g_convergence_m = std::atof(v.c_str());
        } else if (k == "swap_eyes") {
            g_req_swap_eyes.store(std::atoi(v.c_str()) != 0, std::memory_order_relaxed);
        } else if (k == "ui_fix_aspect") {
            g_ui_fix_aspect = (std::atoi(v.c_str()) != 0);
        } else if (k == "init_delay_ms") {
            // Optional floor override for post-viewport settle time (ms), clamped safely.
            const double ms = std::atof(v.c_str());
            if (ms >= 1000.0 && ms <= 60000.0) g_min_post_vp_ms = static_cast<std::uint64_t>(ms);
        } else if (k == "cvar") {
            const std::size_t ceq = v.find('=');
            if (ceq != std::string::npos && ceq > 0) {
                g_ini_cvars.push_back(CVarOverride{Utf8ToWide(v.substr(0, ceq)),
                                                   Utf8ToWide(v.substr(ceq + 1))});
            }
        }
    }
    std::fclose(f);
}

bool ReadIniBool(const char* key, bool fallback) {
    FILE* f = _wfopen((g_dir + L"flat3d-mafia.ini").c_str(), L"rb");
    if (!f) return fallback;
    char line[256];
    const std::size_t klen = std::strlen(key);
    bool val = fallback;
    while (std::fgets(line, sizeof(line), f)) {
        const char* p = line;
        while (*p == ' ' || *p == '\t') ++p;
        if (std::strncmp(p, key, klen) == 0 && p[klen] == '=') {
            val = std::atoi(p + klen + 1) != 0;
        }
    }
    std::fclose(f);
    return val;
}

// Runtime UE5 CVar setter via verified IConsoleManager singleton (+0xB8 Find, +0x88 Set).
bool SetConsoleVarSafe(const wchar_t* name, const wchar_t* value) {
    if (!g_resolved.ok || g_resolved.console_mgr_rva == 0 || !name || !value) return false;
    const std::uintptr_t mgr = LoadPtr(g_base + g_resolved.console_mgr_rva);
    if (mgr == 0) return false;
    const std::uintptr_t vtbl = LoadPtr(mgr);
    if (vtbl == 0 || !Readable(vtbl, (kConsoleFindVarSlot + 1) * 8)) return false;
    using FindFn = void* (*)(void* mgr, const wchar_t* name, bool track);
    using SetFn = void (*)(void* cvar, const wchar_t* val, std::uint32_t set_by, void* tag);
    bool applied = false;
    __try {
        auto find_fn = reinterpret_cast<FindFn>(LoadPtr(vtbl + kConsoleFindVarSlot * 8));
        void* cvar = find_fn ? find_fn(reinterpret_cast<void*>(mgr), name, false) : nullptr;
        if (cvar) {
            const std::uintptr_t cv_vtbl = LoadPtr(reinterpret_cast<std::uintptr_t>(cvar));
            auto set_fn = cv_vtbl ? reinterpret_cast<SetFn>(LoadPtr(cv_vtbl + kConsoleVarSetSlot * 8)) : nullptr;
            if (set_fn) {
                set_fn(cvar, value, kEcvfSetByConsole, nullptr);
                applied = true;
            }
        }
    } __except (EXCEPTION_EXECUTE_HANDLER) {
        Log("cvar: exception setting %ls=%ls", name, value);
        return false;
    }
    Log("cvar: %ls = %ls (%s)", name, value, applied ? "ok" : "not-found");
    return applied;
}

void ApplyStereoCVars(std::uint32_t sc_w, std::uint32_t sc_h) {
    // Fix UE5 VSM one-pass projection L/R eye directional shadow mismatch under FFakeStereoRenderingDevice.
    // Preserves VSM cache, Contact Shadows, and Lumen Screen Traces intact at default game settings.
    SetConsoleVarSafe(L"r.Shadow.Virtual.OnePassProjection", L"0");

    // Compensate Xwayland fractional-scaled swapchains (e.g. 5760x1620 -> 66.67%) so secondary
    // viewport scaling matches the physical 3840x1080 panel budget.
    const float ratio_pct = math::SecondaryScreenPctForSwapchain(sc_w, sc_h);
    if (ratio_pct < 99.5f) {
        wchar_t buf[32]{};
        std::swprintf(buf, 32, L"%.2f", static_cast<double>(ratio_pct));
        Log("perf: Xwayland swapchain %ux%u -> setting r.SecondaryScreenPercentage.GameViewport=%ls",
            sc_w, sc_h, buf);
        SetConsoleVarSafe(L"r.SecondaryScreenPercentage.GameViewport", buf);
    }
    for (const auto& ov : g_ini_cvars) {
        SetConsoleVarSafe(ov.name.c_str(), ov.value.c_str());
    }
}

// Data-only vtable hook on Noesis.dll IView::SetSize (slot 9) to lay out UI at true 16:9.
void HookedNoesisSetSize(void* self, std::uint32_t width, std::uint32_t height) {
    std::uint32_t out_w = width;
    if (g_ui_fix_aspect && math::IsFullSbsSwapchain(width, height)) {
        out_w = width / 2;
    }
    if (g_noesis_logs.fetch_add(1, std::memory_order_relaxed) < 16) {
        Log("noesis SetSize: view=%p %ux%u -> %ux%u (fix=%d)",
            self, width, height, out_w, height, g_ui_fix_aspect ? 1 : 0);
    }
    g_orig_noesis_set_size(self, out_w, height);
}

void TryHookNoesisIView() {
    if (g_noesis_hooked.load(std::memory_order_acquire)) return;
    HMODULE mod = GetModuleHandleW(L"Noesis.dll");
    if (!mod) return;
    const auto base = reinterpret_cast<std::uintptr_t>(mod);
    const std::uintptr_t slot_addr = base + kNoesisIViewVtableRva + kNoesisSetSizeSlot * sizeof(void*);
    if (!Readable(slot_addr, sizeof(void*))) return;
    const std::uintptr_t cur = LoadPtr(slot_addr);
    if (cur == reinterpret_cast<std::uintptr_t>(&HookedNoesisSetSize)) {
        g_noesis_hooked.store(true, std::memory_order_release);
        return;
    }
    if (cur != base + kNoesisSetSizeFuncRva) {
        Log("noesis: IView slot 9 RVA 0x%llx != expected 0x%llx; skipping UI aspect hook",
            static_cast<unsigned long long>(cur - base),
            static_cast<unsigned long long>(kNoesisSetSizeFuncRva));
        g_noesis_hooked.store(true, std::memory_order_release);
        return;
    }
    MEMORY_BASIC_INFORMATION mbi{};
    if (VirtualQuery(reinterpret_cast<void*>(slot_addr), &mbi, sizeof(mbi)) == 0) return;
    const bool is_exec = (mbi.Protect & (PAGE_EXECUTE | PAGE_EXECUTE_READ |
                                         PAGE_EXECUTE_READWRITE | PAGE_EXECUTE_WRITECOPY)) != 0;
    DWORD old_prot = 0;
    if (!VirtualProtect(reinterpret_cast<void*>(slot_addr), sizeof(void*),
                        is_exec ? PAGE_EXECUTE_READWRITE : PAGE_READWRITE, &old_prot)) {
        return;
    }
    g_orig_noesis_set_size = reinterpret_cast<NoesisSetSizeFn>(cur);
    *reinterpret_cast<void**>(slot_addr) = reinterpret_cast<void*>(&HookedNoesisSetSize);
    VirtualProtect(reinterpret_cast<void*>(slot_addr), sizeof(void*), old_prot, &old_prot);
    g_noesis_hooked.store(true, std::memory_order_release);
    Log("noesis: hooked IView::SetSize (slot %zu in Noesis.dll, ui_fix_aspect=%d)",
        kNoesisSetSizeSlot, g_ui_fix_aspect ? 1 : 0);
}

// S4: Pin TSharedPtr FReferenceControllerBase (+0x8 SharedReferenceCount) on the game thread.
bool PinStereoController(std::uintptr_t engine) {
    const std::uintptr_t ctrl = LoadPtr(engine + kStereoControllerOffset);
    if (ctrl == 0 || !Readable(ctrl + kControllerSharedCountOffset, sizeof(LONG))) return false;
    auto* count = reinterpret_cast<volatile LONG*>(ctrl + kControllerSharedCountOffset);
    for (;;) {
        const LONG seen = *count;
        if (seen <= 0) return false;
        if (InterlockedCompareExchange(count, seen + 1, seen) == seen) {
            Log("stereo: pinned TSharedPtr controller %p (SharedReferenceCount %ld -> %ld)",
                reinterpret_cast<void*>(ctrl), seen, seen + 1);
            return true;
        }
    }
}

void ApplyEyeOffsetSettings() {
    if (!g_resolved.ok) return;
    using SettingsGetterFn = std::uintptr_t (*)();
    std::uintptr_t holder = 0;
    __try {
        holder = reinterpret_cast<SettingsGetterFn>(g_base + g_resolved.settings_getter_rva)();
    } __except (EXCEPTION_EXECUTE_HANDLER) {
        return;
    }
    const std::uintptr_t settings = holder ? LoadPtr(holder + 0x110) : 0;
    if (!settings || !Readable(settings + 0x100, 8)) return;
    g_eye_offset_m_ptr = reinterpret_cast<float*>(settings + 0x100);
    const float eff_ipd = math::EffectiveIpdMm(
        g_base_ipd_mm,
        g_req_live_depth.load(std::memory_order_relaxed),
        g_req_live_3d.load(std::memory_order_relaxed) && !g_req_f9_bypass.load(std::memory_order_relaxed),
        g_req_live_sbs.load(std::memory_order_relaxed));
    *g_eye_offset_m_ptr = eff_ipd / 2000.0f;
    g_pair_eye_offset_m.store(*g_eye_offset_m_ptr, std::memory_order_relaxed);
    Log("stereo: settings=%p initial eye_offset=%.4f m (base_ipd=%.1f mm, eff_ipd=%.1f mm)",
        reinterpret_cast<void*>(settings), static_cast<double>(*g_eye_offset_m_ptr),
        static_cast<double>(g_base_ipd_mm), static_cast<double>(eff_ipd));
}

// S3 + S5 + S6 + S7: Slot 11 CalculateStereoViewOffset.
void HookedCalcOffset(void* self, int view_index, double* view_rotation,
                      float world_to_meters, double* view_location) {
    // Latch live controls once per eye pair on view 0 (game thread).
    if (view_index == 0) {
        const bool full_sbs = IsFullSbsSwapchainActive();
        const bool swap = g_req_swap_eyes.load(std::memory_order_relaxed);
        const bool f9 = g_req_f9_bypass.load(std::memory_order_relaxed);
        const bool live_3d = g_req_live_3d.load(std::memory_order_relaxed);
        const bool live_sbs = g_req_live_sbs.load(std::memory_order_relaxed);
        const int depth = g_req_live_depth.load(std::memory_order_relaxed);

        const float eff_ipd = full_sbs
            ? math::EffectiveIpdMm(g_base_ipd_mm, depth, live_3d && !f9, live_sbs)
            : 0.0f;
        const bool flat = (!full_sbs || eff_ipd <= 0.0f);
        const float eye_m = flat ? 0.0f : (eff_ipd / 2000.0f);

        g_pair_swap.store(swap, std::memory_order_relaxed);
        g_pair_flat.store(flat, std::memory_order_relaxed);
        g_pair_eye_offset_m.store(eye_m, std::memory_order_relaxed);
        if (g_eye_offset_m_ptr) *g_eye_offset_m_ptr = eye_m;

        // S5/S6: Keep ui_sbs active whenever the swapchain is Full-SBS and live SBS is wanted.
        SetStereoActive(full_sbs && live_sbs);
    }

    // S3: Capture FMinimalViewInfo.FOV ONLY when called from verified ULocalPlayer::GetProjectionData.
    const std::uintptr_t ret_rva = reinterpret_cast<std::uintptr_t>(_ReturnAddress()) - g_base;
    if (view_index == 0 && ret_rva == g_resolved.get_proj_ret_rva && view_rotation != nullptr) {
        float f18 = 0.0f;
        std::memcpy(&f18, reinterpret_cast<const char*>(view_rotation) + 0x18, 4);
        if (std::isfinite(f18) && f18 >= math::kMinFovDeg && f18 <= math::kMaxFovDeg) {
            g_pair_game_fov.store(f18, std::memory_order_relaxed);
            g_fov_captures.fetch_add(1, std::memory_order_relaxed);
        }
    }

    if (g_calc_logs.fetch_add(1, std::memory_order_relaxed) < 8) {
        Log("slot11: view=%d caller_rva=0x%llx wtm=%.1f flat=%d eye_m=%.4f game_fov=%.2f",
            view_index, static_cast<unsigned long long>(ret_rva),
            static_cast<double>(world_to_meters),
            g_pair_flat.load(std::memory_order_relaxed) ? 1 : 0,
            static_cast<double>(g_pair_eye_offset_m.load(std::memory_order_relaxed)),
            static_cast<double>(g_pair_game_fov.load(std::memory_order_relaxed)));
    }

    if (g_pair_flat.load(std::memory_order_relaxed) || math::EyeSign(view_index, false) == 0) {
        // S5 & view=-1 (eSSP_FULL) guard: never let FFakeStereoRenderingDevice's `test dil, 1`
        // shift a non-stereo/centre view (view_index == -1) to the right eye!
        return;
    }

    const int eff_view = g_pair_swap.load(std::memory_order_relaxed) ? (view_index ^ 1) : view_index;
    g_orig_calc(self, eff_view, view_rotation, world_to_meters, view_location);
}

// S3 + S5 + S6 + S7: Slot 12 GetStereoProjectionMatrix.
double* HookedGetProj(void* self, double* out_matrix, int view_index) {
    double* m = g_orig_proj(self, out_matrix, view_index);
    if (!m) return m;
    const int sign = math::EyeSign(view_index, g_pair_swap.load(std::memory_order_relaxed));
    if (sign == 0) return m;

    const bool flat = g_pair_flat.load(std::memory_order_relaxed);
    const double fov = (g_ini_fov_deg >= math::kMinFovDeg && g_ini_fov_deg <= math::kMaxFovDeg)
        ? g_ini_fov_deg
        : static_cast<double>(g_pair_game_fov.load(std::memory_order_relaxed));
    const double eye_m = static_cast<double>(g_pair_eye_offset_m.load(std::memory_order_relaxed));
    const double orig_m00 = m[0];
    const double orig_m11 = m[5];

    const math::ProjectionEdit e = math::EditProjection(m, sign, fov, eye_m, g_convergence_m, flat);

    if (g_proj_logs.fetch_add(1, std::memory_order_relaxed) < 8) {
        Log("slot12: view=%d sign=%+d flat=%d orig=(%.5f,%.5f) fov=%.2f -> m00=%.5f m11=%.5f m20=%.6f",
            view_index, sign, flat ? 1 : 0, orig_m00, orig_m11, fov, e.m00, e.m11, e.m20);
    }
    return m;
}

bool IsKnownArchStereoEnabledStub(std::uintptr_t fn) noexcept {
    if (g_arch.Contains(fn, 3) &&
        std::memcmp(reinterpret_cast<const void*>(fn), "\xB0\x01\xC3", 3) == 0) {
        return true;
    }
    if (g_arch.Contains(fn, 6) &&
        std::memcmp(reinterpret_cast<const void*>(fn), "\xB8\x01\x00\x00\x00\xC3", 6) == 0) {
        return true;
    }
    if (g_arch.Contains(fn, 7) &&
        std::memcmp(reinterpret_cast<const void*>(fn), "\x48\x8B\x01\x48\xFF\x60\x08", 7) == 0) {
        return true;
    }
    return false;
}

bool HookedIsStereoEnabled(const void* /*self*/) {
    if (!g_req_live_sbs.load(std::memory_order_relaxed)) return false;
    return IsFullSbsSwapchainActive();
}

bool InstallDeviceHooks(std::uintptr_t engine, std::uintptr_t dev) {
    if (dev == 0 || dev == g_hooked_device) return dev != 0;
    const std::uintptr_t vt = LoadPtr(dev);
    if (vt != g_base + g_resolved.fake_vtable_rva) {
        Log("stereo: device vtable 0x%llx != expected 0x%llx",
            static_cast<unsigned long long>(vt - g_base),
            static_cast<unsigned long long>(g_resolved.fake_vtable_rva));
        return false;
    }
    const std::uintptr_t s11 = LoadPtr(vt + 11 * 8);
    const std::uintptr_t s12 = LoadPtr(vt + 12 * 8);
    if (s11 != g_base + g_resolved.slot11_rva || s12 != g_base + g_resolved.slot12_rva) {
        Log("stereo: slot11/slot12 RVA mismatch (0x%llx / 0x%llx)",
            static_cast<unsigned long long>(s11 - g_base),
            static_cast<unsigned long long>(s12 - g_base));
        return false;
    }

    // S4: Pin shared reference before swapping vtable so device outlives any later GEngine reset.
    PinStereoController(engine);

    std::size_t n = 0;
    while (n < 64) {
        const std::uintptr_t fn = LoadPtr(vt + n * 8);
        if (!g_arch.Contains(fn)) break;
        g_dev_vtable_copy[1 + n] = fn;
        ++n;
    }
    if (n <= 12) return false;
    g_dev_vtable_copy[0] = LoadPtr(vt - 8);
    const bool hk_s1 = IsKnownArchStereoEnabledStub(g_dev_vtable_copy[1 + 1]);
    const bool hk_s2 = IsKnownArchStereoEnabledStub(g_dev_vtable_copy[1 + 2]);
    if (hk_s1) {
        g_dev_vtable_copy[1 + 1] = reinterpret_cast<std::uintptr_t>(&HookedIsStereoEnabled);
    }
    if (hk_s2) {
        g_dev_vtable_copy[1 + 2] = reinterpret_cast<std::uintptr_t>(&HookedIsStereoEnabled);
    }
    Log("stereo: stereo-enabled vtable hooks slot1=%d slot2=%d", hk_s1 ? 1 : 0, hk_s2 ? 1 : 0);
    g_orig_calc = reinterpret_cast<CalcOffsetFn>(g_dev_vtable_copy[1 + 11]);
    g_orig_proj = reinterpret_cast<GetProjFn>(g_dev_vtable_copy[1 + 12]);
    g_dev_vtable_copy[1 + 11] = reinterpret_cast<std::uintptr_t>(&HookedCalcOffset);
    g_dev_vtable_copy[1 + 12] = reinterpret_cast<std::uintptr_t>(&HookedGetProj);
    *reinterpret_cast<std::uintptr_t*>(dev) = reinterpret_cast<std::uintptr_t>(&g_dev_vtable_copy[1]);
    g_hooked_device = dev;

    Log("stereo: device hooks active (%zu slots; slot 11+12; convergence=%.2f m; live_fov=%d)",
        n, g_convergence_m, g_ini_fov_deg == 0.0 ? 1 : 0);
    return true;
}

bool CallInitHmdSafe(std::uintptr_t engine, bool* out_res) {
    __try {
        *out_res = reinterpret_cast<bool (*)(std::uintptr_t)>(g_base + g_resolved.init_hmd_rva)(engine);
        return true;
    } __except (EXCEPTION_EXECUTE_HANDLER) {
        return false;
    }
}

void RestoreEngineVtable() {
    if (g_engine && g_orig_engine_vtable) {
        *reinterpret_cast<std::uintptr_t*>(g_engine) = g_orig_engine_vtable;
        Log("stereo: UGameEngine original vtable restored");
    }
}

// S2: Zero-RWX, data-only single-slot game-thread hook on UEngine::Tick (slot 95).
void HookedEngineTick(void* self, float delta_seconds, bool idle_mode) {
    if (!g_init_attempted.load(std::memory_order_acquire) && GetCurrentThreadId() == g_main_tid) {
        TryHookNoesisIView();
        const auto engine = reinterpret_cast<std::uintptr_t>(self);
        const bool has_vp = (LoadPtr(engine + kGameViewportOffset) != 0);
        const ULONGLONG now_ms = GetTickCount64();
        if (has_vp && g_vp_first_seen_ms == 0) {
            g_vp_first_seen_ms = now_ms;
            Log("ready: GameViewport live at engine+0x%zx (presents=%llu)",
                kGameViewportOffset, static_cast<unsigned long long>(GetRealPresentCount()));
        }
        const std::uint64_t post_vp_ms = (has_vp && g_vp_first_seen_ms > 0) ? (now_ms - g_vp_first_seen_ms) : 0;
        std::uint32_t sc_w = 0, sc_h = 0;
        GetSwapchainSize(&sc_w, &sc_h);
        const bool full_sbs = math::IsFullSbsSwapchain(sc_w, sc_h);
        const std::uint64_t presents = GetRealPresentCount();

        if (has_vp && sc_w > 0 && !full_sbs && presents >= 120 &&
            !g_m40_size_logged.exchange(true)) {
            Log("M40: swapchain %ux%u is not 32:9 Full-SBS; stereo stays flat (eye_offset=0) to prevent Half-SBS smash",
                sc_w, sc_h);
        }

        if (has_vp && full_sbs && presents >= g_min_ready_presents && post_vp_ms >= g_min_post_vp_ms) {
            ++g_stable_ticks;
        } else {
            g_stable_ticks = 0;
        }

        if (math::IsEngineReadyForStereo(engine != 0, has_vp, full_sbs, presents, post_vp_ms,
                                         g_stable_ticks, g_min_ready_presents, g_min_post_vp_ms, 30)) {
            g_init_attempted.store(true, std::memory_order_release);
            Log("ready: deterministic gate passed (presents=%llu post_vp=%llums sc=%ux%u); calling InitializeHMDDevice on main tid %lu",
                static_cast<unsigned long long>(presents),
                static_cast<unsigned long long>(post_vp_ms), sc_w, sc_h, g_main_tid);

            auto* cmd_ready = reinterpret_cast<std::uint8_t*>(g_base + g_resolved.cmd_ready_rva);
            auto* cmd_line = reinterpret_cast<wchar_t*>(g_base + g_resolved.cmd_line_rva);
            const std::uint8_t saved_ready = *cmd_ready;
            wchar_t saved_cmd[32]{};
            std::memcpy(saved_cmd, cmd_line, sizeof(saved_cmd));
            *cmd_ready = 1;
            std::wcscpy(cmd_line, L" -emulatestereo");

            bool res = false;
            const bool ok = CallInitHmdSafe(engine, &res);

            std::memcpy(cmd_line, saved_cmd, sizeof(saved_cmd));
            *cmd_ready = saved_ready;

            const std::uintptr_t dev = LoadPtr(engine + kStereoDeviceOffset);
            Log("stereo: InitializeHMDDevice ok=%d ret=%d dev=%p", ok ? 1 : 0, res ? 1 : 0,
                reinterpret_cast<void*>(dev));
            if (ok && dev != 0) {
                ApplyEyeOffsetSettings();
                if (InstallDeviceHooks(engine, dev)) {
                    SetStereoActive(full_sbs && g_req_live_sbs.load(std::memory_order_relaxed));
                    ApplyStereoCVars(sc_w, sc_h);
                    g_init_done.store(true, std::memory_order_release);
                }
            }
            RestoreEngineVtable();
        }
    }
    g_orig_engine_tick(self, delta_seconds, idle_mode);
}

bool InstallEngineTickHook(std::uintptr_t engine) {
    const std::uintptr_t vt = LoadPtr(engine);
    if (vt == 0 || !g_data2.Contains(vt, (kEngineTickSlot + 1) * 8)) {
        Log("stereo: UGameEngine vtable %p outside .data2; refusing", reinterpret_cast<void*>(vt));
        return false;
    }
    std::size_t n = 0;
    while (n < kMaxEngineVtableSlots) {
        const std::uintptr_t fn = LoadPtr(vt + n * 8);
        if (!g_arch.Contains(fn)) break;
        g_engine_vtable_copy[1 + n] = fn;
        ++n;
    }
    if (n <= kEngineTickSlot) {
        Log("stereo: UGameEngine vtable has only %zu slots (need > %zu)", n, kEngineTickSlot);
        return false;
    }
    g_engine_vtable_copy[0] = LoadPtr(vt - 8);  // preserve MSVC RTTI locator
    g_orig_engine_tick = reinterpret_cast<EngineTickFn>(g_engine_vtable_copy[1 + kEngineTickSlot]);
    g_engine_vtable_copy[1 + kEngineTickSlot] = reinterpret_cast<std::uintptr_t>(&HookedEngineTick);
    g_engine = engine;
    g_orig_engine_vtable = vt;
    *reinterpret_cast<std::uintptr_t*>(engine) = reinterpret_cast<std::uintptr_t>(&g_engine_vtable_copy[1]);
    Log("stereo: UGameEngine slot %zu (UEngine::Tick) hooked cleanly in .bss (%zu slots, zero RWX)",
        kEngineTickSlot, n);
    return true;
}

// S7: Poll FLAT3D_LIVE_CONTROL + FLAT3D_LIVE_DEPTH (Ruling 79 / SPEC M41).
void PollLiveControl() {
    wchar_t ctrl_path[MAX_PATH]{};
    const DWORD ctrl_len = GetEnvironmentVariableW(L"FLAT3D_LIVE_CONTROL", ctrl_path, MAX_PATH);
    if (ctrl_len > 0 && ctrl_len < MAX_PATH) {
        if (FILE* f = _wfopen(ctrl_path, L"rb")) {
            char buf[512]{};
            const std::size_t rd = std::fread(buf, 1, sizeof(buf) - 1, f);
            std::fclose(f);
            const math::LiveControl lc = math::ParseLiveControlText(std::string(buf, rd));
            const bool prev_3d = g_req_live_3d.exchange(lc.stereo_3d, std::memory_order_relaxed);
            const bool prev_sbs = g_req_live_sbs.exchange(lc.sbs, std::memory_order_relaxed);
            const int prev_depth = g_req_live_depth.exchange(lc.depth, std::memory_order_relaxed);
            if (g_init_done.load(std::memory_order_acquire)) {
                SetStereoActive(IsFullSbsSwapchainActive() && lc.sbs);
            }
            if (prev_3d != lc.stereo_3d || prev_sbs != lc.sbs || prev_depth != lc.depth) {
                const float eff = math::EffectiveIpdMm(g_base_ipd_mm, lc.depth, lc.stereo_3d, lc.sbs);
                Log("live-control: stereo-3d=%d sbs=%d depth=%d -> eff_ipd=%.1f mm",
                    lc.stereo_3d ? 1 : 0, lc.sbs ? 1 : 0, lc.depth, static_cast<double>(eff));
            }
            if (!lc.sbs && !g_m40_sbs_logged.exchange(true)) {
                Log("M40: sbs=0 requested via live-control; dropping eye separation to 0 mm (restart game to exit Full-SBS swapchain)");
            }
            return;
        }
    }

    // Legacy depth-only fallback (FLAT3D_LIVE_DEPTH).
    wchar_t depth_path[MAX_PATH]{};
    const DWORD dlen = GetEnvironmentVariableW(L"FLAT3D_LIVE_DEPTH", depth_path, MAX_PATH);
    if (dlen > 0 && dlen < MAX_PATH) {
        if (FILE* f = _wfopen(depth_path, L"rb")) {
            char buf[64]{};
            if (std::fgets(buf, sizeof(buf), f)) {
                const int d = std::clamp(std::atoi(buf), math::kDepthMin, math::kDepthMax);
                const int prev = g_req_live_depth.exchange(d, std::memory_order_relaxed);
                if (prev != d) {
                    Log("live-depth: depth=%d -> eff_ipd=%.1f mm",
                        d, static_cast<double>(math::EffectiveIpdMm(g_base_ipd_mm, d, true, true)));
                }
            }
            std::fclose(f);
        }
    }
}

DWORD WINAPI Worker(LPVOID) {
    g_base = reinterpret_cast<std::uintptr_t>(GetModuleHandleW(nullptr));
    LoadIniConfig();
    const bool enabled = ReadIniBool("enabled", true);
    PollLiveControl();
    Log("mafia: attached (#534) base=%p enabled=%d ipd=%.1f conv=%.2f ui_fix_aspect=%d",
        reinterpret_cast<void*>(g_base), enabled ? 1 : 0,
        static_cast<double>(g_base_ipd_mm), g_convergence_m, g_ui_fix_aspect ? 1 : 0);
    if (!enabled) return 0;

    if (!ValidateBuildAndResolve()) return 0;

    // Poll until runtime unpacker decrypts .data1/.data2 and creates GEngine.
    std::uintptr_t engine = 0;
    for (int i = 0; i < 1200 && engine == 0; ++i) {
        TryHookNoesisIView();
        const std::uintptr_t e = LoadPtr(g_base + g_resolved.g_engine_rva);
        if (e != 0 && g_data2.Contains(LoadPtr(e), (kEngineTickSlot + 1) * 8)) {
            engine = e;
        } else {
            Sleep(50);
        }
    }
    if (engine == 0) {
        Log("stereo: GEngine not found within 60 s; exiting worker");
        return 0;
    }
    Log("stereo: GEngine=%p found", reinterpret_cast<void*>(engine));
    if (!InstallEngineTickHook(engine)) return 0;

    bool f8_down = false, f9_down = false;
    int poll_ticks = 0;
    for (;;) {
        if (!g_noesis_hooked.load(std::memory_order_relaxed)) TryHookNoesisIView();

        const bool f8 = (GetAsyncKeyState(VK_F8) & 0x8000) != 0;
        const bool f9 = (GetAsyncKeyState(VK_F9) & 0x8000) != 0;
        if (f8 && !f8_down) {
            const bool swap = !g_req_swap_eyes.load(std::memory_order_relaxed);
            g_req_swap_eyes.store(swap, std::memory_order_relaxed);
            Log("hotkey F8: swap_eyes=%d", swap ? 1 : 0);
        }
        if (f9 && !f9_down) {
            const bool bypass = !g_req_f9_bypass.load(std::memory_order_relaxed);
            g_req_f9_bypass.store(bypass, std::memory_order_relaxed);
            Log("hotkey F9: %s (flat eye_offset=0, live FOV & HUD preserved)",
                bypass ? "flat 2D" : "stereo 3D");
        }
        f8_down = f8;
        f9_down = f9;

        // S7: Poll FLAT3D_LIVE_CONTROL every 500 ms (10 * 50 ms).
        if ((poll_ticks % 10) == 0) {
            PollLiveControl();
        }
        ++poll_ticks;
        Sleep(50);
    }
}

}  // namespace

FARPROC Real(const char* symbol) {
    std::call_once(g_real_once, []() {
        wchar_t sys[MAX_PATH]{};
        const UINT n = GetSystemDirectoryW(sys, MAX_PATH);
        if (n > 0 && n + 16 < MAX_PATH) {
            g_real = LoadLibraryW((std::wstring(sys, n) + L"\\dxgi.dll").c_str());
        }
    });
    FARPROC p = g_real ? GetProcAddress(g_real, symbol) : nullptr;
    if (p == nullptr) std::abort();
    return p;
}

bool IsLiveSbsWanted() {
    return g_req_live_sbs.load(std::memory_order_relaxed);
}

void Attach() {
    wchar_t exe[MAX_PATH]{};
    const DWORD len = GetModuleFileNameW(nullptr, exe, MAX_PATH);
    if (len == 0 || len >= MAX_PATH) return;
    const wchar_t* sep = std::wcsrchr(exe, L'\\');
    if (const wchar_t* f = std::wcsrchr(exe, L'/'); f != nullptr && (sep == nullptr || f > sep)) sep = f;
    const wchar_t* name = sep ? sep + 1 : exe;
    if (_wcsicmp(name, L"MafiaTheOldCountry.exe") != 0 || sep == nullptr) return;
    g_dir.assign(exe, static_cast<std::size_t>(sep + 1 - exe));
    g_game.store(true, std::memory_order_release);
    g_main_tid = GetCurrentThreadId();
    DeleteFileW((g_dir + L"flat3d-mafia.log").c_str());
    PollLiveControl();
    InitUiSbs(&Log, ReadIniBool("hud_sbs", true), ReadIniBool("ui_fix_aspect", true));
    if (HANDLE t = CreateThread(nullptr, 0, Worker, nullptr, 0, nullptr)) CloseHandle(t);
}

}  // namespace mafia

#define FWD(ret, name, params, args)                                                   \
    ret WINAPI name params {                                                           \
        using Fn = ret(WINAPI*) params;                                                \
        return reinterpret_cast<Fn>(mafia::Real(#name)) args;                          \
    }

extern "C" {
HRESULT WINAPI CreateDXGIFactory(REFIID a, void** b) {
    using Fn = HRESULT(WINAPI*)(REFIID, void**);
    const HRESULT hr = reinterpret_cast<Fn>(mafia::Real("CreateDXGIFactory"))(a, b);
    if (SUCCEEDED(hr) && b && *b) mafia::OnFactoryCreated(*b);
    return hr;
}
HRESULT WINAPI CreateDXGIFactory1(REFIID a, void** b) {
    using Fn = HRESULT(WINAPI*)(REFIID, void**);
    const HRESULT hr = reinterpret_cast<Fn>(mafia::Real("CreateDXGIFactory1"))(a, b);
    if (SUCCEEDED(hr) && b && *b) mafia::OnFactoryCreated(*b);
    return hr;
}
HRESULT WINAPI CreateDXGIFactory2(UINT a, REFIID b, void** c) {
    using Fn = HRESULT(WINAPI*)(UINT, REFIID, void**);
    const HRESULT hr = reinterpret_cast<Fn>(mafia::Real("CreateDXGIFactory2"))(a, b, c);
    if (SUCCEEDED(hr) && c && *c) mafia::OnFactoryCreated(*c);
    return hr;
}
FWD(HRESULT, DXGIDeclareAdapterRemovalSupport, (), ())
FWD(HRESULT, DXGIGetDebugInterface1, (UINT a, REFIID b, void** c), (a, b, c))
}

BOOL APIENTRY DllMain(HINSTANCE instance, DWORD reason, LPVOID) {
    if (reason == DLL_PROCESS_ATTACH) {
        DisableThreadLibraryCalls(instance);
        mafia::Attach();
    }
    return TRUE;
}
