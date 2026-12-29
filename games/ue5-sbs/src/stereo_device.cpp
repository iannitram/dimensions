// SPDX-License-Identifier: GPL-3.0-only
// Flat to 3D — UE 5.2-5.4 `-emulatestereo` LWC `IStereoRendering` vtable takeover (`route: ue5-sbs`).
//
// With `-emulatestereo -windowed -ResX=3840 -ResY=1080`, UE5 constructs `FFakeStereoRenderingDevice`
// at `GEngine + profile->stereo_device_offset` (`TSharedPtr<IStereoRendering, ESPMode::ThreadSafe>`)
// and renders two real `1920x1080` views per frame (`ViewIndex` 0 and 1 — zero AER, Ruling 78).
//
// Data-only vtable takeover (zero `.text` writes):
// 1. Scans `.text` for all 5 Ruling-52 unique patterns (`count == 1`), retrying every 250 ms for
//    up to 10 s so `.bind` SteamStub executables finish startup unpacking cleanly.
// 2. Verifies live `FFakeStereoRenderingDevice` vtable slots 8 (`AdjustViewRect`), 11
//    (`CalculateStereoViewOffset`), and 12 (`GetStereoProjectionMatrix`), takes a thread-safe
//    reference on `FReferenceControllerBase`, and atomically exchanges `object->vptr` to our
//    1-copy vtable in `.data`.
// 3. Replaces slot 11 (`CalculateStereoViewOffset`, LWC `double[3]` `FRotator*` / `FVector*`) to
//    capture live `FMinimalViewInfo::FOV` via value equality `(view_rotation - 3)[0..2] ==
//    view_location[0..2]`, unconstrain `16:9` pillarboxed cameras (`bConstrainAspectRatio`), and
//    apply parallel-camera lateral IPD offsets.
// 4. Replaces slot 12 (`GetStereoProjectionMatrix`, LWC `double[16]` `FMatrix*`) to apply per-eye
//    `16:9` aspect (overriding UE 5.2's hardcoded `640x480` `4:3` default), live camera FOV, and
//    clamped asymmetric frustum convergence `M[2][0]`.

#include <windows.h>

#include <atomic>
#include <cmath>
#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <limits>
#include <string>
#include <string_view>

#include "ue5sbs/build_facts.hpp"
#include "ue5sbs/runtime.hpp"
#include "ue5sbs/stereo_math.hpp"
#include "ui_sbs.hpp"

