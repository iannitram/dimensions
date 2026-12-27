# UE5 `-emulatestereo` Full-SBS proxy (`route: ue5-sbs`)

Unified Windows x64 `dxgi.dll` stereo proxy for Unreal Engine 5 (LWC `double` `FVector` / `FRotator` / `FMatrix`) Shipping titles whose `FFakeStereoRenderingDevice` class is compiled into the game executable:

- **Frostpunk 2** (`steam:1601580`, UE `5.4.3.0`, [`docs/hooks/1601580-frostpunk-2.md`](../../docs/hooks/1601580-frostpunk-2.md))
- **Garden Life: A Cozy Simulator** (`steam:1915380`, UE `5.2.0.0`, [`docs/hooks/1915380-garden-life.md`](../../docs/hooks/1915380-garden-life.md))

## Architecture

1. **True same-frame two-camera rendering (Ruling 78):** Launching with `-emulatestereo -windowed -ResX=3840 -ResY=1080` instructs UE5's `UEngine::InitializeHMDDevice` to instantiate `FFakeStereoRenderingDevice` (`GEngine->StereoRenderingDevice`) and submit two real `1920x1080` scene views (`ViewIndex = 0` left, `ViewIndex = 1` right) in every frame. Zero alternate-eye rendering, zero single-view depth-buffer reprojection, and zero head-steering (Ruling 67).
2. **Data-only vtable copy (Ruling 52, zero `.text` writes):** At startup the worker thread matches the running executable basename against `facts::kProfiles`, scans `.text` for all five Ruling-52 unique masked byte patterns (`count == 1`), verifies the live `FFakeStereoRenderingDevice` vtable slots (`8 = AdjustViewRect`, `11 = CalculateStereoViewOffset`, `12 = GetStereoProjectionMatrix`), takes a thread-safe shared reference on `FReferenceControllerBase`, and atomically swaps `object->vptr` to a 1-copy vtable in `.data` (with 250 ms retry tolerance for `.bind` SteamStub executables).
3. **100% live `FMinimalViewInfo.FOV` & pillarbox unconstrain without `.text` hooks:** At entry to `CalculateStereoViewOffset` (slot 11), `ULocalPlayer::GetProjectionData` passes `view_rotation = &ViewInfo.Rotation` (`ViewInfo + 0x18`) while copying `ViewInfo.Location` (`ViewInfo + 0x00`) into a stack local `view_location`. Comparing the three `double` values `(view_rotation - 3)[0..2] == view_location[0..2]` identifies `GetProjectionData` calls with zero `.text` detours, reads `float FOV` at `view_rotation + 0x18` (`ViewInfo + 0x30`), and clears `bConstrainAspectRatio` bit 0 on `16:9` constrained cameras so each `1920x1080` eye fills edge-to-edge without inner pillarboxing.
4. **LWC `double[16]` asymmetric frustum convergence & `16:9` eye-aspect override:** Slot 12 (`GetStereoProjectionMatrix`) overrides stock UE 5.2 `640x480` (`4:3`) aspect ratios with the live per-eye swapchain aspect (`16:9` on `3840x1080`), rebuilds `M[0][0] = 1 / tan(FOV / 2)` and `M[1][1] = M[0][0] * (W_eye / H_eye)`, and applies parallel-camera off-axis convergence `M[2][0]` clamped to `+-0.0128` (`<= 0.73 deg` far-plane disparity during telephoto zooms).
5. **D3D12 + D3D11 per-eye `16:9` HUD replay & live M41 control (Ruling 79):** `ui_sbs.cpp` intercepts backbuffer UI draws and replays them into both `[0..1920)` and `[1920..3840)` eye viewports at `0 px` disparity, while the worker polls `FLAT3D_LIVE_CONTROL` (`flat3d-live 1`) for live depth, convergence, and 2D/3D toggles without restarting.

## Build and test

```bash
tools/build-win.sh --ue5-sbs --install
python3 tools/re/test_ue5_sbs.py
```
