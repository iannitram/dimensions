// SPDX-License-Identifier: GPL-3.0-only
// Flat to 3D — Mafia: The Old Country (`steam:1941540`) pure stereo math, live-control, and
// swapchain policy helpers (#500, #534). Header-only and OS-independent for host testing.
#pragma once

#include <algorithm>
#include <cmath>
#include <cstdint>
#include <cstdlib>
#include <cstring>
#include <string>

namespace mafia::math {

constexpr float kDefaultBaseIpdMm = 64.0f;
constexpr float kMinIpdMm = 0.0f;
constexpr float kMaxIpdMm = 200.0f;
constexpr int kDepthDefault = 64;
constexpr int kDepthMin = 0;
constexpr int kDepthMax = 100;
constexpr float kMinFovDeg = 20.0f;
constexpr float kMaxFovDeg = 150.0f;
constexpr float kMinConvergenceM = 0.3f;
constexpr float kMaxConvergenceM = 100.0f;
constexpr std::uint32_t kNativeSbsWidth = 3840;
constexpr std::uint32_t kNativeSbsHeight = 1080;

struct LiveControl {
    bool has_file = false;
    bool stereo_3d = true;
    bool sbs = true;
    int depth = kDepthDefault;
};

struct ProjectionEdit {
    double m00 = 1.0;
    double m11 = 1.0;
    double m20 = 0.0;
    bool fov_applied = false;
};

// Returns -1 for the left eye, +1 for the right eye, or 0 for non-stereo view indices.
inline int EyeSign(int view_index, bool swap_eyes) noexcept {
    if (view_index == 0) return swap_eyes ? 1 : -1;
    if (view_index == 1) return swap_eyes ? -1 : 1;
    return 0;
}

// Accepts native 3840x1080 and Xwayland fractional-scaled 32:9 Full-SBS swapchains
// (4800x1350, 5760x1620, 7680x2160) while rejecting 16:9 / 16:10 / Half-SBS sizes.
inline bool IsFullSbsSwapchain(std::uint32_t width, std::uint32_t height) noexcept {
    if (width < 3000 || height < 900) return false;
    const std::int64_t lhs = static_cast<std::int64_t>(width) * 9;
    const std::int64_t rhs = static_cast<std::int64_t>(height) * 32;
    const std::int64_t diff = lhs >= rhs ? (lhs - rhs) : (rhs - lhs);
    return diff <= 64;
}

// Returns UE5 r.SecondaryScreenPercentage.GameViewport needed to keep internal shading at
// the physical 3840x1080 pixel budget when Xwayland inflates the HWND (e.g. 5760x1620 -> 66.67%).
// Returns 100.0f on native 3840x1080 or non-Full-SBS sizes.
inline float SecondaryScreenPctForSwapchain(std::uint32_t width, std::uint32_t height) noexcept {
    if (!IsFullSbsSwapchain(width, height) || width <= kNativeSbsWidth) return 100.0f;
    const float pct = (static_cast<float>(kNativeSbsWidth) * 100.0f) / static_cast<float>(width);
    return std::clamp(pct, 50.0f, 100.0f);
}

// Computes live IPD in millimetres under Ruling 79 / SPEC M41:
//   depth=64 preserves base_ipd_mm (64 mm -> 64 mm, NOT 40.96 mm).
//   Returns 0.0 mm when flat/2D, sbs=0, or depth=0.
inline float EffectiveIpdMm(float base_ipd_mm, int depth, bool stereo_3d, bool sbs) noexcept {
    if (!stereo_3d || !sbs || depth <= 0) return 0.0f;
    const float clamped_base = std::clamp(base_ipd_mm, kMinIpdMm, kMaxIpdMm);
    const int clamped_depth = std::clamp(depth, kDepthMin, kDepthMax);
    const float scaled = clamped_base * (static_cast<float>(clamped_depth) / static_cast<float>(kDepthDefault));
    return std::clamp(scaled, kMinIpdMm, kMaxIpdMm);
}

// Edits UE5's row-major double[16] projection matrix in place for live FOV and off-axis convergence.
// When flat_2d is true (or convergence_m <= 0 or eye_offset_m <= 0), m[8] is explicitly cleared to 0.0
// while still applying the live camera FOV so F9 / stereo-3d=0 produces a clean flat centre view.
inline ProjectionEdit EditProjection(double* m, int sign, double fov_deg,
                                     double eye_offset_m, double convergence_m,
                                     bool flat_2d) noexcept {
    ProjectionEdit out{};
    if (!m) return out;
    out.m00 = m[0];
    out.m11 = m[5];
    if (std::isfinite(fov_deg) && fov_deg >= kMinFovDeg && fov_deg <= kMaxFovDeg &&
        std::fabs(m[0]) > 1e-6 && std::fabs(m[5]) > 1e-6) {
        constexpr double kPi = 3.14159265358979323846;
        const double aspect = m[5] / m[0];
        const double new_m00 = 1.0 / std::tan((fov_deg * 0.5) * (kPi / 180.0));
        m[0] = new_m00;
        m[5] = new_m00 * aspect;
        out.m00 = m[0];
        out.m11 = m[5];
        out.fov_applied = true;
    }
    if (!flat_2d && sign != 0 && std::isfinite(eye_offset_m) && eye_offset_m > 0.0 &&
        std::isfinite(convergence_m) && convergence_m >= kMinConvergenceM &&
        convergence_m <= kMaxConvergenceM) {
        m[8] = static_cast<double>(sign) * m[0] * eye_offset_m / convergence_m;
    } else {
        m[8] = 0.0;
    }
    out.m20 = m[8];
    return out;
}

// Parses SPEC M41 FLAT3D_LIVE_CONTROL text (`stereo-3d=0|1`, `sbs=0|1`, `depth=0..100`).
inline LiveControl ParseLiveControlText(const std::string& text) {
    LiveControl lc{};
    lc.has_file = true;
    std::size_t pos = 0;
    while (pos < text.size()) {
        std::size_t end = text.find('\n', pos);
        if (end == std::string::npos) end = text.size();
        std::string line = text.substr(pos, end - pos);
        pos = end + 1;
        while (!line.empty() && (line.back() == '\r' || line.back() == ' ' || line.back() == '\t')) {
            line.pop_back();
        }
        std::size_t start = 0;
        while (start < line.size() && (line[start] == ' ' || line[start] == '\t')) ++start;
        if (start >= line.size() || line[start] == '#' || line[start] == ';') continue;
        const std::size_t eq = line.find('=', start);
        if (eq == std::string::npos) continue;
        std::string k = line.substr(start, eq - start);
        std::string v = line.substr(eq + 1);
        while (!k.empty() && (k.back() == ' ' || k.back() == '\t')) k.pop_back();
        std::size_t vs = 0;
        while (vs < v.size() && (v[vs] == ' ' || v[vs] == '\t')) ++vs;
        v = v.substr(vs);
        if (k == "stereo-3d" || k == "stereo_3d" || k == "3d") {
            lc.stereo_3d = (v != "0" && v != "false" && v != "off" && v != "no");
        } else if (k == "sbs") {
            lc.sbs = (v != "0" && v != "false" && v != "off" && v != "no");
        } else if (k == "depth") {
            char* tail = nullptr;
            const long d = std::strtol(v.c_str(), &tail, 10);
            if (tail != v.c_str()) lc.depth = std::clamp(static_cast<int>(d), kDepthMin, kDepthMax);
        }
    }
    return lc;
}

// Evaluates deterministic S2 readiness (zero wall-clock guess alone).
inline bool IsEngineReadyForStereo(bool has_engine, bool has_viewport, bool full_sbs_swapchain,
                                   std::uint64_t real_presents, std::uint64_t post_vp_elapsed_ms,
                                   std::uint32_t stable_ticks,
                                   std::uint64_t min_presents = 600,
                                   std::uint64_t min_post_vp_ms = 10000,
                                   std::uint32_t min_stable_ticks = 30) noexcept {
    return has_engine && has_viewport && full_sbs_swapchain &&
           real_presents >= min_presents &&
           post_vp_elapsed_ms >= min_post_vp_ms &&
           stable_ticks >= min_stable_ticks;
}

}  // namespace mafia::math
