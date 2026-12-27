# Frostpunk 2: hook-point map

Verified Ruling 52 hook-point map for **Frostpunk 2** (`steam:1601580`, Unreal Engine 5.4.3, Direct3D 12). Consumed at runtime by [`games/ue5-sbs/`](../../games/ue5-sbs/README.md) (`route: ue5-sbs`). With `-emulatestereo -windowed -ResX=3840 -ResY=1080`, Unreal Engine 5.4 renders two real `1920x1080` eye views per frame (`ViewIndex = 0` left, `ViewIndex = 1` right) through `FFakeStereoRenderingDevice`; zero alternate-eye rendering (Ruling 78).

| Item | Value |
|---|---|
| Exe | `Frostpunk2-Win64-Shipping.exe` (`Frostpunk2/Binaries/Win64`), 178,793,440 bytes |
| SHA-256 | `4dbcfbb83ea157356173a9f5cf02549b95c347a0a3918bc9d29787322e802855` |
| File version | `5.4.3.0` (Steam build `24037022`, manifest `1112786033110687412`) |
| PE header | TimeDateStamp `0xbf423179`, SizeOfImage `0xaec8000`, CheckSum `0x0aa8c98d`; image base `0x140000000` |
| Engine | Unreal Engine 5.4.3 (Shipping x64, LWC `double` `FRotator` / `FVector` / `FMatrix`, `.bind` SteamStub); no PDB; no RTTI |

**How found, for every row:** 2026-12-27, static analysis of the installed binary (`objdump -d -M intel` and Python PE byte scanner across the entire `.text` section `0x1000..0x7a0606c`). Every masked pattern below matches **exactly once** (`count == 1`) in `.text`. `??` denotes a wildcarded RIP-relative `disp32` or `E8` `rel32` call target.

| Hook | Use | RVA / offset | Pattern (`count == 1` in `.text`) | How found | Status |
|---|---|---|---|---|---|
| `GEngine` + `UEngine::StereoRenderingDevice` | Resolves `GEngine` (`0xa311ca8` in `.data`) and `TSharedPtr<IStereoRendering>` at `GEngine + 0xe30` (`RefController*` at `+0xe38`) | `0x38a4266` -> `GEngine` `0xa311ca8` | `48 8B 05 ?? ?? ?? ?? 49 8B CF 48 8B B8 30 0E 00 00 48 8B 07 48 8B 58 58 49 8B 07 FF 90 88 01 00 00 41 B0 01 33 D2` (1) | `ULocalPlayer::GetProjectionData` (`0x38a3e30`) load of `GEngine` + `+0xe30` (`StereoRenderingDevice`, matching `UEngine::InitializeHMDDevice` store at `0x3d6fd08`) and slot 11 (`+0x58`) | verified (static) |
| `FFakeStereoRenderingDevice` ctor / vtable | Resolves 20-slot vtable `0x84d4260` (`.rdata`) via RIP-relative `lea rax, [rip+disp32]` at `+26` (`0x3d48faa`) | ctor `0x3d48f90` -> vtable `0x84d4260` | `48 89 5C 24 08 48 89 6C 24 10 48 89 74 24 18 48 89 7C 24 20 41 56 48 83 EC 40 48 8D 05 ?? ?? ?? ?? 0F 29 74 24 30 48 89 01 41 8B F1 41 8B E8 44 8B F2 48 8B D9 E8 ?? ?? ?? ??` (1) | Called from `UEngine::InitializeHMDDevice` (`0x3d6fc87`) on `-emulatestereo`; object size `0x18` (`+0x08` float FOV, `+0x0c` int32 Width, `+0x10` int32 Height, `+0x14` int32 NumViews) | verified (static) |
| Slot 8, `AdjustViewRect` (`vtbl+0x40`) | Cross-checks vtable slot 8 (`1920x1080` per-eye horizontal split for 0-based `ViewIndex` `0` and `1`) | `0x3d50600` | `48 89 5C 24 08 48 8B 5C 24 28 44 8B DA 4C 8B 54 24 30 D1 2B 8B 41 14 99 2B C2 33 D2 D1 F8 8B C8 41 8B 02 F7 F1 B9 02 00 00 00` (1) | Vtable `0x84d4260` slot 8 (`+0x40`); halves `SizeX` and shifts `X` by `(ViewIndex % 2) * SizeX` | verified (static) |
| Slot 11, `CalculateStereoViewOffset` (`vtbl+0x58`) | Replaced in `.data` vtable copy for parallel-camera LWC `double[3]` eye offset, live `FMinimalViewInfo.FOV` (`Rotation + 0x18`), and `bConstrainAspectRatio` (`Rotation + 0x48` bit 0, `AspectRatio` at `Rotation + 0x3C`) unconstrain | `0x3d51fd0` | `48 8B C4 48 89 68 10 48 89 70 18 57 48 83 EC 70 0F 29 70 E8 49 8B F0 48 89 58 08 0F 28 F3 8B FA 48 8B E9 E8 ?? ?? ?? ?? 48 8B D8 48 83 B8 10 01 00 00 00` (1) | Vtable `0x84d4260` slot 11 (`+0x58`); `(this, int32 ViewIndex, double* ViewRotation, float WorldToMeters, double* ViewLocation)` | verified (static) |
| Slot 12, `GetStereoProjectionMatrix` (`vtbl+0x60`) | Replaced in `.data` vtable copy for `16:9` per-eye aspect, live camera FOV (`M[0][0]`, `M[1][1]`), and asymmetric convergence `M[2][0]` | `0x3d66700` | `48 89 5C 24 08 57 48 83 EC 20 F3 0F 10 41 08 48 8B FA F3 0F 59 05 ?? ?? ?? ?? 48 8B D9 E8 ?? ?? ?? ?? F3 0F 10 15 ?? ?? ?? ?? 33 C9 66 0F 6E 4B 0C 48 B8 00 00 00 00 00 00 F0 3F` (1) | Vtable `0x84d4260` slot 12 (`+0x60`); writes 128-byte LWC `double[16]` reversed-Z infinite-far projection matrix | verified (static) |
