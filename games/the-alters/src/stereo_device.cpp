// SPDX-License-Identifier: GPL-3.0-only
// Flat to 3D — The Alters (`steam:1601570`) stereo device patch (#490).
//
// With `-emulatestereo`, Unreal Engine 5 creates FFakeStereoRenderingDevice and renders two real
// views per frame side by side (no alternate-eye rendering, ruling 78).
//
// At process start, inside DllMain while the exe's static imports are resolved (before the
// exe's entry point, so no engine thread exists), the proxy scans `.text` for Ruling-52 unique
// patterns to resolve GEngine, ULocalPlayer::GetProjectionData, the slot-11 call site,
// FFakeStereoRenderingDevice's vtable (via constructor), and slots 11/12, and installs an entry
// hook on GetProjectionData. Everything that touches the device happens inside that hook on the
// game thread. The worker thread reads flat3d-alters.ini, polls F8/F9 hotkeys and Ruling-79 /
// SPEC M41 `FLAT3D_LIVE_CONTROL` / `FLAT3D_LIVE_DEPTH`, and logs. Any mismatch changes nothing.

#include <windows.h>

#include <intrin.h>

#include <atomic>
#include <cmath>
#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <limits>
#include <string>
#include <string_view>

#include "alters/build_facts.hpp"
#include "alters/runtime.hpp"
#include "alters/stereo_math.hpp"
#include "ui_sbs.hpp"

