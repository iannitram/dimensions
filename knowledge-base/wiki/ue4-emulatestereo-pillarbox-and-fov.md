# Unreal Engine 4.26 / 4.27 `-emulatestereo` Full-SBS: Live FOV, Telephoto Comfort, & `16:9` Pillarbox Fix

Reusable patterns verified in `games/ue4-sbs/` (`route: ue4-sbs`) across Unreal Engine 4.26 and 4.27 Shipping builds (32-bit `float` `FVector` / `FRotator` / `FMatrix`, `D3D11RHI` and `D3D12RHI`) launched with `-emulatestereo -windowed -ResX=3840 -ResY=1080`.

## 1. `UEngine::StereoRenderingDevice` vs. `XRSystem` Offset & Unique `GEngine` Accessor

In UE 4.26 and 4.27, `TSharedPtr<IStereoRendering> StereoRenderingDevice` (`16` bytes: `{Object*, FReferenceControllerBase*}`) sits `0x10` bytes **before** `TSharedPtr<IXRTrackingSystem> XRSystem`:

- **UE 4.26:** `StereoRenderingDevice` = `GEngine + 0xb10` (`RefCtrl*` at `+0xb18`), `XRSystem` = `+0xb20`.
- **UE 4.27:** `StereoRenderingDevice` = `GEngine + 0xaf8` (`RefCtrl*` at `+0xb00`), `XRSystem` = `+0xb08`.

Across Shipping builds, the 29-byte `GetRenderTargetManager` accessor matches uniquely (`count == 1`) in `.text` and resolves `GEngine` directly via RIP-relative displacement without touching `XRSystem`:

```text
48 8B 05 ?? ?? ?? ?? 48 8B 88 <off32> 48 85 C9 74 07 48 8B 01 48 FF 60 78 33 C0 C3
```

## 2. Zero-Trampoline Live `FMinimalViewInfo.FOV` Capture in Slot 19 (`CalculateStereoViewOffset`)

In UE 4.26 / 4.27:
- `EStereoscopicPass` passes `0` (`eSSP_FULL`), `1` (`eSSP_LEFT_EYE`), and `2` (`eSSP_RIGHT_EYE`).
- `FFakeStereoRendering` has a 28-slot vtable (`AdjustViewRect` = slot 16 `+0x80`, `CalculateStereoViewOffset` = slot 19 `+0x98`, `GetStereoProjectionMatrix` = slot 20 `+0xa0`) and initializes `[this+0x8] = 100.0f` (FOV), `[this+0xc] = 640`, `[this+0x10] = 480`, `[this+0x14] = 2`.
- `ULocalPlayer::GetProjectionData` copies `ViewInfo.Location` into `OutProjectionData.ViewOrigin` on the stack (`view_location` argument), so `view_rotation - view_location` is a stack frame delta (e.g. `268` or `396` bytes) rather than `0x0c`. However, `view_rotation` (`r8`) still points directly to `FMinimalViewInfo::Rotation` (`ViewInfo + 0x0c`).
- Because `OutProjectionData.ViewOrigin` was just copied from `ViewInfo.Location` (`ViewInfo + 0x00`), checking `(view_rotation - 3)[0..2] == view_location[0..2]` (within `1e-3f`) at the entry of `HookCalculateStereoViewOffset` deterministically verifies that `view_rotation` lies inside `FMinimalViewInfo` with zero `.text` hooks and zero return-address checks, allowing `float FOV` to be read directly at `view_rotation + 3` (`view_rotation + 0x0c` == `ViewInfo + 0x18`).

## 3. Telephoto / `CineCameraActor` Far-Plane Divergence Ceiling Clamp

Under reversed-Z asymmetric frustum convergence (`M[2][0] = sign * M[0][0] * (0.5 * ipd_m) / convergence_m`), far-plane (`z -> inf`) uncrossed screen disparity across a `1920 px` eye is `1920 * |M[2][0]|`. When a title switches from a `90 deg` gameplay camera (`M[0][0] = 1.0`) to a `40..50 deg` `CineCameraActor` or diorama lens (`M[0][0] = 2.1..2.75`), an unclamped `M[2][0]` doubles or triples far-plane divergence past the `1.0 deg` (`33.68 px`) human comfort ceiling.

Clamping `|M[2][0]| <= 0.0128f` (`24.58 px`, `0.73 deg`) inside `EditProjection` keeps telephoto and scope views inside the `< 0.75 deg` comfortable zone while leaving normal `>= 80 deg` gameplay frustums completely untouched.

## 4. Eliminating `960x1080` Per-Eye Pillarboxing in `16:9`-Constrained UE4 Titles

Titles that author `16:9`-only cameras and UI (such as HD-2D games) exhibit two stacked `960x1080` (`[480..1440]` and `[2400..3360]`) pillarbox artifacts on a `3840x1080` (`32:9`) Full-SBS window:

1. **3D Camera Constraint (`FMinimalViewInfo::bConstrainAspectRatio`):**
   - Inside `FMinimalViewInfo`, `float AspectRatio` (`1.7778f`) sits at `ViewInfo + 0x2c` (`view_rotation + 0x20`) and `uint32 bConstrainAspectRatio : 1` (bit 0) sits at `ViewInfo + 0x30` (`view_rotation + 0x24`).
   - Clearing bit 0 inside `HookCalculateStereoViewOffset` when `IsFullSbsSwapchain(3840, 1080)` and `AspectRatio in [1.2, 2.5]` stops UE4 from halving each `1920x1080` eye to `960x1080`.
2. **2D Slate/UMG `[960..2880]` Canvas + Opaque Black Pillarbox Quads:**
   - Slate binds a full `0..3840` viewport (`is_full_vp == true`), places all `16:9` UI widgets in vertex coordinates `x in [960..2880]`, and draws two opaque black pillarbox quads at `[0..960]` and `[2880..3840]`.
   - Naively halving the viewport (`TopLeftX = 0, Width = 1920` and `TopLeftX = 1920, Width = 1920`) squishes the UI to `960 px` and paints the black bars over `[0..480]` and `[1440..1920]` of each eye's 3D scene.
   - Instead, shifting the full-width `3840x1080` viewport by `-w/4` for Eye 0 (`TopLeftX = -960, Width = 3840`, `scissor = [0..1920]`) and `+w/4` for Eye 1 (`TopLeftX = +960, Width = 3840`, `scissor = [1920..3840]`) — while binding a cached `ScissorEnable = TRUE` `ID3D11RasterizerState` clone in D3D11 — maps `[960..2880]` to exact `[0..1920]` and `[1920..3840]` (`16:9`) in both eyes and hardware-clips both black pillarbox quads completely out.
