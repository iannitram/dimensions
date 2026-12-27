// SPDX-License-Identifier: GPL-3.0-only
// Flat to 3D — Unreal Engine 5.2-5.4+ `-emulatestereo` LWC Full-SBS stereo math.
//
// Pure header-only C++20 math with zero Windows headers so `tools/re/test_ue5_sbs.py` builds and
// runs it on the Linux host. UE5 LWC conventions: `FRotator`, `FVector`, and `FMatrix` use 64-bit
// `double`; `ViewIndex` passes `-1` for mono, `0` for left eye, and `1` for right eye.

#pragma once

#include <algorithm>
#include <cmath>
#include <cstdint>

namespace ue5sbs::math {

struct Rotator {
    double pitch = 0.0;
    double yaw = 0.0;
    double roll = 0.0;
};

struct Vec3 {
    double x = 0.0;
    double y = 0.0;
    double z = 0.0;
};

inline constexpr double kPi = 3.14159265358979323846;
inline constexpr double kMinGameFovDeg = 18.0;
inline constexpr double kMaxGameFovDeg = 165.0;
// Caps far-plane (`z -> inf`) uncrossed screen disparity `1920 * |M[2][0]|` at `24.58 px`
// (`0.73 deg`, below the `33.68 px` / `1.0 deg` ceiling) during zoomed cameras.
inline constexpr double kMaxFarShiftM20 = 0.0128;

// Ruling 79 / SPEC M41 live depth slider bounds.
inline constexpr int kDepthMin = 0;
inline constexpr int kDepthMax = 100;
inline constexpr int kDepthDefault = 64;

inline double DepthToIpdMm(int depth, double base_ipd_mm = 64.0) noexcept {
    if (depth <= kDepthMin) return 0.0;
    if (depth > kDepthMax) depth = kDepthMax;
    const double scale = static_cast<double>(depth) / static_cast<double>(kDepthDefault);
    return base_ipd_mm * scale;
}

inline bool IsFullSbsSwapchain(unsigned width, unsigned height) noexcept {
    return width >= 3000U && height >= 720U && width >= height * 3U;
}

// UE5 0-based `ViewIndex`: `0` = left eye (-1), `1` = right eye (+1), `-1` / other = mono (0).
inline int EyeSign(std::int32_t view_index, bool swap) noexcept {
    if (view_index != 0 && view_index != 1) return 0;
    const int sign = (view_index == 0) ? -1 : 1;
    return swap ? -sign : sign;
}

inline int EyeSlotIndex(std::int32_t view_index) noexcept {
    if (view_index == 0) return 0;
    if (view_index == 1) return 1;
    return -1;
}

// Camera right axis (`FRotationMatrix` row 1, `+Y` in UE5 left-handed Z-up world space).
inline Vec3 RightAxis(const Rotator& r) noexcept {
    const double p = r.pitch * kPi / 180.0;
    const double y = r.yaw * kPi / 180.0;
    const double ro = r.roll * kPi / 180.0;
    const double sp = std::sin(p), cp = std::cos(p);
    const double sy = std::sin(y), cy = std::cos(y);
    const double sr = std::sin(ro), cr = std::cos(ro);
    return Vec3{sr * sp * cy - cr * sy, sr * sp * sy + cr * cy, -sr * cp};
}

// World-space lateral camera offset for one stereo eye: `RightAxis(rot) * (sign * 0.5 * ipd_uu)`.
inline Vec3 EyeOffset(const Rotator& rot, int eye_sign, double ipd_mm,
                      double world_to_meters) noexcept {
    const double wtm =
        (std::isfinite(world_to_meters) && world_to_meters > 1.0) ? world_to_meters : 100.0;
    const double half_uu = 0.5 * (ipd_mm / 1000.0) * wtm * static_cast<double>(eye_sign);
    const Vec3 right = RightAxis(rot);
    return Vec3{right.x * half_uu, right.y * half_uu, right.z * half_uu};
}

inline bool IsUsableGameFov(double fov_deg) noexcept {
    return std::isfinite(fov_deg) && fov_deg >= kMinGameFovDeg && fov_deg <= kMaxGameFovDeg;
}

struct ProjectionEdit {
    double m00;
    double m11;
    double m20;
    bool fov_applied;
};

// Edits the 4x4 LWC `double` matrix `FFakeStereoRenderingDevice::GetStereoProjectionMatrix` wrote:
// (a) replaces stock `640x480` (`4:3` in UE 5.2) aspect and default FOV with per-eye `eye_aspect`
//     (`16:9` on `3840x1080` Full-SBS) and live `game_fov_deg` (or `fallback_fov_deg` if non-NaN);
// (b) writes asymmetric frustum convergence `M[2][0] = sign * M[0][0] * (ipd / 2) / convergence_m`
//     clamped to `+-kMaxFarShiftM20`.
inline ProjectionEdit EditProjection(double* m, int eye_sign, double game_fov_deg,
                                     double fallback_fov_deg, double eye_aspect, double ipd_mm,
                                     double convergence_m) noexcept {
    const double aspect = (std::isfinite(eye_aspect) && eye_aspect > 0.5 && eye_aspect < 4.0)
                              ? eye_aspect
                              : (16.0 / 9.0);
    ProjectionEdit out{m[0], m[5], m[8], false};
    double chosen_fov = game_fov_deg;
    const bool from_game = IsUsableGameFov(chosen_fov);
    if (!from_game && IsUsableGameFov(fallback_fov_deg)) {
        chosen_fov = fallback_fov_deg;
    }
    if (IsUsableGameFov(chosen_fov)) {
        const double t = std::max(std::tan(0.5 * chosen_fov * kPi / 180.0), 1.0e-4);
        const double m00 = 1.0 / t;
        m[0] = m00;
        m[5] = m00 * aspect;
        out.fov_applied = from_game;
    } else if (m[0] != 0.0) {
        m[5] = m[0] * aspect;
    }
    if (convergence_m > 0.0) {
        const double raw_m20 =
            static_cast<double>(eye_sign) * m[0] * (0.5 * ipd_mm / 1000.0) / convergence_m;
        m[8] = std::clamp(raw_m20, -kMaxFarShiftM20, kMaxFarShiftM20);
    } else {
        m[8] = 0.0;
    }
    out.m00 = m[0];
    out.m11 = m[5];
    out.m20 = m[8];
    return out;
}

}  // namespace ue5sbs::math