namespace alters {
namespace {

namespace f = facts;

using CalcOffsetFn = void (*)(void* self, int view_index, double* view_rotation,
                              float world_to_meters, double* view_location);
using GetProjFn = double* (*)(void* self, double* out_matrix, int view_index);

constexpr ULONGLONG kWaitLogUntilMs = 2U * 60U * 1000U;
constexpr DWORD kPollMs = 50;
constexpr ULONGLONG kLiveControlPollMs = 500;
constexpr DWORD kProgressEveryMs = 10U * 1000U;
constexpr std::uint64_t kDetailedCalls = 8;
constexpr std::uint64_t kSummaryEveryProjCalls = 600;

struct Range {
    std::uintptr_t begin = 0;
    std::uintptr_t end = 0;
    bool Contains(std::uintptr_t p, std::size_t n = 1) const {
        return p >= begin && p + n <= end && p + n >= p;
    }
};

struct ResolvedRvas {
    std::uintptr_t g_engine = 0;
    std::uintptr_t gpd = 0;
    std::uintptr_t gpd_ret = 0;
    std::uintptr_t fake_ctor = 0;
    std::uintptr_t fake_vtable = 0;
    std::uintptr_t slot11 = 0;
    std::uintptr_t slot12 = 0;
    bool ok = false;
};

std::uintptr_t g_base = 0;
Range g_image;
Range g_text;
Range g_data;
Range g_rdata;
ResolvedRvas g_rvas;

Config g_config;
std::uintptr_t g_vtable_block[1 + f::kMaxVtableSlots]{};
bool g_vtable_built = false;
CalcOffsetFn g_orig_calc = nullptr;
GetProjFn g_orig_proj = nullptr;

// Requested by hotkeys or M41 live control (worker thread); latched once per eye pair at view 0.
std::atomic<bool> g_req_swap{false};
std::atomic<bool> g_req_bypass{false};
std::atomic<bool> g_req_live_depth_active{false};
std::atomic<int> g_req_live_depth{math::kDepthDefault};
std::atomic<bool> g_req_live_3d{true};
std::atomic<bool> g_req_live_sbs{true};

std::atomic<bool> g_swap{false};
std::atomic<bool> g_bypass{false};
std::atomic<bool> g_pair_flat{false};
std::atomic<double> g_pair_ipd_mm{64.0};

std::atomic<float> g_game_fov[2] = {std::numeric_limits<float>::quiet_NaN(),
                                    std::numeric_limits<float>::quiet_NaN()};
std::atomic<std::uint64_t> g_calc_calls{0};
std::atomic<std::uint64_t> g_calc_other_index{0};
std::atomic<std::uint64_t> g_fov_captures{0};
std::atomic<std::uint64_t> g_proj_calls{0};
std::atomic<std::uint64_t> g_proj_game_fov{0};
std::atomic<std::uint64_t> g_bypassed_pairs{0};

bool Readable(std::uintptr_t addr, std::size_t len) {
    if (addr == 0 || len == 0) return false;
    MEMORY_BASIC_INFORMATION mbi{};
    if (VirtualQuery(reinterpret_cast<const void*>(addr), &mbi, sizeof(mbi)) == 0) return false;
    if (mbi.State != MEM_COMMIT) return false;
    const DWORD p = mbi.Protect & 0xFF;
    if (p == PAGE_NOACCESS || (mbi.Protect & PAGE_GUARD) != 0) return false;
    const auto end = reinterpret_cast<std::uintptr_t>(mbi.BaseAddress) + mbi.RegionSize;
    return addr + len <= end && addr + len >= addr;
}

void* LoadPtr(std::uintptr_t addr) {
    if (!Readable(addr, sizeof(void*))) return nullptr;
    return *reinterpret_cast<void* volatile*>(addr);
}

template <std::size_t N>
std::uintptr_t FindUniquePattern(const Range& sec, const int (&pat)[N], std::size_t* out_hits) {
    if (out_hits) *out_hits = 0;
    if (sec.begin == 0 || sec.end <= sec.begin || sec.end - sec.begin < N) return 0;
    std::size_t anchor = N;
    for (std::size_t i = 0; i < N; ++i) {
        if (pat[i] >= 0) {
            anchor = i;
            break;
        }
    }
    if (anchor == N) return 0;

    const auto* base = reinterpret_cast<const std::uint8_t*>(sec.begin);
    const std::size_t size = sec.end - sec.begin;
    const std::uint8_t anchor_byte = static_cast<std::uint8_t>(pat[anchor]);
    std::uintptr_t match = 0;
    std::size_t hits = 0;

    std::size_t pos = anchor;
    while (pos <= size - (N - anchor)) {
        const auto* found = static_cast<const std::uint8_t*>(
            std::memchr(base + pos, anchor_byte, (size - (N - anchor)) - pos + 1));
        if (!found) break;
        const std::size_t start = static_cast<std::size_t>(found - base) - anchor;
        bool ok = true;
        for (std::size_t i = 0; i < N; ++i) {
            if (pat[i] >= 0 && base[start + i] != static_cast<std::uint8_t>(pat[i])) {
                ok = false;
                break;
            }
        }
        if (ok) {
            ++hits;
            if (hits == 1) match = sec.begin + start;
            if (hits > 1) break;
        }
        pos = static_cast<std::size_t>(found - base) + 1;
    }
    if (out_hits) *out_hits = hits;
    return (hits == 1) ? match : 0;
}

std::uintptr_t ResolveRipTargetRva(std::uintptr_t insn_va, std::size_t disp_off,
                                   std::size_t insn_len) {
    std::int32_t disp = 0;
    std::memcpy(&disp, reinterpret_cast<const void*>(insn_va + disp_off), sizeof(disp));
    const std::uintptr_t target_va = insn_va + insn_len + static_cast<std::intptr_t>(disp);
    return target_va - g_base;
}

// Scans `.text` for all Ruling-52 unique patterns and verifies PE sections & resolved RVAs.
bool CheckExeBuild() {
    const auto* dos = reinterpret_cast<const IMAGE_DOS_HEADER*>(g_base);
    if (dos->e_magic != IMAGE_DOS_SIGNATURE) return false;
    const auto* nt = reinterpret_cast<const IMAGE_NT_HEADERS64*>(g_base + dos->e_lfanew);
    if (nt->Signature != IMAGE_NT_SIGNATURE ||
        nt->OptionalHeader.Magic != IMAGE_NT_OPTIONAL_HDR64_MAGIC) {
        return false;
    }
    const unsigned long ts = nt->FileHeader.TimeDateStamp;
    const unsigned long soi = nt->OptionalHeader.SizeOfImage;
    const unsigned long sum = nt->OptionalHeader.CheckSum;
    Log("module: base=%p TimeDateStamp=0x%08lx SizeOfImage=0x%lx CheckSum=0x%08lx",
        reinterpret_cast<void*>(g_base), ts, soi, sum);
    if (ts != f::kTimeDateStamp || soi != f::kSizeOfImage || sum != f::kCheckSum) {
        Log("check: PE header differs from audited build (want ts=0x%08lx soi=0x%lx sum=0x%08lx); "
            "continuing with Ruling-52 unique pattern scan",
            static_cast<unsigned long>(f::kTimeDateStamp),
            static_cast<unsigned long>(f::kSizeOfImage), static_cast<unsigned long>(f::kCheckSum));
    }
    g_image = Range{g_base, g_base + soi};
    const IMAGE_SECTION_HEADER* sec = IMAGE_FIRST_SECTION(nt);
    for (WORD i = 0; i < nt->FileHeader.NumberOfSections; ++i, ++sec) {
        char name[9]{};
        std::memcpy(name, sec->Name, 8);
        const Range r{g_base + sec->VirtualAddress,
                      g_base + sec->VirtualAddress + sec->Misc.VirtualSize};
        if (std::strcmp(name, ".text") == 0) g_text = r;
        if (std::strcmp(name, ".data") == 0) g_data = r;
        if (std::strcmp(name, ".rdata") == 0) g_rdata = r;
    }
    if (g_text.begin == 0 || g_data.begin == 0) {
        Log("check: .text or .data section missing; changing nothing");
        return false;
    }

    std::size_t h_ge = 0, h_gpd = 0, h_call = 0, h_ctor = 0, h_s11 = 0, h_s12 = 0;
    const std::uintptr_t va_ge = FindUniquePattern(g_text, f::kPatGEngine, &h_ge);
    const std::uintptr_t va_gpd = FindUniquePattern(g_text, f::kPatGetProjectionData, &h_gpd);
    const std::uintptr_t va_call = FindUniquePattern(g_text, f::kPatSlot11CallSite, &h_call);
    const std::uintptr_t va_ctor = FindUniquePattern(g_text, f::kPatFakeStereoCtor, &h_ctor);
    const std::uintptr_t va_s11 = FindUniquePattern(g_text, f::kPatSlot11, &h_s11);
    const std::uintptr_t va_s12 = FindUniquePattern(g_text, f::kPatSlot12, &h_s12);
    if (!va_ge || !va_gpd || !va_call || !va_ctor || !va_s11 || !va_s12) {
        Log("check: Ruling-52 unique pattern scan failed (hits: ge=%zu gpd=%zu call=%zu ctor=%zu "
            "s11=%zu s12=%zu); changing nothing",
            h_ge, h_gpd, h_call, h_ctor, h_s11, h_s12);
        return false;
    }

    g_rvas.g_engine = ResolveRipTargetRva(va_ge, f::kPatGEngineRipOff, f::kPatGEngineInsnLen);
    g_rvas.gpd = va_gpd - g_base;
    g_rvas.gpd_ret = (va_call - g_base) + std::size(f::kPatSlot11CallSite);
    g_rvas.fake_ctor = va_ctor - g_base;
    g_rvas.fake_vtable = ResolveRipTargetRva(
        va_ctor + f::kPatFakeStereoCtorVtableLeaOff,
        f::kPatFakeStereoCtorVtableRipOff - f::kPatFakeStereoCtorVtableLeaOff,
        f::kPatFakeStereoCtorVtableInsnLen);
    g_rvas.slot11 = va_s11 - g_base;
    g_rvas.slot12 = va_s12 - g_base;

    if (!g_data.Contains(g_base + g_rvas.g_engine, sizeof(void*))) {
        Log("check: resolved GEngine RVA 0x%llx is not inside .data; changing nothing",
            static_cast<unsigned long long>(g_rvas.g_engine));
        return false;
    }
    const std::uintptr_t ret = g_base + g_rvas.gpd_ret;
    if (!g_text.Contains(ret - 2, 2)) {
        Log("check: resolved GetProjectionData return RVA 0x%llx not in .text; changing nothing",
            static_cast<unsigned long long>(g_rvas.gpd_ret));
        return false;
    }
    const auto* call = reinterpret_cast<const std::uint8_t*>(ret - 2);
    if (call[0] != 0xFF || call[1] != 0xD3) {
        Log("check: no `call rbx` before resolved return RVA 0x%llx; changing nothing",
            static_cast<unsigned long long>(g_rvas.gpd_ret));
        return false;
    }
    g_rvas.ok = true;
    Log("scan: Ruling-52 unique patterns resolved (GEngine=0x%llx gpd=0x%llx ret=0x%llx "
        "ctor=0x%llx vtable=0x%llx slot11=0x%llx slot12=0x%llx)",
        static_cast<unsigned long long>(g_rvas.g_engine),
        static_cast<unsigned long long>(g_rvas.gpd),
        static_cast<unsigned long long>(g_rvas.gpd_ret),
        static_cast<unsigned long long>(g_rvas.fake_ctor),
        static_cast<unsigned long long>(g_rvas.fake_vtable),
        static_cast<unsigned long long>(g_rvas.slot11),
        static_cast<unsigned long long>(g_rvas.slot12));
    return true;
}

std::uintptr_t Rva(const void* p) {
    return reinterpret_cast<std::uintptr_t>(p) - g_base;
}

bool TakeSharedReference(void* controller) {
    auto* count = reinterpret_cast<volatile LONG*>(static_cast<char*>(controller) +
                                                   f::kControllerSharedCountOffset);
    for (;;) {
        const LONG seen = *count;
        if (seen <= 0) return false;
        if (InterlockedCompareExchange(count, seen + 1, seen) == seen) return true;
    }
}

// ---- Ruling 79 / SPEC M41 live control reader ------------------------------------------------

std::string TrimAscii(std::string_view s) {
    while (!s.empty() && (s.front() == ' ' || s.front() == '\t' || s.front() == '\r' ||
                          s.front() == '\n')) {
        s.remove_prefix(1);
    }
    while (!s.empty() && (s.back() == ' ' || s.back() == '\t' || s.back() == '\r' ||
                          s.back() == '\n')) {
        s.remove_suffix(1);
    }
    return std::string(s);
}

bool ParseFlag01(const std::string& v, bool fallback) {
    if (v == "1" || v == "true" || v == "on" || v == "yes") return true;
    if (v == "0" || v == "false" || v == "off" || v == "no") return false;
    return fallback;
}

struct LiveControlState {
    std::wstring path;
    bool initialized = false;
    bool logged_sbs_restart = false;
    std::uint64_t last_seq = 0;
    int last_depth = math::kDepthDefault;
    bool last_3d = true;
    bool last_sbs = true;
};

LiveControlState g_live_ctrl;

void InitLiveControl() {
    wchar_t depth_buf[64]{};
    if (GetEnvironmentVariableW(L"FLAT3D_LIVE_DEPTH", depth_buf, 64) > 0) {
        const int d = _wtoi(depth_buf);
        const int clamped = (d < math::kDepthMin) ? math::kDepthMin
                                                  : (d > math::kDepthMax ? math::kDepthMax : d);
        g_req_live_depth.store(clamped, std::memory_order_relaxed);
        g_req_live_depth_active.store(true, std::memory_order_relaxed);
        g_live_ctrl.last_depth = clamped;
    }
    wchar_t path_buf[1024]{};
    const DWORD n = GetEnvironmentVariableW(L"FLAT3D_LIVE_CONTROL", path_buf, 1024);
    if (n > 0 && n < 1024) {
        g_live_ctrl.path.assign(path_buf, n);
    }
    g_live_ctrl.initialized = true;
    Log("M41 live control init path=%ls depth_active=%d depth=%d",
        g_live_ctrl.path.empty() ? L"(none)" : g_live_ctrl.path.c_str(),
        g_req_live_depth_active.load() ? 1 : 0, g_req_live_depth.load());
}

void PollLiveControl() {
    if (g_live_ctrl.path.empty()) return;
    FILE* file = _wfopen(g_live_ctrl.path.c_str(), L"rb");
    if (!file) return;

    char line_buf[256];
    if (std::fgets(line_buf, sizeof(line_buf), file) == nullptr) {
        std::fclose(file);
        return;
    }
    if (TrimAscii(line_buf) != "flat3d-live 1") {
        std::fclose(file);
        return;
    }

    int depth = g_live_ctrl.last_depth;
    bool stereo_3d = g_live_ctrl.last_3d;
    bool sbs = g_live_ctrl.last_sbs;
    std::uint64_t seq = g_live_ctrl.last_seq;
    bool saw_depth = false;

    while (std::fgets(line_buf, sizeof(line_buf), file) != nullptr) {
        const std::string line = TrimAscii(line_buf);
        if (line.empty() || line[0] == '#') continue;
        const std::size_t eq = line.find('=');
        if (eq == std::string::npos) continue;
        const std::string key = TrimAscii(std::string_view(line).substr(0, eq));
        const std::string val = TrimAscii(std::string_view(line).substr(eq + 1));
        if (key == "depth") {
            const int d = std::atoi(val.c_str());
            depth = (d < math::kDepthMin) ? math::kDepthMin
                                          : (d > math::kDepthMax ? math::kDepthMax : d);
            saw_depth = true;
        } else if (key == "stereo-3d") {
            stereo_3d = ParseFlag01(val, stereo_3d);
        } else if (key == "sbs") {
            sbs = ParseFlag01(val, sbs);
        } else if (key == "seq") {
            seq = std::strtoull(val.c_str(), nullptr, 10);
        }
    }
    std::fclose(file);

    const bool changed = (seq != g_live_ctrl.last_seq) || (depth != g_live_ctrl.last_depth) ||
                         (stereo_3d != g_live_ctrl.last_3d) || (sbs != g_live_ctrl.last_sbs) ||
                         (saw_depth && !g_req_live_depth_active.load(std::memory_order_relaxed));
    if (changed) {
        g_live_ctrl.last_seq = seq;
        g_live_ctrl.last_depth = depth;
        g_live_ctrl.last_3d = stereo_3d;
        g_live_ctrl.last_sbs = sbs;
        if (saw_depth) {
            g_req_live_depth.store(depth, std::memory_order_relaxed);
            g_req_live_depth_active.store(true, std::memory_order_relaxed);
        }
        g_req_live_3d.store(stereo_3d, std::memory_order_relaxed);
        g_req_live_sbs.store(sbs, std::memory_order_relaxed);
        Log("M41 live control updated depth=%d stereo_3d=%d sbs=%d seq=%llu (ipd_mm=%.1f)",
            depth, stereo_3d ? 1 : 0, sbs ? 1 : 0, static_cast<unsigned long long>(seq),
            (stereo_3d && sbs) ? math::DepthToIpdMm(depth) : 0.0);
        if (!sbs && !g_live_ctrl.logged_sbs_restart) {
            g_live_ctrl.logged_sbs_restart = true;
            Log("M40: sbs=0 requested live on a 3840x1080 swapchain; flattening depth to 0 mm "
                "(relaunch without -emulatestereo for full flat 16:9 swapchain)");
        }
    }
}

// ---- our slot 11: CalculateStereoViewOffset ------------------------------------------------

void HookCalculateStereoViewOffset(void* self, int view_index, double* view_rotation,
                                   float world_to_meters, double* view_location) {
    if (view_index == 0) {
        g_swap.store(g_req_swap.load(std::memory_order_relaxed), std::memory_order_relaxed);
        const bool bypass = g_req_bypass.load(std::memory_order_relaxed);
        g_bypass.store(bypass, std::memory_order_relaxed);
        if (bypass) g_bypassed_pairs.fetch_add(1, std::memory_order_relaxed);

        const bool live_3d = g_req_live_3d.load(std::memory_order_relaxed);
        const bool live_sbs = g_req_live_sbs.load(std::memory_order_relaxed);
        double ipd_mm = g_config.ipd_mm;
        if (g_req_live_depth_active.load(std::memory_order_relaxed)) {
            ipd_mm = math::DepthToIpdMm(g_req_live_depth.load(std::memory_order_relaxed));
        }
        if (!live_3d || !live_sbs) {
            ipd_mm = 0.0;
        }
        g_pair_ipd_mm.store(ipd_mm, std::memory_order_relaxed);
        g_pair_flat.store(ipd_mm <= 0.0, std::memory_order_relaxed);
    }
    const int sign = math::EyeSign(view_index, g_swap.load(std::memory_order_relaxed));
    if (sign == 0 || g_bypass.load(std::memory_order_relaxed) || view_rotation == nullptr ||
        view_location == nullptr) {
        if (sign == 0) g_calc_other_index.fetch_add(1, std::memory_order_relaxed);
        g_orig_calc(self, view_index, view_rotation, world_to_meters, view_location);
        return;
    }

    float captured_fov = std::numeric_limits<float>::quiet_NaN();
    const auto ret = reinterpret_cast<std::uintptr_t>(_ReturnAddress());
    if (ret == g_base + g_rvas.gpd_ret) {
        std::memcpy(&captured_fov,
                    reinterpret_cast<const char*>(view_rotation) + f::kViewInfoFovOffsetFromRotation,
                    sizeof(captured_fov));
        g_game_fov[view_index].store(captured_fov, std::memory_order_relaxed);
        g_fov_captures.fetch_add(1, std::memory_order_relaxed);
    }

    const double ipd_mm = g_pair_ipd_mm.load(std::memory_order_relaxed);
    const math::Rotator rot{view_rotation[0], view_rotation[1], view_rotation[2]};
    const math::Vec3 d = math::EyeOffset(rot, sign, ipd_mm, world_to_meters);
    view_location[0] += d.x;
    view_location[1] += d.y;
    view_location[2] += d.z;

    const std::uint64_t n = g_calc_calls.fetch_add(1, std::memory_order_relaxed);
    if (n < kDetailedCalls) {
        Log("slot11: view=%d sign=%+d caller_rva=0x%llx rot=(%.2f, %.2f, %.2f) wtm=%.1f "
            "ipd=%.1f delta=(%.3f, %.3f, %.3f) captured_fov=%.2f",
            view_index, sign, static_cast<unsigned long long>(ret - g_base), rot.pitch, rot.yaw,
            rot.roll, static_cast<double>(world_to_meters), ipd_mm, d.x, d.y, d.z,
            static_cast<double>(captured_fov));
    }
}

// ---- our slot 12: GetStereoProjectionMatrix ------------------------------------------------

double* HookGetStereoProjectionMatrix(void* self, double* out_matrix, int view_index) {
    double* m = g_orig_proj(self, out_matrix, view_index);
    if (g_bypass.load(std::memory_order_relaxed)) return m;
    const int sign = math::EyeSign(view_index, g_swap.load(std::memory_order_relaxed));
    if (sign == 0 || m == nullptr) return m;

    double fov = std::numeric_limits<double>::quiet_NaN();
    if (g_config.fov_from_game) {
        fov = static_cast<double>(g_game_fov[view_index].load(std::memory_order_relaxed));
    }
    std::uint32_t sc_w = 0, sc_h = 0;
    GetSwapchainSize(&sc_w, &sc_h);
    const double eye_aspect = math::IsFullSbsSwapchain(sc_w, sc_h)
                                  ? (0.5 * static_cast<double>(sc_w) / static_cast<double>(sc_h))
                                  : (16.0 / 9.0);
    const double ipd_mm = g_pair_ipd_mm.load(std::memory_order_relaxed);
    const double orig_m00 = m[0];
    const double orig_m11 = m[5];
    const math::ProjectionEdit e =
        math::EditProjection(m, sign, fov, ipd_mm, g_config.convergence_m, eye_aspect);
    if (e.fov_applied) g_proj_game_fov.fetch_add(1, std::memory_order_relaxed);

    const std::uint64_t n = g_proj_calls.fetch_add(1, std::memory_order_relaxed);
    if (n < kDetailedCalls) {
        float device_fov = 0.0f;
        std::memcpy(&device_fov, static_cast<const char*>(self) + f::kFakeDeviceFovOffset,
                    sizeof(device_fov));
        Log("slot12: view=%d sign=%+d fov_used=%.2f (%s; device fov=%.2f) original M00=%.5f "
            "M11=%.5f -> M00=%.5f M11=%.5f M20=%.6f",
            view_index, sign, e.fov_applied ? fov : static_cast<double>(device_fov),
            e.fov_applied ? "game" : "device", static_cast<double>(device_fov), orig_m00, orig_m11,
            e.m00, e.m11, e.m20);
    }
    if (n > 0 && n % kSummaryEveryProjCalls == 0) {
        Log("summary: slot11 eye calls=%llu other-index calls=%llu fov captures=%llu "
            "slot12 edits=%llu with game fov=%llu; bypassed pairs=%llu; game fov L=%.2f R=%.2f; "
            "ipd=%.1f swap=%d flat=%d",
            static_cast<unsigned long long>(g_calc_calls.load()),
            static_cast<unsigned long long>(g_calc_other_index.load()),
            static_cast<unsigned long long>(g_fov_captures.load()),
            static_cast<unsigned long long>(n + 1),
            static_cast<unsigned long long>(g_proj_game_fov.load()),
            static_cast<unsigned long long>(g_bypassed_pairs.load()),
            static_cast<double>(g_game_fov[0].load()), static_cast<double>(g_game_fov[1].load()),
            ipd_mm, g_swap.load() ? 1 : 0, g_pair_flat.load() ? 1 : 0);
    }
    return m;
}

// ---- patch -----------------------------------------------------------------------------------

bool IsKnownStereoEnabledStub(const Range& code_sec, std::uintptr_t fn) noexcept {
    if (code_sec.Contains(fn, 3) &&
        std::memcmp(reinterpret_cast<const void*>(fn), "\xB0\x01\xC3", 3) == 0) {
        return true;
    }
    if (code_sec.Contains(fn, 6) &&
        std::memcmp(reinterpret_cast<const void*>(fn), "\xB8\x01\x00\x00\x00\xC3", 6) == 0) {
        return true;
    }
    if (code_sec.Contains(fn, 7) &&
        std::memcmp(reinterpret_cast<const void*>(fn), "\x48\x8B\x01\x48\xFF\x60\x08", 7) == 0) {
        return true;
    }
    return false;
}

bool HookIsStereoEnabled(const void* /*self*/) {
    if (g_req_bypass.load(std::memory_order_relaxed)) return IsFullSbsSwapchainActive();
    if (!g_req_live_sbs.load(std::memory_order_relaxed)) return false;
    std::uint32_t sc_w = 0, sc_h = 0;
    GetSwapchainSize(&sc_w, &sc_h);
    if (sc_w > 0 && sc_h > 0 && !math::IsFullSbsSwapchain(sc_w, sc_h)) {
        return false;
    }
    return true;
}

bool CheckVtableAndBuildCopy(const std::uintptr_t* vtable) {
    const auto vt = reinterpret_cast<std::uintptr_t>(vtable);
    if (Rva(vtable) != g_rvas.fake_vtable) {
        Log("patch: device vtable RVA 0x%llx is not scanned FFakeStereoRenderingDevice's 0x%llx; "
            "changing nothing",
            static_cast<unsigned long long>(Rva(vtable)),
            static_cast<unsigned long long>(g_rvas.fake_vtable));
        return false;
    }
    if (g_vtable_built) return true;
    if (!g_image.Contains(vt - sizeof(void*), (1 + f::kMinVtableSlots) * sizeof(void*))) {
        Log("patch: device vtable is not inside the exe image; changing nothing");
        return false;
    }

    std::size_t count = 0;
    while (count < f::kMaxVtableSlots &&
           g_image.Contains(vt + count * sizeof(void*), sizeof(void*)) &&
           g_text.Contains(vtable[count])) {
        ++count;
    }
    if (count < f::kMinVtableSlots) {
        Log("patch: vtable has %zu slots pointing into .text (need %zu); changing nothing", count,
            f::kMinVtableSlots);
        return false;
    }
    const std::uintptr_t s11 = vtable[f::kSlotCalculateStereoViewOffset];
    const std::uintptr_t s12 = vtable[f::kSlotGetStereoProjectionMatrix];
    Log("patch: vtable RVA=0x%llx, %zu slots; slot11 RVA=0x%llx slot12 RVA=0x%llx",
        static_cast<unsigned long long>(Rva(vtable)), count,
        static_cast<unsigned long long>(s11 - g_base),
        static_cast<unsigned long long>(s12 - g_base));
    if (s11 - g_base != g_rvas.slot11 || s12 - g_base != g_rvas.slot12) {
        Log("patch: live vtable slots (0x%llx, 0x%llx) != scanned slots (0x%llx, 0x%llx); "
            "changing nothing",
            static_cast<unsigned long long>(s11 - g_base),
            static_cast<unsigned long long>(s12 - g_base),
            static_cast<unsigned long long>(g_rvas.slot11),
            static_cast<unsigned long long>(g_rvas.slot12));
        return false;
    }
    if (!g_text.Contains(s11, sizeof(f::kSlot11Prologue)) ||
        std::memcmp(reinterpret_cast<const void*>(s11), f::kSlot11Prologue,
                    sizeof(f::kSlot11Prologue)) != 0) {
        Log("patch: slot11 prologue does not match this build; changing nothing");
        return false;
    }
    if (!g_text.Contains(s12, sizeof(f::kSlot12Prologue)) ||
        std::memcmp(reinterpret_cast<const void*>(s12), f::kSlot12Prologue,
                    sizeof(f::kSlot12Prologue)) != 0) {
        Log("patch: slot12 prologue does not match this build; changing nothing");
        return false;
    }

    g_orig_calc = reinterpret_cast<CalcOffsetFn>(s11);
    g_orig_proj = reinterpret_cast<GetProjFn>(s12);
    g_vtable_block[0] = vtable[-1];
    std::memcpy(&g_vtable_block[1], vtable, count * sizeof(void*));
    const bool hk_s1 = IsKnownStereoEnabledStub(g_text, vtable[1]);
    const bool hk_s2 = IsKnownStereoEnabledStub(g_text, vtable[2]);
    if (hk_s1) {
        g_vtable_block[1 + 1] = reinterpret_cast<std::uintptr_t>(&HookIsStereoEnabled);
    }
    if (hk_s2) {
        g_vtable_block[1 + 2] = reinterpret_cast<std::uintptr_t>(&HookIsStereoEnabled);
    }
    Log("patch: stereo-enabled vtable hooks slot1=%d slot2=%d", hk_s1 ? 1 : 0, hk_s2 ? 1 : 0);
    g_vtable_block[1 + f::kSlotCalculateStereoViewOffset] =
        reinterpret_cast<std::uintptr_t>(&HookCalculateStereoViewOffset);
    g_vtable_block[1 + f::kSlotGetStereoProjectionMatrix] =
        reinterpret_cast<std::uintptr_t>(&HookGetStereoProjectionMatrix);
    g_vtable_built = true;
    return true;
}

using GetProjectionDataFn = std::uint64_t (*)(void* self, void* viewport, void* projection_data,
                                              std::uint64_t stereo_view_index);

constexpr std::uint8_t kGetProjectionDataEntry[] = {0x40, 0x55, 0x56, 0x57, 0x41, 0x54,
                                                    0x41, 0x56, 0x41, 0x57, 0x48, 0x8D,
                                                    0xAC, 0x24, 0x18, 0xF4, 0xFF, 0xFF};
constexpr std::size_t kStolenBytes = sizeof(kGetProjectionDataEntry);
constexpr std::size_t kAbsJumpBytes = 14;

GetProjectionDataFn g_gpd_trampoline = nullptr;
std::atomic<bool> g_hook_installed{false};
std::atomic<bool> g_takeover_enabled{false};
std::atomic<void*> g_patched_device{nullptr};
void* g_refused_device = nullptr;
void* g_retry_logged = nullptr;

void WriteAbsJump(std::uint8_t* at, const void* target) {
    at[0] = 0xFF;
    at[1] = 0x25;
    std::memset(at + 2, 0, 4);
    const auto t = reinterpret_cast<std::uint64_t>(target);
    std::memcpy(at + 6, &t, sizeof(t));
}

enum class PatchResult { kInstalled, kRetry, kRefused };

PatchResult PatchDeviceOnGameThread(void* engine) {
    const auto slot_addr = reinterpret_cast<std::uintptr_t>(engine) + f::kEngineStereoDeviceOffset;
    if (!Readable(slot_addr, 2 * sizeof(void*))) return PatchResult::kRetry;
    auto* slot = reinterpret_cast<char*>(slot_addr);
    void* object = *reinterpret_cast<void**>(slot);
    void* controller = *reinterpret_cast<void**>(slot + sizeof(void*));
    if (object == nullptr || controller == nullptr) {
        Log("patch: device %p has no reference controller; changing nothing", object);
        return PatchResult::kRefused;
    }
    if (!Readable(reinterpret_cast<std::uintptr_t>(object), 0x1C)) {
        return PatchResult::kRetry;
    }
    const auto* vtable = *static_cast<std::uintptr_t* const*>(object);
    if (static_cast<const void*>(vtable) == static_cast<const void*>(&g_vtable_block[1])) {
        return PatchResult::kInstalled;
    }
    if (!CheckVtableAndBuildCopy(vtable)) return PatchResult::kRefused;
    if (!TakeSharedReference(controller)) {
        if (g_retry_logged != object) {
            g_retry_logged = object;
            Log("patch: shared count of controller %p is not above zero; retrying next frame",
                controller);
        }
        return PatchResult::kRetry;
    }

    const std::int32_t eye_w = 1920;
    const std::int32_t eye_h = 1080;
    std::memcpy(static_cast<char*>(object) + f::kFakeDeviceWidthOffset, &eye_w, 4);
    std::memcpy(static_cast<char*>(object) + f::kFakeDeviceHeightOffset, &eye_h, 4);
    int width = 0, height = 0;
    float fov = 0.0f;
    std::memcpy(&fov, static_cast<const char*>(object) + f::kFakeDeviceFovOffset, 4);
    std::memcpy(&width, static_cast<const char*>(object) + f::kFakeDeviceWidthOffset, 4);
    std::memcpy(&height, static_cast<const char*>(object) + f::kFakeDeviceHeightOffset, 4);
    MemoryBarrier();
    InterlockedExchangePointer(reinterpret_cast<PVOID volatile*>(object),
                               static_cast<void*>(&g_vtable_block[1]));
    Log("patch: on the game thread (tid %lu, in GetProjectionData): device=%p controller=%p "
        "(reference taken) fov=%.2f width=%d height=%d; our vtable copy at %p",
        static_cast<unsigned long>(GetCurrentThreadId()), object, controller,
        static_cast<double>(fov), width, height, static_cast<void*>(&g_vtable_block[1]));
    return PatchResult::kInstalled;
}

std::uint64_t HookGetProjectionData(void* self, void* viewport, void* projection_data,
                                    std::uint64_t stereo_view_index) {
    void* engine = g_takeover_enabled.load(std::memory_order_acquire)
                       ? LoadPtr(g_base + g_rvas.g_engine)
                       : nullptr;
    if (engine != nullptr) {
        const auto dev_addr =
            reinterpret_cast<std::uintptr_t>(engine) + f::kEngineStereoDeviceOffset;
        void* object = LoadPtr(dev_addr);
        void* patched = g_patched_device.load(std::memory_order_relaxed);
        if (object != nullptr && object != patched && object != g_refused_device) {
            if (patched != nullptr) {
                Log("patch: GEngine's stereo device changed from %p to %p", patched, object);
            }
            const PatchResult r = PatchDeviceOnGameThread(engine);
            if (r == PatchResult::kInstalled) {
                g_patched_device.store(object, std::memory_order_relaxed);
            } else if (r == PatchResult::kRefused) {
                g_refused_device = object;
            }
        }
    }
    return g_gpd_trampoline(self, viewport, projection_data, stereo_view_index);
}

bool InstallGetProjectionDataHook() {
    auto* entry = reinterpret_cast<std::uint8_t*>(g_base + g_rvas.gpd);
    if (!g_text.Contains(reinterpret_cast<std::uintptr_t>(entry), kStolenBytes) ||
        std::memcmp(entry, kGetProjectionDataEntry, kStolenBytes) != 0) {
        Log("hook: GetProjectionData entry bytes do not match this build; changing nothing");
        return false;
    }
    auto* tramp = static_cast<std::uint8_t*>(VirtualAlloc(
        nullptr, 64, MEM_COMMIT | MEM_RESERVE, PAGE_EXECUTE_READWRITE));
    if (tramp == nullptr) {
        Log("hook: VirtualAlloc for the trampoline failed (%lu); changing nothing", GetLastError());
        return false;
    }
    std::memcpy(tramp, entry, kStolenBytes);
    WriteAbsJump(tramp + kStolenBytes, entry + kStolenBytes);
    FlushInstructionCache(GetCurrentProcess(), tramp, kStolenBytes + kAbsJumpBytes);
    g_gpd_trampoline = reinterpret_cast<GetProjectionDataFn>(tramp);

    std::uint8_t patch[kStolenBytes];
    WriteAbsJump(patch, reinterpret_cast<const void*>(&HookGetProjectionData));
    std::memset(patch + kAbsJumpBytes, 0xCC, kStolenBytes - kAbsJumpBytes);

    DWORD old_protect = 0;
    if (!VirtualProtect(entry, kStolenBytes, PAGE_EXECUTE_READWRITE, &old_protect)) {
        Log("hook: VirtualProtect failed (%lu); changing nothing", GetLastError());
        VirtualFree(tramp, 0, MEM_RELEASE);
        g_gpd_trampoline = nullptr;
        return false;
    }
    std::memcpy(entry, patch, kStolenBytes);
    DWORD ignored = 0;
    VirtualProtect(entry, kStolenBytes, old_protect, &ignored);
    FlushInstructionCache(GetCurrentProcess(), entry, kStolenBytes);
    Log("hook: at process start (static load, before the exe entry point): GetProjectionData "
        "RVA 0x%llx -> %p, trampoline %p (18 bytes + jump back to RVA 0x%llx)",
        static_cast<unsigned long long>(g_rvas.gpd),
        reinterpret_cast<const void*>(&HookGetProjectionData), static_cast<void*>(tramp),
        static_cast<unsigned long long>(g_rvas.gpd + kStolenBytes));
    return true;
}

void HotkeyLoop() {
    bool f8_down = false, f9_down = false;
    bool patched_logged = false;
    const ULONGLONG start = GetTickCount64();
    ULONGLONG next_progress = start + kProgressEveryMs;
    ULONGLONG next_live_poll = start;
    for (;;) {
        Sleep(kPollMs);
        const ULONGLONG now = GetTickCount64();
        if (now >= next_live_poll) {
            PollLiveControl();
            SetStereoActive(!g_req_bypass.load(std::memory_order_relaxed) &&
                            g_req_live_sbs.load(std::memory_order_relaxed) &&
                            IsFullSbsSwapchainActive());
            next_live_poll = now + kLiveControlPollMs;
        }
        const bool f8 = (GetAsyncKeyState(VK_F8) & 0x8000) != 0;
        const bool f9 = (GetAsyncKeyState(VK_F9) & 0x8000) != 0;
        if (f8 && !f8_down) {
            const bool swap = !g_req_swap.load();
            g_req_swap.store(swap);
            Log("hotkey F8: swap_eyes=%d (from the next eye pair)", swap ? 1 : 0);
        }
        if (f9 && !f9_down) {
            const bool bypass = !g_req_bypass.load();
            g_req_bypass.store(bypass);
            SetStereoActive(!bypass && g_req_live_sbs.load(std::memory_order_relaxed) &&
                            IsFullSbsSwapchainActive());
            Log("hotkey F9: %s (from the next eye pair)",
                bypass ? "bypass, original slots" : "our slots");
        }
        f8_down = f8;
        f9_down = f9;

        if (!patched_logged) {
            if (g_patched_device.load() != nullptr) {
                patched_logged = true;
                SetStereoActive(!g_req_bypass.load(std::memory_order_relaxed) &&
                                g_req_live_sbs.load(std::memory_order_relaxed) &&
                                IsFullSbsSwapchainActive());
                Log("worker: device patched %llu ms after the worker started",
                    static_cast<unsigned long long>(now - start));
            } else if (now >= next_progress) {
                Log("worker: no patched device after %llu s (GEngine=%p). The game must be "
                    "launched with -emulatestereo.",
                    static_cast<unsigned long long>((now - start) / 1000ULL),
                    LoadPtr(g_base + g_rvas.g_engine));
                next_progress += (now - start < kWaitLogUntilMs) ? kProgressEveryMs
                                                                 : 6U * kProgressEveryMs;
            }
        }
    }
}

}  // namespace

bool InstallAtProcessStart() {
    g_base = reinterpret_cast<std::uintptr_t>(GetModuleHandleW(nullptr));
    if (g_base == 0) {
        Log("start: exe module not found; changing nothing");
        return false;
    }
    if (!CheckExeBuild()) return false;
    if (!InstallGetProjectionDataHook()) return false;
    g_hook_installed.store(true, std::memory_order_release);
    return true;
}

bool IsLiveSbsWanted() {
    return g_req_live_sbs.load(std::memory_order_relaxed);
}

void RunStereoWorker(const Config& config) {
    g_config = config;
    g_req_swap.store(config.swap_eyes);
    g_swap.store(config.swap_eyes);
    g_pair_ipd_mm.store(config.ipd_mm);
    InitLiveControl();
    PollLiveControl();
    if (!g_hook_installed.load(std::memory_order_acquire)) {
        Log("worker: the GetProjectionData hook is not installed; stereo takeover is off");
        return;
    }
    if (!config.enabled) {
        Log("worker: enabled=0 in the ini; the hook only forwards, the stereo device is unchanged");
        return;
    }
    g_takeover_enabled.store(true, std::memory_order_release);
    HotkeyLoop();
}

}  // namespace alters
