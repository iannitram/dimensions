# Little Nightmares Enhanced Edition: hook-point map

The hook-point research step for Little Nightmares Enhanced Edition (`steam:2149010`, Unreal Engine 4.27, Direct3D 11 / Direct3D 12), ruling 52. The `dxgi.dll` proxy in [`games/ue4-sbs/`](../../games/ue4-sbs/README.md) works from this table. When launched with `-emulatestereo -windowed -ResX=3840 -ResY=1080`, Unreal Engine 4.27 creates its built-in `FFakeStereoRendering` device and renders two real `1920x1080` diorama views per frame side by side; the proxy swaps the device's vptr to a 28-slot data copy overriding `CalculateStereoViewOffset` and `GetStereoProjectionMatrix`, and replays full-width Slate/UMG HUD draws per eye. No alternate-eye rendering (ruling 78).

| Item | Value |
|---|---|
| Exe | `Atlas-Win64-Shipping.exe` (`Atlas/Binaries/Win64`), 82,829,824 bytes |
| SHA-256 | `f7e42c865253a277fe754ef3646ae134cc367728f38baac42987e605514e3397` |
| File version | `1.0.0.0` (PE version resource) |
| Store build | Steam build id 19756066 (manifest 3370379334482300592) |
| PE header | TimeDateStamp `0x68ad801e`, SizeOfImage `0x51ae000`, CheckSum `0x4f009d8`; image base `0x140000000` |
| Engine | Unreal Engine 4.27 (Shipping, custom `UEngine` offset `+0xb08`, 32-bit float `FVector` / `FRotator` / `FMatrix`; `D3D11RHI` and `D3D12RHI`) |

**Runtime Ruling-52 pattern scanning:** `games/ue4-sbs/src/stereo_device.cpp` scans `.text` at startup for all five masked patterns below (requiring `count == 1` for every pattern), resolves `GEngine` (`0x4cef1c8`) and `FFakeStereoRendering`'s 28-slot vtable (`0x4070638`) via RIP-relative displacements, verifies live vtable slots 16, 19, and 20 against the pattern-resolved RVAs, and fails flat without patching on any mismatch. Zero `.text` instructions are modified and zero `PAGE_EXECUTE_READWRITE` pages are allocated.

| Hook | Use | RVA / offset | Pattern (matches in `.text`) | How found | Status |
|---|---|---|---|---|---|
| `GEngine` (global `UEngine*`) | where `StereoRenderingDevice` lives | `0x4cef1c8` (`.data`) | `48 8B 05 ?? ?? ?? ?? 48 8B 88 08 0B 00 00 48 85 C9 74 07 48 8B 01 48 FF 60 78 33 C0 C3` at `0x2d8d150` (1); the `??` after `48 8B 05` resolves to `0x4cef1c8` | `GetRenderTargetManager` accessor reading `GEngine->StereoRenderingDevice` at `+0xb08` and tail-calling slot 15 (`+0x78`) | verified (static) |
| `UEngine::StereoRenderingDevice` | `TSharedPtr<IStereoRendering>`: object at `+0xb08`, reference controller at `+0xb10` | `GEngine + 0xb08` / `+0xb10` | same pattern as above (`48 8B 88 08 0B 00 00`) | Custom `UEngine` layout shifts `StereoRenderingDevice` `+0x10` bytes above stock UE 4.27 `+0xaf8` | verified (static) |
| `FFakeStereoRendering` ctor / vtable | resolves 28-slot vtable `0x4070638` via RIP-relative `lea rax, [rip+disp]` inside `0x2dd54ca` (`+7`) | pattern `0x2dd54ca`, `lea` `0x2dd54d1` -> vtable `0x4070638` | `C7 41 08 00 00 C8 42 48 8D 05 ?? ?? ?? ?? 48 89 01 48 8B F9 65 48 8B 04 25 58 00 00 00 33 DB C7 41 0C 80 02 00 00` (1) | Initializes `[rcx+0x8]` = `100.0f`, `[rcx]` = `0x4070638`, `[rcx+0xc]` = `640`, `[rcx+0x10]` = `480`, `[rcx+0x14]` = `2` | verified (static) |
| Slots 1 & 2, `IsStereoEnabled` / `IsStereoEnabledOnNextFrame` (`vtbl+0x08`, `vtbl+0x10`) | Ruling 80 2D-standby gate in `.bss` vtable copy (returns `false` while `sbs=0` or swapchain is `16:9` flat so UE4 renders 1 native view, and `true` on `3840x1080` Full-SBS) | `0x4070638 + 0x08` / `+ 0x10` | `B0 01 C3` (`mov al, 1; ret`) or `48 8B 01 48 FF 60 08` (`jmp [vtbl+0x08]`) at live `vtable[1]` / `vtable[2]` | Verified against `IStereoRendering` slot 1 (`+0x08`) and slot 2 (`+0x10`) prologues in `.text` before replacing in `.bss` copy | verified (static) |
| Slot 16, `AdjustViewRect` (`vtbl+0x80`) | cross-check of 28-slot `IStereoRendering` vtable layout | `0x2dd7ce0` | `48 89 5C 24 08 57 48 83 EC 20 4C 8B 4C 24 50 44 8B D2 33 D2 49 8B F8 41 8B 01 F7 71 14` (1) | Vtable slot 16 at `0x4070638 + 0x80` | verified (static) |
| Slot 19, `CalculateStereoViewOffset` (`vtbl+0x98`) | per-eye camera offset (`EStereoscopicPass`: `1` = left, `2` = right) and live `FMinimalViewInfo.FOV` capture | `0x2dd93f0` | `48 83 EC 68 85 D2 0F 84 ?? ?? ?? ?? 0F 29 74 24 50 0F 29 7C 24 40 44 0F 29 44 24 30 83 FA 01 75 0B` (1) | Vtable slot 19 at `0x4070638 + 0x98` | verified (static) |
| Slot 20, `GetStereoProjectionMatrix` (`vtbl+0xa0`) | per-eye `16:9` reversed-Z projection (`M[0][0]`, `M[1][1]`) and off-axis convergence shift `M[2][0]` | `0x2de4140` | `48 89 5C 24 08 57 48 83 EC 30 F3 0F 10 41 08 48 8B FA F3 0F 59 05 ?? ?? ?? ?? 48 8B D9 0F 29 74 24 20 F3 0F 10 35 ?? ?? ?? ??` (1) | Vtable slot 20 at `0x4070638 + 0xa0` | verified (static) |
