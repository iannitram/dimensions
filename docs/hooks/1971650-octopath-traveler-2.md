# OCTOPATH TRAVELER II: hook-point map

The hook-point research step for OCTOPATH TRAVELER II (`steam:1971650`, Unreal Engine 4.27, Direct3D 11 / Direct3D 12), ruling 52. The `dxgi.dll` proxy in [`games/ue4-sbs/`](../../games/ue4-sbs/README.md) works from this table. When launched with `-emulatestereo -windowed -ResX=3840 -ResY=1080`, Unreal Engine 4.27 creates its built-in `FFakeStereoRendering` device and renders two real `1920x1080` HD-2D views per frame side by side; the proxy swaps the device's vptr to a 28-slot data copy overriding `CalculateStereoViewOffset` and `GetStereoProjectionMatrix`, and replays full-width Slate/UMG HUD draws per eye. No alternate-eye rendering (ruling 78).

| Item | Value |
|---|---|
| Exe | `Octopath_Traveler2-Win64-Shipping.exe` (`Octopath_Traveler2/Binaries/Win64`), 88,416,016 bytes |
| SHA-256 | `409648e864ceec5ca0e57a493b39d808b54bef1e183c674f7f40cededacfdbcf` |
| File version | `1.0.0.0` (PE version resource) |
| Store build | Steam build id 13399590 (manifest 1880363709147535524) |
| PE header | TimeDateStamp `0x65c1bc60`, SizeOfImage `0x5a1f000`, CheckSum `0x5453ccc`; image base `0x140000000` |
| Engine | Unreal Engine 4.27 (Shipping, 32-bit float `FVector` / `FRotator` / `FMatrix`; `D3D11RHI` and `D3D12RHI`) |

**Runtime Ruling-52 pattern scanning:** `games/ue4-sbs/src/stereo_device.cpp` scans `.text` at startup for all five masked patterns below (requiring `count == 1` for every pattern), resolves `GEngine` (`0x51cbd78`) and `FFakeStereoRendering`'s 28-slot vtable (`0x448ba98`) via RIP-relative displacements, verifies live vtable slots 16, 19, and 20 against the pattern-resolved RVAs, and fails flat without patching on any mismatch. Zero `.text` instructions are modified and zero `PAGE_EXECUTE_READWRITE` pages are allocated.

| Hook | Use | RVA / offset | Pattern (matches in `.text`) | How found | Status |
|---|---|---|---|---|---|
| `GEngine` (global `UEngine*`) | where `StereoRenderingDevice` lives | `0x51cbd78` (`.data`) | `48 8B 05 ?? ?? ?? ?? 48 8B 88 F8 0A 00 00 48 85 C9 74 07 48 8B 01 48 FF 60 78 33 C0 C3` at `0x2f54670` (1); the `??` after `48 8B 05` resolves to `0x51cbd78` | `GetRenderTargetManager` accessor reading `GEngine->StereoRenderingDevice` at `+0xaf8` and tail-calling slot 15 (`+0x78`) | verified (static) |
| `UEngine::StereoRenderingDevice` | `TSharedPtr<IStereoRendering>`: object at `+0xaf8`, reference controller at `+0xb00` | `GEngine + 0xaf8` / `+0xb00` | same pattern as above (`48 8B 88 F8 0A 00 00`) | Stereo checks in `ULocalPlayer` (`0x2eeff60..0x2ef007b`) read `GEngine + 0xaf8`; `XRSystem` sits at `+0xb08` | verified (static) |
| `FFakeStereoRendering` ctor / vtable | resolves 28-slot vtable `0x448ba98` via RIP-relative `lea rax, [rip+disp]` at `0x2f9ca10` | ctor `0x2f9c9f0`, vtable load `0x2f9ca10` -> vtable `0x448ba98` | `48 8D 05 ?? ?? ?? ?? 48 89 01 33 DB 65 48 8B 04 25 58 00 00 00 48 8B F9 C7 41 08 00 00 C8 42 C7 41 0C 80 02 00 00` (1) | Initializes `[rcx]` = `0x448ba98`, `[rcx+0x8]` = `100.0f`, `[rcx+0xc]` = `640`, `[rcx+0x10]` = `480`, `[rcx+0x14]` = `2` | verified (static) |
| Slots 1 & 2, `IsStereoEnabled` / `IsStereoEnabledOnNextFrame` (`vtbl+0x08`, `vtbl+0x10`) | Ruling 80 2D-standby gate in `.bss` vtable copy (returns `false` while `sbs=0` or swapchain is `16:9` flat so UE4 renders 1 native view, and `true` on `3840x1080` Full-SBS) | `0x448ba98 + 0x08` / `+ 0x10` | `B0 01 C3` (`mov al, 1; ret`) or `48 8B 01 48 FF 60 08` (`jmp [vtbl+0x08]`) at live `vtable[1]` / `vtable[2]` | Verified against `IStereoRendering` slot 1 (`+0x08`) and slot 2 (`+0x10`) prologues in `.text` before replacing in `.bss` copy | verified (static) |
| Slot 16, `AdjustViewRect` (`vtbl+0x80`) | cross-check of 28-slot `IStereoRendering` vtable layout | `0x2f9f540` | `48 89 5C 24 08 57 48 83 EC 20 48 8B 5C 24 50 44 8B CA 33 D2 49 8B F8 8B 03 F7 71 14 41 8B D1 89 03 48 8B 01 FF 50 30` (1) | Vtable slot 16 at `0x448ba98 + 0x80` | verified (static) |
| Slot 19, `CalculateStereoViewOffset` (`vtbl+0x98`) | per-eye camera offset (`EStereoscopicPass`: `1` = left, `2` = right) and live `FMinimalViewInfo.FOV` capture | `0x2fa0c80` | `48 83 EC 78 85 D2 0F 84 ?? ?? ?? ?? 0F 29 74 24 60 0F 29 7C 24 50 44 0F 29 44 24 40 44 0F 29 4C 24 30 83 FA 01 75 0B` (1) | Vtable slot 19 at `0x448ba98 + 0x98` | verified (static) |
| Slot 20, `GetStereoProjectionMatrix` (`vtbl+0xa0`) | per-eye `16:9` reversed-Z projection (`M[0][0]`, `M[1][1]`) and off-axis convergence shift `M[2][0]` | `0x2fabda0` | `48 89 5C 24 08 57 48 83 EC 30 F3 0F 10 41 08 48 8B FA F3 0F 59 05 ?? ?? ?? ?? 48 8B D9 0F 29 74 24 20 F3 0F 10 35 ?? ?? ?? ??` (1) | Vtable slot 20 at `0x448ba98 + 0xa0` | verified (static) |
