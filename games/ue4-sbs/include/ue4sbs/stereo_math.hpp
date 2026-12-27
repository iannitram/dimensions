// SPDX-License-Identifier: GPL-3.0-only
// Flat to 3D — Unreal Engine 4.26/4.27 `-emulatestereo` Full-SBS stereo math.
//
// Pure header-only C++20 math with zero Windows headers so `tools/re/test_ue4_sbs.py` builds and
// runs it on the Linux host. UE4 pre-LWC conventions: `FRotator`, `FVector`, and `FMatrix` use
// 32-bit `float`; `EStereoscopicPass` passes `0` for mono (`eSSP_FULL`), `1` for left eye
// (`eSSP_LEFT_EYE`), and `2` for right eye (`eSSP_RIGHT_EYE`).

#pragma once

#include <algorithm>
#include <cmath>
#include <cstdint>

namespace ue4sbs::math {

struct Rotator {
    float pitch = 0.0f;
    float yaw = 0.0f;
    float roll = 0.0f;
};

struct Vec3 {
    float x = 0.0f;
    float y = 0.0f;
    float z = 0.0f;
};

inline constexpr float kPi = 3.14159265358979323846f;
inline constexpr float kMinGameFovDeg = 18.0f;
inline constexpr float kMaxGameFovDeg = 165.0f;
// Caps far-plane (`z -> inf`) uncrossed screen disparity `1920 * |M[2][0]|` at `24.58 px`
// (`0.73 deg`, inside the `< 0.75 deg` comfortable zone below the `33.68 px` / `1.0 deg` ceiling)
// during telephoto zooms (`CineCameraActor`, scopes) while leaving normal gameplay FOVs (`>= 80 deg`)
// untouched.
inline constexpr float kMaxFarShiftM20 = 0.0128f;

// Ruling 79 / SPEC M41 live depth slider bounds.
inline constexpr int kDepthMin = 0;
inline constexpr int kDepthMax = 100;
inline constexpr int kDepthDefault = 64;

inline float DepthToIpdMm(int depth, float base_ipd_mm = 64.0f) noexcept {
    if (depth <= kDepthMin) return 0.0f;
    if (depth > kDepthMax) depth = kDepthMax;
    const float scale = static_cast<float>(depth) / static_cast<float>(kDepthDefault);
    return base_ipd_mm * scale;
}

inline bool IsFullSbsSwapchain(unsigned width, unsigned height) noexcept {
    return width >= 3000U && height >= 720U && width >= height * 3U;
}

// UE4 `EStereoscopicPass`: `1 = eSSP_LEFT_EYE` (-1), `2 = eSSP_RIGHT_EYE` (+1), `0 = eSSP_FULL` (0).
inline int EyeSign(std::int32_t stereo_pass, bool swap) noexcept {
    if (stereo_pass != 1 && stereo_pass != 2) return 0;
    const int sign = (stereo_pass == 1) ? -1 : 1;
    return swap ? -sign : sign;
}

inline int EyeSlotIndex(std::int32_t stereo_pass) noexcept {
    if (stereo_pass == 1) return 0;
    if (stereo_pass == 2) return 1;
    return -1;
}

// Camera right axis (`FRotationMatrix` row 1, `+Y` in UE4 left-handed Z-up world space).
inline Vec3 RightAxis(const Rotator& r) noexcept {
    const float p = r.pitch * kPi / 180.0f;
    const float y = r.yaw * kPi / 180.0f;
    const float ro = r.roll * kPi / 180.0f;
    const float sp = std::sin(p), cp = std::cos(p);
    const float sy = std::sin(y), cy = std::cos(y);
    const float sr = std::sin(ro), cr = std::cos(ro);
    return Vec3{sr * sp * cy - cr * sy, sr * sp * sy + cr * cy, -sr * cp};
}

// World-space lateral camera offset for one stereo eye: `RightAxis(rot) * (sign * 0.5 * ipd_uu)`.
inline Vec3 EyeOffset(const Rotator& rot, int eye_sign, float ipd_mm,
                      float world_to_meters) noexcept {
    const float wtm = (std::isfinite(world_to_meters) && world_to_meters > 1.0f) ? world_to_meters
                                                                                 : 100.0f;
    const float half_uu = 0.5f * (ipd_mm / 1000.0f) * wtm * static_cast<float>(eye_sign);
    const Vec3 right = RightAxis(rot);
    return Vec3{right.x * half_uu, right.y * half_uu, right.z * half_uu};
}

inline bool IsUsableGameFov(float fov_deg) noexcept {
    return std::isfinite(fov_deg) && fov_deg >= kMinGameFovDeg && fov_deg <= kMaxGameFovDeg;
}

struct ProjectionEdit {
    float m00;
    float m11;
    float m20;
    bool fov_applied;
};

// Edits the 4x4 float matrix `FFakeStereoRendering::GetStereoProjectionMatrix` wrote:
// (a) replaces stock `640x480` (`4:3`) aspect and `100 deg` FOV with per-eye `eye_aspect` (`16:9`
//     on `3840x1080` Full-SBS) and live `game_fov_deg` (or `fallback_fov_deg` if non-NaN);
// (b) writes asymmetric frustum convergence `M[2][0] = sign * M[0][0] * (ipd / 2) / convergence_m`
//     so objects at `convergence_m` fuse at zero pixel disparity while keeping cameras parallel.
inline ProjectionEdit EditProjection(float* m, int eye_sign, float game_fov_deg,
                                     float fallback_fov_deg, float eye_aspect, float ipd_mm,
                                     float convergence_m) noexcept {
    const float aspect = (std::isfinite(eye_aspect) && eye_aspect > 0.5f && eye_aspect < 4.0f)
                             ? eye_aspect
                             : (16.0f / 9.0f);
    ProjectionEdit out{m[0], m[5], m[8], false};
    float chosen_fov = game_fov_deg;
    bool from_game = IsUsableGameFov(chosen_fov);
    if (!from_game && IsUsableGameFov(fallback_fov_deg)) {
        chosen_fov = fallback_fov_deg;
    }
    if (IsUsableGameFov(chosen_fov)) {
        const float t = std::max(std::tan(0.5f * chosen_fov * kPi / 180.0f), 1.0e-4f);
        const float m00 = 1.0f / t;
        m[0] = m00;
        m[5] = m00 * aspect;
        out.fov_applied = from_game;
    } else if (m[0] != 0.0f) {
        m[5] = m[0] * aspect;
    }
    if (convergence_m > 0.0f) {
        const float raw_m20 =
            static_cast<float>(eye_sign) * m[0] * (0.5f * ipd_mm / 1000.0f) / convergence_m;
        m[8] = std::clamp(raw_m20, -kMaxFarShiftM20, kMaxFarShiftM20);
    } else {
        m[8] = 0.0f;
    }
    out.m00 = m[0];
    out.m11 = m[5];
    out.m20 = m[8];
    return out;
}

}  // namespace ue4sbs::math