namespace ue5sbs {
namespace {

namespace f = facts;

using CalcOffsetFn = void (*)(void* self, std::int32_t view_index, double* view_rotation,
                              float world_to_meters, double* view_location);
using GetProjFn = double* (*)(void* self, double* out_matrix, std::int32_t view_index);

constexpr DWORD kPollMs = 25;
constexpr ULONGLONG kLiveControlPollMs = 400;
constexpr ULONGLONG kProgressEveryMs = 10U * 1000U;
constexpr std::uint64_t kDetailedCalls = 8;
constexpr std::uint64_t kSummaryEveryProjCalls = 600;

struct Range {
    std::uintptr_t begin = 0;
    std::uintptr_t end = 0;
    bool Contains(std::uintptr_t p, std::size_t n = 1) const noexcept {
        return p >= begin && p + n <= end && p + n >= p;
    }
};

struct ResolvedRvas {
    std::uintptr_t g_engine = 0;
    std::uintptr_t fake_ctor_pat = 0;
    std::uintptr_t fake_vtable = 0;
    std::uintptr_t slot8 = 0;
    std::uintptr_t slot11 = 0;
    std::uintptr_t slot12 = 0;
    std::atomic<bool> ok{false};
};

const f::GameProfile* g_profile = nullptr;
std::uintptr_t g_base = 0;
Range g_image;
Range g_text;
Range g_data;
Range g_rdata;
ResolvedRvas g_rvas;

Config g_config;
SRWLOCK g_patch_lock = SRWLOCK_INIT;
std::uintptr_t g_vtable_block[1 + f::kMaxVtableSlots]{};
std::atomic<bool> g_vtable_built{false};
std::atomic<bool> g_takeover_enabled{false};
std::atomic<void*> g_patched_device{nullptr};
void* g_refused_device = nullptr;

CalcOffsetFn g_orig_calc = nullptr;
GetProjFn g_orig_proj = nullptr;

std::atomic<bool> g_req_swap{false};
std::atomic<bool> g_req_bypass{false};
std::atomic<bool> g_req_live_depth_active{false};
std::atomic<int> g_req_live_depth{math::kDepthDefault};
std::atomic<bool> g_req_live_3d{true};
std::atomic<bool> g_req_live_sbs{true};
std::atomic<double> g_live_convergence_m{-1.0};

std::atomic<bool> g_swap{false};
std::atomic<bool> g_bypass{false};
std::atomic<bool> g_pair_flat{false};
std::atomic<double> g_pair_ipd_mm{64.0};

std::atomic<float> g_game_fov[2] = {std::numeric_limits<float>::quiet_NaN(),
                                    std::numeric_limits<float>::quiet_NaN()};
std::atomic<std::uint64_t> g_calc_calls{0};
std::atomic<std::uint64_t> g_fov_captures{0};
std::atomic<std::uint64_t> g_proj_calls{0};
std::atomic<std::uint64_t> g_proj_game_fov{0};

bool Readable(std::uintptr_t addr, std::size_t len) noexcept {
    if (addr == 0 || len == 0) return false;
    MEMORY_BASIC_INFORMATION mbi{};
    if (VirtualQuery(reinterpret_cast<const void*>(addr), &mbi, sizeof(mbi)) == 0) return false;
    if (mbi.State != MEM_COMMIT) return false;
    const DWORD p = mbi.Protect & 0xFFU;
    if (p == PAGE_NOACCESS || (mbi.Protect & PAGE_GUARD) != 0U) return false;
    const auto end = reinterpret_cast<std::uintptr_t>(mbi.BaseAddress) + mbi.RegionSize;
    return addr + len <= end && addr + len >= addr;
}

void* LoadPtr(std::uintptr_t addr) noexcept {
    if (!Readable(addr, sizeof(void*))) return nullptr;
    return *reinterpret_cast<void* volatile*>(addr);
}

std::uintptr_t FindUniquePattern(const Range& sec, const f::MaskedPattern& pat,
                                 std::size_t* out_hits) noexcept {
    if (out_hits) *out_hits = 0;
    if (sec.begin == 0 || sec.end <= sec.begin || pat.bytes == nullptr || pat.len == 0 ||
        sec.end - sec.begin < pat.len) {
        return 0;
    }
    std::size_t anchor = pat.len;
    for (std::size_t i = 0; i < pat.len; ++i) {
        if (pat.bytes[i] >= 0) {
            anchor = i;
            break;
        }
    }
    if (anchor == pat.len) return 0;

    const auto* base = reinterpret_cast<const std::uint8_t*>(sec.begin);
    const std::size_t size = sec.end - sec.begin;
    const auto anchor_byte = static_cast<std::uint8_t>(pat.bytes[anchor]);
    std::uintptr_t match = 0;
    std::size_t hits = 0;

    std::size_t pos = anchor;
    while (pos <= size - (pat.len - anchor)) {
        const auto* found = static_cast<const std::uint8_t*>(
            std::memchr(base + pos, anchor_byte, (size - (pat.len - anchor)) - pos + 1));
        if (!found) break;
        const std::size_t start = static_cast<std::size_t>(found - base) - anchor;
        bool ok = true;
        for (std::size_t i = 0; i < pat.len; ++i) {
            if (pat.bytes[i] >= 0 && base[start + i] != static_cast<std::uint8_t>(pat.bytes[i])) {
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
                                   std::size_t insn_len) noexcept {
    std::int32_t disp = 0;
    std::memcpy(&disp, reinterpret_cast<const void*>(insn_va + disp_off), sizeof(disp));
    const std::uintptr_t target_va = insn_va + insn_len + static_cast<std::intptr_t>(disp);
    return target_va - g_base;
}

bool TakeSharedReference(void* controller) noexcept {
    if (!Readable(reinterpret_cast<std::uintptr_t>(controller) + f::kControllerSharedCountOffset,
                  sizeof(LONG))) {
        return false;
    }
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
    std::uint64_t last_seq = 0;
    bool has_seq = false;
    int last_depth = math::kDepthDefault;
    double last_convergence_m = -1.0;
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
    double conv_m = g_live_ctrl.last_convergence_m;
    bool stereo_3d = g_live_ctrl.last_3d;
    bool sbs = g_live_ctrl.last_sbs;
    std::uint64_t seq = g_live_ctrl.last_seq;
    bool saw_depth = false;

    while (std::fgets(line_buf, sizeof(line_buf), file) != nullptr) {
        const std::string line = TrimAscii(line_buf);
        if (line.empty() || line[0] == '#') continue;
        std::size_t sep = line.find('\t');
        if (sep == std::string::npos) sep = line.find('=');
        if (sep == std::string::npos) continue;
        const std::string key = TrimAscii(std::string_view(line).substr(0, sep));
        const std::string val = TrimAscii(std::string_view(line).substr(sep + 1));
        if (key == "depth") {
            const int d = std::atoi(val.c_str());
            depth = (d < math::kDepthMin) ? math::kDepthMin
                                          : (d > math::kDepthMax ? math::kDepthMax : d);
            saw_depth = true;
        } else if (key == "convergence") {
            const double c = std::strtod(val.c_str(), nullptr);
            if (std::isfinite(c) && (c == 0.0 || (c >= 0.3 && c <= 100.0))) {
                conv_m = c;
            }
        } else if (key == "stereo-3d" || key == "stereo_3d") {
            stereo_3d = ParseFlag01(val, stereo_3d);
        } else if (key == "sbs") {
            sbs = ParseFlag01(val, sbs);
        } else if (key == "seq") {
            seq = std::strtoull(val.c_str(), nullptr, 10);
        }
    }
    std::fclose(file);

    const bool changed = (!g_live_ctrl.has_seq) || (seq != g_live_ctrl.last_seq) ||
                         (depth != g_live_ctrl.last_depth) ||
                         (conv_m != g_live_ctrl.last_convergence_m) ||
                         (stereo_3d != g_live_ctrl.last_3d) || (sbs != g_live_ctrl.last_sbs);
    if (changed) {
        g_live_ctrl.has_seq = true;
        g_live_ctrl.last_seq = seq;
        g_live_ctrl.last_depth = depth;
        g_live_ctrl.last_convergence_m = conv_m;
        g_live_ctrl.last_3d = stereo_3d;
        g_live_ctrl.last_sbs = sbs;
        if (saw_depth) {
            g_req_live_depth.store(depth, std::memory_order_relaxed);
            g_req_live_depth_active.store(true, std::memory_order_relaxed);
        }
        if (conv_m >= 0.0) {
            g_live_convergence_m.store(conv_m, std::memory_order_relaxed);
        }
        g_req_live_3d.store(stereo_3d, std::memory_order_relaxed);
        g_req_live_sbs.store(sbs, std::memory_order_relaxed);
        const double eff_conv =
            (conv_m >= 0.0) ? conv_m : static_cast<double>(g_config.convergence_m);
        Log("M41 live control updated depth=%d conv=%.2f stereo_3d=%d sbs=%d seq=%llu (ipd_mm=%.1f)",
            depth, eff_conv, stereo_3d ? 1 : 0, sbs ? 1 : 0, static_cast<unsigned long long>(seq),
            (stereo_3d && sbs) ? math::DepthToIpdMm(depth, static_cast<double>(g_config.ipd_mm))
                               : 0.0);
    }
}

// ---- Slots 1 & 2: IsStereoEnabled (+0x08) / IsStereoEnabledOnNextFrame (+0x10) --------------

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

// ---- Slot 11: CalculateStereoViewOffset (+0x58) ----------------------------------------------

void HookCalculateStereoViewOffset(void* self, std::int32_t view_index, double* view_rotation,
                                   float world_to_meters, double* view_location) {
    if (view_index == 0) {
        g_swap.store(g_req_swap.load(std::memory_order_relaxed), std::memory_order_relaxed);
        g_bypass.store(g_req_bypass.load(std::memory_order_relaxed), std::memory_order_relaxed);

        const bool live_3d = g_req_live_3d.load(std::memory_order_relaxed);
        const bool live_sbs = g_req_live_sbs.load(std::memory_order_relaxed);
        double ipd_mm = static_cast<double>(g_config.ipd_mm);
        if (g_req_live_depth_active.load(std::memory_order_relaxed)) {
            ipd_mm = math::DepthToIpdMm(g_req_live_depth.load(std::memory_order_relaxed),
                                        static_cast<double>(g_config.ipd_mm));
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
        if (sign == 0 && g_orig_calc != nullptr) {
            g_orig_calc(self, view_index, view_rotation, world_to_meters, view_location);
        }
        return;
    }

    const int eye_slot = math::EyeSlotIndex(view_index);
    float captured_fov = std::numeric_limits<float>::quiet_NaN();
    float seen_aspect = std::numeric_limits<float>::quiet_NaN();
    std::uint32_t seen_flags = 0;
    bool cleared_constrain = false;
    const std::ptrdiff_t rot_minus_loc =
        reinterpret_cast<const char*>(view_rotation) - reinterpret_cast<const char*>(view_location);
    const auto rot_addr = reinterpret_cast<std::uintptr_t>(view_rotation);
    const std::size_t aspect_off = g_profile ? g_profile->view_aspect_after_rot_bytes : 0x3C;
    const std::size_t constrain_off = g_profile ? g_profile->view_constrain_after_rot_bytes : 0x48;
    if (rot_addr > f::kViewInfoLocBeforeRotBytes &&
        Readable(rot_addr - f::kViewInfoLocBeforeRotBytes,
                 f::kViewInfoLocBeforeRotBytes + constrain_off + sizeof(std::uint32_t))) {
        double prev_loc[3]{};
        std::memcpy(prev_loc,
                    reinterpret_cast<const char*>(view_rotation) - f::kViewInfoLocBeforeRotBytes,
                    sizeof(prev_loc));
        const bool loc_matches_view_info =
            (rot_minus_loc == static_cast<std::ptrdiff_t>(f::kViewInfoLocBeforeRotBytes)) ||
            (std::isfinite(prev_loc[0]) && std::isfinite(prev_loc[1]) &&
             std::isfinite(prev_loc[2]) && std::fabs(prev_loc[0] - view_location[0]) <= 1e-3 &&
             std::fabs(prev_loc[1] - view_location[1]) <= 1e-3 &&
             std::fabs(prev_loc[2] - view_location[2]) <= 1e-3);
        if (loc_matches_view_info) {
            float candidate_fov = 0.0f;
            std::memcpy(
                &candidate_fov,
                reinterpret_cast<const char*>(view_rotation) + f::kViewInfoFovAfterRotBytes,
                sizeof(candidate_fov));
            if (math::IsUsableGameFov(static_cast<double>(candidate_fov)) && eye_slot >= 0) {
                captured_fov = candidate_fov;
                g_game_fov[eye_slot].store(captured_fov, std::memory_order_relaxed);
                g_fov_captures.fetch_add(1, std::memory_order_relaxed);
            }

            std::uint32_t sc_w = 0, sc_h = 0;
            GetSwapchainSize(&sc_w, &sc_h);
            std::memcpy(&seen_aspect, reinterpret_cast<const char*>(view_rotation) + aspect_off,
                        sizeof(seen_aspect));
            std::memcpy(&seen_flags, reinterpret_cast<const char*>(view_rotation) + constrain_off,
                        sizeof(seen_flags));
            if (math::IsFullSbsSwapchain(sc_w, sc_h) && std::isfinite(seen_aspect) &&
                seen_aspect >= 1.2f && seen_aspect <= 2.5f && (seen_flags & 1U) != 0U) {
                const std::uint32_t unclamped_flags = seen_flags & ~1U;
                std::memcpy(reinterpret_cast<char*>(view_rotation) + constrain_off,
                            &unclamped_flags, sizeof(unclamped_flags));
                cleared_constrain = true;
                SetUiShiftMode(true);
            }
        }
    }

    const double ipd_mm = g_pair_ipd_mm.load(std::memory_order_relaxed);
    const math::Rotator rot{view_rotation[0], view_rotation[1], view_rotation[2]};
    const math::Vec3 d = math::EyeOffset(rot, sign, ipd_mm, static_cast<double>(world_to_meters));
    view_location[0] += d.x;
    view_location[1] += d.y;
    view_location[2] += d.z;

    const std::uint64_t n = g_calc_calls.fetch_add(1, std::memory_order_relaxed);
    if (n < kDetailedCalls) {
        Log("slot11: view=%d sign=%+d rot_minus_loc=%td rot=(%.2f, %.2f, %.2f) wtm=%.1f "
            "ipd=%.1f delta=(%.3f, %.3f, %.3f) captured_fov=%.2f ar=%.4f flags=0x%x unconstrain=%d",
            static_cast<int>(view_index), sign, rot_minus_loc, rot.pitch, rot.yaw, rot.roll,
            static_cast<double>(world_to_meters), ipd_mm, d.x, d.y, d.z,
            static_cast<double>(captured_fov), static_cast<double>(seen_aspect), seen_flags,
            cleared_constrain ? 1 : 0);
    }
}

// ---- Slot 12: GetStereoProjectionMatrix (+0x60) ----------------------------------------------

double* HookGetStereoProjectionMatrix(void* self, double* out_matrix, std::int32_t view_index) {
    double* m = g_orig_proj(self, out_matrix, view_index);
    if (g_bypass.load(std::memory_order_relaxed) || m == nullptr) return m;
    const int sign = math::EyeSign(view_index, g_swap.load(std::memory_order_relaxed));
    if (sign == 0) return m;

    const int eye_slot = math::EyeSlotIndex(view_index);
    double game_fov = std::numeric_limits<double>::quiet_NaN();
    if (g_config.fov_from_game && eye_slot >= 0) {
        game_fov = static_cast<double>(g_game_fov[eye_slot].load(std::memory_order_relaxed));
    }

    std::uint32_t sc_w = 0, sc_h = 0;
    GetSwapchainSize(&sc_w, &sc_h);
    const double eye_aspect = math::IsFullSbsSwapchain(sc_w, sc_h)
                                  ? (0.5 * static_cast<double>(sc_w) / static_cast<double>(sc_h))
                                  : (16.0 / 9.0);

    const double ipd_mm = g_pair_ipd_mm.load(std::memory_order_relaxed);
    const double live_conv = g_live_convergence_m.load(std::memory_order_relaxed);
    const double eff_conv =
        (live_conv >= 0.0) ? live_conv : static_cast<double>(g_config.convergence_m);
    const double orig_m00 = m[0];
    const double orig_m11 = m[5];
    const math::ProjectionEdit e =
        math::EditProjection(m, sign, game_fov, static_cast<double>(g_config.fallback_fov_deg),
                             eye_aspect, ipd_mm, eff_conv);
    if (e.fov_applied) g_proj_game_fov.fetch_add(1, std::memory_order_relaxed);

    const std::uint64_t n = g_proj_calls.fetch_add(1, std::memory_order_relaxed);
    if (n < kDetailedCalls) {
        Log("slot12: view=%d sign=%+d game_fov=%.2f fallback_fov=%.2f (%s) aspect=%.4f "
            "orig=(%.4f, %.4f) -> new=(%.4f, %.4f, M20=%.6f)",
            static_cast<int>(view_index), sign, game_fov,
            static_cast<double>(g_config.fallback_fov_deg), e.fov_applied ? "game" : "fallback",
            eye_aspect, orig_m00, orig_m11, e.m00, e.m11, e.m20);
    }
    if (n > 0 && n % kSummaryEveryProjCalls == 0) {
        Log("summary: slot11=%llu fov_captures=%llu slot12=%llu game_fov_hits=%llu "
            "fov_L=%.2f fov_R=%.2f ipd=%.1f swap=%d flat=%d",
            static_cast<unsigned long long>(g_calc_calls.load()),
            static_cast<unsigned long long>(g_fov_captures.load()),
            static_cast<unsigned long long>(n + 1),
            static_cast<unsigned long long>(g_proj_game_fov.load()),
            static_cast<double>(g_game_fov[0].load()), static_cast<double>(g_game_fov[1].load()),
            ipd_mm, g_swap.load() ? 1 : 0, g_pair_flat.load() ? 1 : 0);
    }
    return m;
}

bool CheckVtableAndBuildCopy(const std::uintptr_t* vtable) {
    const auto vt = reinterpret_cast<std::uintptr_t>(vtable);
    if (vt - g_base != g_rvas.fake_vtable) {
        Log("patch: live device vtable RVA 0x%llx != scanned FFakeStereoRenderingDevice vtable "
            "0x%llx; changing nothing",
            static_cast<unsigned long long>(vt - g_base),
            static_cast<unsigned long long>(g_rvas.fake_vtable));
        return false;
    }
    if (g_vtable_built.load(std::memory_order_acquire)) return true;
    if (!g_image.Contains(vt - sizeof(void*), (1 + f::kMinVtableSlots) * sizeof(void*))) {
        Log("patch: device vtable is outside module image; changing nothing");
        return false;
    }

    std::size_t count = 0;
    while (count < f::kMaxVtableSlots &&
           g_image.Contains(vt + count * sizeof(void*), sizeof(void*)) &&
           g_text.Contains(vtable[count])) {
        ++count;
    }
    if (count < f::kMinVtableSlots) {
        Log("patch: vtable has %zu slots in .text (need >= %zu); changing nothing", count,
            f::kMinVtableSlots);
        return false;
    }

    const std::uintptr_t s8 = vtable[f::kSlotAdjustViewRect];
    const std::uintptr_t s11 = vtable[f::kSlotCalculateStereoViewOffset];
    const std::uintptr_t s12 = vtable[f::kSlotGetStereoProjectionMatrix];
    if (s8 - g_base != g_rvas.slot8 || s11 - g_base != g_rvas.slot11 ||
        s12 - g_base != g_rvas.slot12) {
        Log("patch: live vtable slots (8=0x%llx 11=0x%llx 12=0x%llx) != scanned "
            "(8=0x%llx 11=0x%llx 12=0x%llx); changing nothing",
            static_cast<unsigned long long>(s8 - g_base),
            static_cast<unsigned long long>(s11 - g_base),
            static_cast<unsigned long long>(s12 - g_base),
            static_cast<unsigned long long>(g_rvas.slot8),
            static_cast<unsigned long long>(g_rvas.slot11),
            static_cast<unsigned long long>(g_rvas.slot12));
        return false;
    }

    g_orig_calc = reinterpret_cast<CalcOffsetFn>(s11);
    g_orig_proj = reinterpret_cast<GetProjFn>(s12);
    g_vtable_block[0] = vtable[-1];
    std::memcpy(&g_vtable_block[1], vtable, count * sizeof(void*));
    const bool hk_s1 = IsKnownStereoEnabledStub(g_text, vtable[f::kSlotIsStereoEnabled]);
    const bool hk_s2 = IsKnownStereoEnabledStub(g_text, vtable[f::kSlotIsStereoEnabledOnNextFrame]);
    if (hk_s1) {
        g_vtable_block[1 + f::kSlotIsStereoEnabled] =
            reinterpret_cast<std::uintptr_t>(&HookIsStereoEnabled);
    }
    if (hk_s2) {
        g_vtable_block[1 + f::kSlotIsStereoEnabledOnNextFrame] =
            reinterpret_cast<std::uintptr_t>(&HookIsStereoEnabled);
    }
    Log("patch: stereo-enabled vtable hooks slot1=%d slot2=%d", hk_s1 ? 1 : 0, hk_s2 ? 1 : 0);
    g_vtable_block[1 + f::kSlotCalculateStereoViewOffset] =
        reinterpret_cast<std::uintptr_t>(&HookCalculateStereoViewOffset);
    g_vtable_block[1 + f::kSlotGetStereoProjectionMatrix] =
        reinterpret_cast<std::uintptr_t>(&HookGetStereoProjectionMatrix);
    MemoryBarrier();
    g_vtable_built.store(true, std::memory_order_release);
    return true;
}

}  // namespace

bool ResolvePatternsForProfile(const f::GameProfile* profile) {
    if (profile == nullptr) return false;
    g_profile = profile;
    g_base = reinterpret_cast<std::uintptr_t>(GetModuleHandleW(nullptr));
    if (g_base == 0) return false;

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
    Log("module: profile=%s base=%p TimeDateStamp=0x%08lx SizeOfImage=0x%lx CheckSum=0x%08lx",
        profile->id, reinterpret_cast<void*>(g_base), ts, soi, sum);
    if (ts != profile->time_date_stamp || soi != profile->size_of_image ||
        sum != profile->checksum) {
        Log("check: PE header differs from audited build (want ts=0x%08lx soi=0x%lx sum=0x%08lx); "
            "continuing with Ruling-52 unique pattern scan",
            static_cast<unsigned long>(profile->time_date_stamp),
            static_cast<unsigned long>(profile->size_of_image),
            static_cast<unsigned long>(profile->checksum));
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

    std::size_t h_ge = 0, h_ctor = 0, h_s8 = 0, h_s11 = 0, h_s12 = 0;
    const std::uintptr_t va_ge = FindUniquePattern(g_text, profile->pat_gengine, &h_ge);
    const std::uintptr_t va_ctor = FindUniquePattern(g_text, profile->pat_fake_ctor, &h_ctor);
    const std::uintptr_t va_s8 = FindUniquePattern(g_text, profile->pat_slot8_rect, &h_s8);
    const std::uintptr_t va_s11 = FindUniquePattern(g_text, profile->pat_slot11_offset, &h_s11);
    const std::uintptr_t va_s12 = FindUniquePattern(g_text, profile->pat_slot12_proj, &h_s12);
    if (!va_ge || !va_ctor || !va_s8 || !va_s11 || !va_s12) {
        Log("check: Ruling-52 unique pattern scan failed (hits: ge=%zu ctor=%zu s8=%zu s11=%zu "
            "s12=%zu); changing nothing",
            h_ge, h_ctor, h_s8, h_s11, h_s12);
        return false;
    }

    g_rvas.g_engine =
        ResolveRipTargetRva(va_ge, profile->gengine_rip_off, profile->gengine_insn_len);
    g_rvas.fake_ctor_pat = va_ctor - g_base;
    g_rvas.fake_vtable = ResolveRipTargetRva(
        va_ctor + profile->ctor_vtable_lea_off,
        profile->ctor_vtable_rip_off - profile->ctor_vtable_lea_off,
        profile->ctor_vtable_insn_len);
    g_rvas.slot8 = va_s8 - g_base;
    g_rvas.slot11 = va_s11 - g_base;
    g_rvas.slot12 = va_s12 - g_base;

    if (!g_data.Contains(g_base + g_rvas.g_engine, sizeof(void*))) {
        Log("check: resolved GEngine RVA 0x%llx is not inside .data; changing nothing",
            static_cast<unsigned long long>(g_rvas.g_engine));
        return false;
    }

    g_rvas.ok.store(true, std::memory_order_release);
    Log("scan: Ruling-52 unique patterns resolved (GEngine=0x%llx [expected 0x%lx] "
        "ctor_pat=0x%llx vtable=0x%llx [expected 0x%lx] slot8=0x%llx slot11=0x%llx slot12=0x%llx)",
        static_cast<unsigned long long>(g_rvas.g_engine),
        static_cast<unsigned long>(profile->expected_gengine_rva),
        static_cast<unsigned long long>(g_rvas.fake_ctor_pat),
        static_cast<unsigned long long>(g_rvas.fake_vtable),
        static_cast<unsigned long>(profile->expected_vtable_rva),
        static_cast<unsigned long long>(g_rvas.slot8),
        static_cast<unsigned long long>(g_rvas.slot11),
        static_cast<unsigned long long>(g_rvas.slot12));
    return true;
}

void TryPatchStereoDevice() {
    if (!g_rvas.ok.load(std::memory_order_acquire) ||
        !g_takeover_enabled.load(std::memory_order_acquire) || g_profile == nullptr) {
        return;
    }
    const bool full_sbs = IsFullSbsSwapchainActive();
    if (!full_sbs) {
        SetUiShiftMode(g_config.hud_16_9_shift);
    }
    const bool active_sbs = !g_req_bypass.load(std::memory_order_relaxed) &&
                            g_req_live_sbs.load(std::memory_order_relaxed) && full_sbs;
    SetStereoActive(active_sbs);
    void* engine = LoadPtr(g_base + g_rvas.g_engine);
    if (engine == nullptr) return;

    const auto slot_addr =
        reinterpret_cast<std::uintptr_t>(engine) + g_profile->stereo_device_offset;
    const auto ctrl_addr =
        reinterpret_cast<std::uintptr_t>(engine) + g_profile->stereo_controller_offset;
    if (!Readable(slot_addr, sizeof(void*)) || !Readable(ctrl_addr, sizeof(void*))) return;

    void* object = LoadPtr(slot_addr);
    if (object == nullptr || object == g_patched_device.load(std::memory_order_acquire) ||
        object == g_refused_device) {
        return;
    }

    AcquireSRWLockExclusive(&g_patch_lock);
    if (object != g_patched_device.load(std::memory_order_relaxed) && object != g_refused_device &&
        Readable(reinterpret_cast<std::uintptr_t>(object), 0x18)) {
        void* controller = LoadPtr(ctrl_addr);
        const auto* vtable = *static_cast<std::uintptr_t* const*>(object);
        if (static_cast<const void*>(vtable) == static_cast<const void*>(&g_vtable_block[1])) {
            g_patched_device.store(object, std::memory_order_release);
            SetStereoActive(!g_req_bypass.load(std::memory_order_relaxed) &&
                            g_req_live_sbs.load(std::memory_order_relaxed) &&
                            IsFullSbsSwapchainActive());
        } else if (controller == nullptr || !CheckVtableAndBuildCopy(vtable)) {
            g_refused_device = object;
        } else if (TakeSharedReference(controller)) {
            std::uint32_t sc_w = 0, sc_h = 0;
            GetSwapchainSize(&sc_w, &sc_h);
            const std::int32_t eye_w =
                math::IsFullSbsSwapchain(sc_w, sc_h) ? static_cast<std::int32_t>(sc_w / 2U) : 1920;
            const std::int32_t eye_h =
                math::IsFullSbsSwapchain(sc_w, sc_h) ? static_cast<std::int32_t>(sc_h) : 1080;
            std::memcpy(static_cast<char*>(object) + f::kFakeDeviceWidthOffset, &eye_w, 4);
            std::memcpy(static_cast<char*>(object) + f::kFakeDeviceHeightOffset, &eye_h, 4);
            InterlockedExchangePointer(reinterpret_cast<PVOID volatile*>(object),
                                       static_cast<void*>(&g_vtable_block[1]));
            g_patched_device.store(object, std::memory_order_release);
            SetStereoActive(!g_req_bypass.load(std::memory_order_relaxed) &&
                            g_req_live_sbs.load(std::memory_order_relaxed) &&
                            IsFullSbsSwapchainActive());
            Log("patch: installed UE5 vtable copy on FFakeStereoRenderingDevice=%p controller=%p "
                "(GEngine=%p+0x%zx, eye=%dx%d)",
                object, controller, engine, g_profile->stereo_device_offset,
                static_cast<int>(eye_w), static_cast<int>(eye_h));
        }
    }
    ReleaseSRWLockExclusive(&g_patch_lock);
}

bool IsLiveSbsWanted() {
    return g_req_live_sbs.load(std::memory_order_relaxed);
}

void RunStereoWorker(const Config& config) {
    g_config = config;
    g_req_swap.store(config.swap_eyes, std::memory_order_relaxed);
    g_swap.store(config.swap_eyes, std::memory_order_relaxed);
    g_pair_ipd_mm.store(static_cast<double>(config.ipd_mm), std::memory_order_relaxed);
    InitLiveControl();
    PollLiveControl();
    for (int attempt = 0; !g_rvas.ok.load(std::memory_order_acquire) && attempt < 40; ++attempt) {
        Sleep(250);
        ResolvePatternsForProfile(g_profile);
    }
    if (!g_rvas.ok.load(std::memory_order_acquire)) {
        Log("worker: Ruling-52 pattern verification did not pass; stereo takeover is off");
        return;
    }
    if (!config.enabled) {
        Log("worker: enabled=0 in ini; stereo takeover is off");
        return;
    }
    g_takeover_enabled.store(true, std::memory_order_release);

    bool f8_down = false, f9_down = false;
    bool patched_logged = false;
    const ULONGLONG start = GetTickCount64();
    ULONGLONG next_progress = start + kProgressEveryMs;
    ULONGLONG next_live_poll = start;
    for (;;) {
        TryPatchStereoDevice();
        Sleep(kPollMs);
        const ULONGLONG now = GetTickCount64();
        if (now >= next_live_poll) {
            PollLiveControl();
            next_live_poll = now + kLiveControlPollMs;
        }
        const bool f8 = (GetAsyncKeyState(VK_F8) & 0x8000) != 0;
        const bool f9 = (GetAsyncKeyState(VK_F9) & 0x8000) != 0;
        if (f8 && !f8_down) {
            const bool swap = !g_req_swap.load();
            g_req_swap.store(swap);
            Log("hotkey F8: swap_eyes=%d", swap ? 1 : 0);
        }
        if (f9 && !f9_down) {
            const bool bypass = !g_req_bypass.load();
            g_req_bypass.store(bypass);
            SetStereoActive(!bypass && g_req_live_sbs.load(std::memory_order_relaxed) &&
                            IsFullSbsSwapchainActive());
            Log("hotkey F9: bypass=%d", bypass ? 1 : 0);
        }
        f8_down = f8;
        f9_down = f9;

        if (!patched_logged) {
            if (g_patched_device.load(std::memory_order_acquire) != nullptr) {
                patched_logged = true;
                Log("worker: stereo device active %llu ms after worker start",
                    static_cast<unsigned long long>(now - start));
            } else if (now >= next_progress) {
                Log("worker: waiting for GEngine->StereoRenderingDevice after %llu s (GEngine=%p; "
                    "launch requires -emulatestereo)",
                    static_cast<unsigned long long>((now - start) / 1000ULL),
                    LoadPtr(g_base + g_rvas.g_engine));
                next_progress += kProgressEveryMs;
            }
        }
    }
}

}  // namespace ue5sbs
