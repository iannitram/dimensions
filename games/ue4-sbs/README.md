# UE4 `-emulatestereo` Full-SBS `dxgi.dll` Proxy (`games/ue4-sbs`)

Cross-compiled Windows x64 `dxgi.dll` proxy for Unreal Engine 4.26 / 4.27 titles launched with `-emulatestereo -windowed -ResX=3840 -ResY=1080` (`route: ue4-sbs`, rulings 52, 66, 67, 74, 75, 77, 78, 79).

## How It Works

1. **Ruling-52 Runtime `.text` Pattern Verification (`src/stereo_device.cpp`):**
   - Matches the running executable basename against `ue4sbs::facts::kProfiles` (`include/ue4sbs/build_facts.hpp`).
   - Scans `.text` for all five masked patterns (`count == 1` required for each), resolving `GEngine` (`UEngine*` global) and `FFakeStereoRendering`'s 28-slot vtable via RIP-relative displacements without any hardcoded virtual addresses.
   - Fails flat (mono pass-through) if any pattern fails to match uniquely or if live vtable slots do not match.
2. **Data-Only Vtable Swap (Zero `.text` Patches, Zero RWX Pages):**
   - Once `UEngine::InitializeHMDDevice` creates `FFakeStereoRendering` (`GEngine->StereoRenderingDevice`), increments `FReferenceControllerBase::SharedReferenceCount`, updates the device's stock `640x480` per-eye dimensions to `1920x1080`, copies the 28-slot vtable into proxy-owned data memory, replaces slot 19 (`CalculateStereoViewOffset`) and slot 20 (`GetStereoProjectionMatrix`), and atomically swaps the object's vptr.
   - Captures live `FMinimalViewInfo.FOV` directly at the `CalculateStereoViewOffset` call site (`(char*)ViewRotation - (char*)ViewLocation == 0x0C` inside 32-bit float `FMinimalViewInfo`), rebuilds per-eye `16:9` reversed-Z projection (`M[0][0]`, `M[1][1]`), and applies symmetric `+-IPD/2` camera offsets and off-axis convergence shift `M[2][0]`.
3. **Dual-RHI (D3D12 + D3D11) Per-Eye `16:9` Slate/UMG HUD Replay (`src/ui_sbs.cpp`):**
   - Intercepts `IDXGISwapChain::Present` / `Present1` on `3840x1080` Full-SBS swapchains and hooks either the D3D12 command queue/command list (`ExecuteCommandLists`, `OMSetRenderTargets`, `RSSetViewports`, `RSSetScissorRects`, `DrawInstanced`, `DrawIndexedInstanced`) or the D3D11 immediate context (`OMSetRenderTargets`, `RSSetViewports`, `RSSetScissorRects`, `Draw`, `DrawIndexed`) depending on which RHI the game selects.
   - Replays full-width `3840x1080` backbuffer UI draws once into the left eye (`[0..1920]`) and once into the right eye (`[1920..3840]`) at zero screen disparity.
4. **Live Depth & Convergence Control (`M41`, Ruling 79):**
   - Polls `FLAT3D_LIVE_CONTROL` (`flat3d-live 1`, `depth=0..100` -> `0..100 mm` IPD, `convergence=m`) and `FLAT3D_LIVE_DEPTH` alongside `F8` (stereo toggle) and `F9` (eye swap).

## Supported Hook Maps

- [`docs/hooks/2138710-sifu.md`](../../docs/hooks/2138710-sifu.md) — *Sifu* (UE 4.26)
- [`docs/hooks/1971650-octopath-traveler-2.md`](../../docs/hooks/1971650-octopath-traveler-2.md) — *OCTOPATH TRAVELER II* (UE 4.27)
- [`docs/hooks/482400-system-shock.md`](../../docs/hooks/482400-system-shock.md) — *System Shock* (UE 4.27)
- [`docs/hooks/2149010-little-nightmares-enhanced.md`](../../docs/hooks/2149010-little-nightmares-enhanced.md) — *Little Nightmares Enhanced Edition* (UE 4.27)
- [`docs/hooks/695330-season.md`](../../docs/hooks/695330-season.md) — *SEASON: A letter to the future* (UE 4.27)
- [`docs/hooks/2272400-station-to-station.md`](../../docs/hooks/2272400-station-to-station.md) — *Station to Station* (UE 4.27)

## Build

```bash
tools/build-win.sh --ue4-sbs --install
```
