# Dimensions: A flat to 3D utility

Play installed single-player PC games in **true stereoscopic 3D** — two real camera views rendered in the same frame — packed side by side (`3840x1080` Full-SBS, `1920x1080` per eye at 60 Hz) onto **Xreal One Pro** glasses under **SteamOS and Proton** (targeting AMD Strix Halo Linux hardware), with a controller in hand.

## Current state

- **SteamOS platform, desktop app, and Game Mode plugin are live:** A stateless Rust engine (`flat3d-inject` and `flat3d-run`), an `iced` Desktop Mode companion app (`flat3d-app`, packaged as an AppImage), and a SteamOS Game Mode **Decky Loader** Quick Access Menu plugin are built and running on hardware.
- **Live in-game 3D controls (M41, ruling 79):** Both the desktop app and the Decky QAM panel drive a live 3DS-style stereo depth slider (`0..100`) and 2D/3D toggle while a game is running, without restarting the game.
- **Six games supported (`works-now`):** **Marvel's Spider-Man 2**, **DEATH STRANDING 2: ON THE BEACH**, **007 First Light**, **Animal Crossing: New Horizons**, **Mafia: The Old Country**, and **The Alters** are running full two-view `3840x1080` stereo, with **Alan Wake 2**, **WipEout Omega Collection**, **The Legend of Zelda: Tears of the Kingdom**, **System Shock**, **OCTOPATH TRAVELER II**, **Little Nightmares Enhanced Edition**, and **Garden Life: A Cozy Simulator** verified live on virtual Full-SBS (`3840x1080 @ 60 Hz`) awaiting physical glasses sign-off.

## Goals and ground rules

- **True stereo only (ruling 78):** Every game renders two real camera views in the same frame at `1920x1080` per eye and `>= 30` real frames per second (ruling 66), without lowering in-game visual quality or falling back to alternate-eye rendering (AER) or fake single-view depth shaders.
- **Invisible inside Steam (M40):** Set the glasses to Full-SBS 3D mode and press **Play** in Steam as usual — the game launches in 3D. Unplug the glasses or leave them in normal `1920x1080` 2D mode and press the exact same **Play** button — the game launches flat and automatically restores any pre-3D files or settings.
- **Seated gamepad play, zero VR runtime (rulings 57, 61, 64, 70):** Standard controller through Steam Input, **no head-steered game camera**, no SteamVR or OpenXR runtime, no background daemon, no capture/viewer process, and no root or udev modifications.
- **Readable HUD and menus in both eyes:** Crosshairs, subtitles, HUD widgets, maps, and pause menus are isolated from `32:9` stretching and composited into both `1920x1080` eye halves at screen depth (`~0 px` disparity), with opening logos, title menus, and non-stereo FMVs presented cleanly side by side.
- **Free, open-source, and offline-safe:** GPL-3.0 tools cross-compiled on Linux (`clang-cl` + `lld-link` + `xwin`), targeting offline single-player games you own with no anti-cheat conflicts.

See [SPEC.md](SPEC.md), [docs/ROADMAP.md](docs/ROADMAP.md), [docs/notes/DECISIONS.md](docs/notes/DECISIONS.md), and [GLOSSARY.md](GLOSSARY.md) for full design rulings.

## How it works

1. **Stateless display detection (`crates/engine/`, `displays/`):** At launch (and live in the UI), the engine inspects Linux DRM connectors and EDID blocks (M35) to determine whether the Xreal One Pro glasses are disconnected, in normal `1920x1080` 2D mode, or in `3840x1080 @ 60 Hz` Full-SBS 3D mode.
2. **Declarative recipes and per-engine stereo routes (`recipes/`, `games/`):** Each game has a versioned `.recipe` file naming its store key, stereo route, and depth range. Routes hook the cleanest true-stereo seam each engine offers (using unique masked `.text` byte patterns verified per Ruling 52, never hardcoded addresses):
   - **Engine camera and render-loop hooks** (Insomniac Engine, Decima, Remedy Northlight) that submit two off-screen or dual-viewport eye passes per frame and composite them with per-eye screen-depth UI into the game's `3840x1080` D3D12 backbuffer prior to `Present`.
   - **Dormant engine stereo unlocking** (IO Interactive Glacier's built-in `stereo3d` VR-device seam; Unreal Engine 4 and Unreal Engine 5 `-emulatestereo` paired with unified `games/ue4-sbs/` and `games/ue5-sbs/` `dxgi.dll` proxies supplying live `FMinimalViewInfo.FOV`, `16:9` pillarbox-to-SBS unconstraining, symmetric IPD, off-axis convergence, and D3D11/D3D12 dual-viewport per-eye HUD replay).
   - **DirectX 11 stereo drivers / native ports** (Geo-11 / 3Dmigoto under Proton; native Vulkan Full-SBS).
   - Where an open-source VR mod exists (such as `SM2VR` / `SpidyVR`), only its stereo eye-rendering hooks are used; OpenXR swapchains, SteamVR dependencies, and head-tracked camera rotation are stripped out.
3. **Launch wrapper and atomic change journal (`flat3d-run`):** Added once to a game's Steam launch options (`flat3d-run %command%`). On a 3D launch, `flat3d-run` stages the game's proxy DLL (`version.dll` or `dxgi.dll`) and configuration and logs every change to an atomic per-game journal so `flat3d-inject undo` or a subsequent flat launch restores the game folder byte-for-byte.
4. **Two faces, one engine (rulings 39, 40):** Both `flat3d-app` (Desktop Mode) and `decky/` (Game Mode QAM) get every label, status, and action from the Rust engine and write per-game `flat3d-live 1` control records polled at runtime with zero heap allocations.

## Game support

### Supported games (`works-now`)

| Game | Engine / API | Stereo route | Highlights |
|---|---|---|---|
| **Marvel's Spider-Man 2** | Insomniac Engine (DX12) | `sm2vr-sbs` (`version.dll` fork of SM2VR + HEROVR zero-RVA TAA + DX12 Full-SBS compositor) | Two real eye views/frame at **49–54 real fps** (UI-only primary `SubmitScene` + 2-tap UI blend), per-eye Halton(2,3) TAA, `16:9` aspect spoofing (including scaled KDE Xwayland desktops), full Coherent Gameface HUD, FNSM Phone, World Map, Suits, and Pause menus in both eyes, live depth slider |
| **DEATH STRANDING 2: ON THE BEACH** | Decima (DX12) | `decima` (`version.dll` dual-viewport two-view hook + DX12 Full-SBS UI & non-stereo compositor) | Two real eye views/frame at **30.5–37.0 real fps** (`render_scale = 0.75` + spatial SMAA 1x, zero lowered game settings), `86` unique Ruling-52 sites (`61` patches) for full-parity lighting, shadows, volumetric clouds/fog, stencil highlights, and camera-lens raindrops, `0 px`-disparity HUD, side-by-side opening logos/menus/Bink movies, and live flat toggle |
| **007 First Light** | IO Interactive Glacier (DX12) | `glacier` (`Retail/dinput8.dll` two-view Stage 6 hook + `own_sbs` DX12 Full-SBS compositor) | Two real eye views/frame at **44.2–46.1 real fps** in gameplay (`106–114` real fps in title/menus; `80.9` real fps in live flat mode), exact `16:9` aspect spoofing including fractional-scaled Wayland/Xwayland desktops, lightweight `DrawUI` diff HUD at `0 px` disparity, seamless `x = 1920` convergence zoom, offline network guard, and live M41 depth / `F8` toggle |
| **Animal Crossing: New Horizons** | Custom (`ACNH-Universal`, Vulkan) | `native` (`video.stereo = sbs`, two-view `c3D_Main` + twin target Vulkan Full-SBS) | Two real eye views/frame at locked **30.0 real fps** (`9.7–12.4 ms` replay, `12–13%` GPU busy), symmetric `CalcGPU` camera split (shared shadow cascades, zero strobe), seam-free aspect-preserving convergence crop-zoom (`0` black seam columns), direct dual-eye swapchain blit (zero cross-eye bleed on Wayland and scaled Xwayland), `0 px`-disparity UI + mono-SBS loading screens, and live M41 depth / 3D / SBS control (`< 1 s`) |
| **Mafia: The Old Country** | Unreal Engine 5 (DX12) | `mafia` (`dxgi.dll` UE5 stereo proxy + lock-free D3D12 HUD replay + NoesisGUI `16:9` layout hook) | Two real eye views/frame at **50.7–52.3 real fps** in outdoor gameplay (**58.0 real fps** in the 3D main menu) at native `3840x1080` Full-SBS with zero lowered game settings, data-only PE/signature gating and deterministic game-thread readiness (zero executable patches), VSM stereo shadow parity fix, crisp `1:1` (`16:9`) per-eye menus, subtitles, objective markers, and Pause/Journal UI, clean `x = 1920` seam, and live M41 depth / flat-2D / `F8` / `F9` controls |
| **The Alters** | Unreal Engine 5.5 (DX12) | `alters` (`dxgi.dll` UE5 `-emulatestereo` camera hook + lock-free D3D12 per-eye HUD replay) | Two real eye views/frame at **50.0–51.3 real fps** in 3D outdoor gameplay (**60.0 real fps** menus, **55.0 real fps** pause) at native `3840x1080` Full-SBS, 6/6 unique Ruling-52 `.text` pattern scans (zero hardcoded RVAs), live game FOV + symmetric IPD + off-axis convergence, lock-free open-addressed `ui_sbs` backbuffer RTV tracking, and live M41 depth / flat-2D (`0 px`) control |

### In progress (virtual-SBS verified, awaiting physical glasses sign-off)

| Game | Engine / API | Current status & verification |
|---|---|---|
| **Alan Wake 2** | Remedy Northlight (DX12) | Same-frame two-view `renderWorld` Full-SBS verified on `3840x1080 @ 60 Hz` virtual-SBS at **38.7–42.2 real fps** in Cauldron Lake (**54.5 real fps** in Mind Place) at FSR Quality (`render_scale = 0.667`) + High textures; `RG_QUEUE_C_DRAIN` restores 100% of Pass-2 water puddles, sky/tree reflections, and raindrop/leaf particles, zero-swap Left-eye HUD bake, `FSR4_UPGRADE=0` guard, and live M41 control; awaiting physical glasses sign-off |
| **WipEout Omega Collection** | Custom (`Wipeout-Universal`, Vulkan) | True native same-frame two-camera PSVR dual-eye Full-SBS (`native:wipeout-universal`, zero OpenXR, zero head-steering) verified on `3840x1080 @ 60 Hz` virtual-SBS at locked **59.7–60.0 real fps** (`1920x1080` per eye, `layers=[0,1]`) across Cockpit & Chase views, sRGB-exact `PostProcessingPass::RenderSbs`, unclipped `108°` 16:9 VR menus, and live M41 depth / 2D / SBS control; awaiting physical glasses sign-off |
| **The Legend of Zelda: Tears of the Kingdom** | Custom (`totk-universal`, Vulkan) | True native same-frame two-camera Full-SBS (`native:totk-universal`, zero AER, zero head-steering) verified on `3840x1080 @ 60 Hz` virtual-SBS at **59.5 real fps** (`1920x1080` per eye), `100.0%` HUD heart/minimap alignment, `"comfortable"` Stereo X-Ray verdict, and live M41 depth / 2D / SBS control; awaiting physical glasses sign-off |
| **System Shock** | Unreal Engine 4.27 (DX11 / DX12) | Unified `route: ue4-sbs` (`games/ue4-sbs/` `dxgi.dll` + `-emulatestereo`) verified on `3840x1080 @ 60 Hz` virtual-SBS at locked **60.0 real fps**, `100%` live `FMinimalViewInfo.FOV` capture (`90.0°` player + `50.83°` Citadel orbital camera with far-plane comfort clamp), `0.0 px` per-eye `16:9` HUD disparity, and live M41 control; awaiting physical glasses sign-off |
| **OCTOPATH TRAVELER II** | Unreal Engine 4.27 (DX11) | Unified `route: ue4-sbs` (`games/ue4-sbs/` `dxgi.dll` + `-emulatestereo`) verified on `3840x1080 @ 60 Hz` virtual-SBS at **30.0–46.1 real fps**, `100%` live `40.0°/83.97°` HD-2D diorama FOV capture, automatic `bConstrainAspectRatio` `16:9` pillarbox-to-SBS unconstraining (`1920x1080` edge-to-edge per eye), `-0.0002 px` HUD disparity (`"comfortable"`), and live M41 control; awaiting physical glasses sign-off |
| **Little Nightmares Enhanced Edition** | Unreal Engine 4.27 (DX12) | Unified `route: ue4-sbs` (`games/ue4-sbs/` `dxgi.dll` + `-emulatestereo`, custom `GEngine + 0xb08` stereo device) verified on `3840x1080 @ 60 Hz` virtual-SBS at **59.4–59.7 real fps** on D3D12, `100%` live `70.0°/90.0°` FOV capture, `0.004 px` HUD disparity (`"comfortable"`), and live M41 control; awaiting physical glasses sign-off |
| **Garden Life: A Cozy Simulator** | Unreal Engine 5.2 (DX12) | Unified `route: ue5-sbs` (`games/ue5-sbs/` LWC `double` `dxgi.dll` + `-emulatestereo`) verified on `3840x1080 @ 60 Hz` virtual-SBS at locked **60.0 real fps** on D3D12, `100%` live `90.0°` FOV capture, `16:9` eye-aspect override + edge-to-edge `16:9` UMG canvas shift (`0.002 px` HUD disparity, `"comfortable"`), and live M41 control; awaiting physical glasses sign-off |
| **Frostpunk 2**, **Sifu**, **SEASON: A letter to the future**, **Station to Station** | Unreal Engine 5.4 / 4.26 / 4.27 (DX11 / DX12) | Verified Ruling 52 `5/5` unique `.text` hook maps, recipes, and `ue5-sbs` / `ue4-sbs` `dxgi.dll` profiles built and Proton-attach verified; awaiting authenticated Steam session / depot completion for gameplay soak |
| **Control Ultimate Edition** | Remedy Northlight (DX11 / DX12) | Verified hook map complete; Quiver-free `threshold` DX12 Full-SBS `version.dll` proxy compiled cleanly alongside the DX11 Geo-11 route; awaiting game library drive mount for live verification |

### Future games (post-1.0 backlog)

Planned next targets across Unreal Engine 4/5, Northlight, custom Square Enix engines, and native Universal ports:

- **PC / Proton targets:**
  - **Final Fantasy VII Rebirth** (Unreal Engine 4 / DX12)
  - **Control Resonant** (Remedy Northlight / DX12)
  - **Clair Obscur: Expedition 33** (Unreal Engine 5 / DX12 — candidate for the UE5 `-emulatestereo` + `dxgi.dll` camera & D3D12 per-eye HUD proxy architecture)
  - **Crisis Core – Final Fantasy VII – Reunion** (Unreal Engine 4 / DX12)
  - **Final Fantasy XVI** (Square Enix custom engine / DX12)
  - **Final Fantasy XII: The Zodiac Age** (Square Enix custom engine / DX11)
  - **ACE COMBAT 7: SKIES UNKNOWN** (Unreal Engine 4 / DX11 — static `Nimbus` + `IStereoRenderingDevice` binary hook map complete; awaiting library drive mount and flight verification)
  - **Additional PC backlog:** *Days Gone*, *Psychonauts 2*, *Horizon Zero Dawn Remastered*, *Dishonored 2*, *Planet of Lana*, *Forza Horizon 6*, *Uncharted: Legacy of Thieves Collection*
- **Native Universal ports (Linux native Full-SBS, same pattern as `ACNH-Universal`, `Wipeout-Universal` & `totk-universal`):**
  - **The Legend of Zelda: Ocarina of Time Universal**
  - **inFAMOUS 1 & 2 Universal**
  - **Super Mario Galaxy 1 & 2 Universal**

## Build and test

Cross-compilation and Rust builds run on Linux (directly on a development host or inside the distrobox build container on immutable SteamOS):

- `tools/check.sh`: full CI and pre-PR gate (`--only rust|py|decky`), including formatting, Clippy, Rust tests, Python tests, Decky rollup build, and documentation consistency checks.
- `cargo test --workspace --locked`: workspace Rust unit and integration test suite.
- `tools/build-spidy.sh --install`: cross-compiles Spider-Man 2's `version.dll` with `clang-cl`, `lld-link`, and `xwin` and verifies zero VR runtime imports.
- `tools/build-win.sh`: cross-compiles Windows x64 proxy DLLs and `flat3d-uevr-inject.exe` (`--ds2`, `--aw2`, `--alters`, `--mafia`, `--ue4-sbs`, `--ue5-sbs`, `--control`, `--007`, etc.).
- `packaging/build-appimage.sh` and `packaging/build-decky.sh`: package `dist/Flat_to_3D-x86_64.AppImage` (Desktop Mode) and `dist/flat-to-3d.zip` (Game Mode Decky plugin).

## Repository layout

| Path | What |
|---|---|
| `crates/engine/` | Rust crate `flat3d-inject` (binaries `flat3d-inject` and `flat3d-run`): DRM/EDID glasses detection, recipes, routes, atomic journals, and live controls |
| `crates/app/` | `flat3d-app`: `iced` Desktop Mode companion app (Setup, Glasses, Games, Logs) |
| `crates/uevr-inject/` | `flat3d-uevr-inject.exe`: Windows injector helper run under Proton |
| `decky/` | SteamOS Game Mode Decky Loader QAM plugin |
| `games/` | Per-game C++ and Rust stereo proxy DLLs, camera/render hooks, and D3D12 Full-SBS compositors |
| `recipes/` | Declarative per-game stereo recipes and depth ranges |
| `displays/` | Display EDID and Full-SBS mode profiles (`xreal-one-pro.display`) |
| `systems/` | Host hardware and OS profiles (`steamos-strix-halo.system`) |
| `packaging/` | Reproducible AppImage and Decky plugin packaging scripts |
| `sessions/` | On-device verification session run sheets |
| `tools/` | `check.sh`, Windows cross-build scripts, PE verifiers, and research utilities |
| `docs/` | [Roadmap](docs/ROADMAP.md), [code map](docs/code-map.md), [decisions](docs/notes/DECISIONS.md), and verified [hook maps](docs/hooks/) |
| `cmake/` | `clang-cl` + `xwin` Windows x64 cross-compilation toolchain |
| `third_party/` | Pinned open-source upstream and peer components |

## Credits and license

Licensed under **GPL-3.0**.

- Spider-Man 2 stereo hooks build on [SM2VR](https://github.com/howesjamie5-code/SM2VR) and [SpidyVR](https://github.com/IlyaMez/SpidyVR) by Ilya Mezerowsky (GPL-3.0), zero-RVA TAA/view-gate headers from [HEROVR](https://github.com/lecutis7of9/HEROVR) (GPL-3.0), and D3D12 SBS composition patterns from [threshold](https://github.com/AndrewGaspar/threshold) by Andrew Gaspar (MIT).
- Xreal One Pro EDID and protocol helpers build on [glasses-keeper](https://github.com/Sparky-OS/glasses-keeper) (GPL-3.0), [xreal-deck](https://github.com/btolfa/xreal-deck) (MIT), and [unbound-protocol](https://github.com/MarkPronkin/unbound-protocol) (MIT).
- Game discovery and UI flow draw inspiration from [Rai Pal](https://github.com/Raicuparta/rai-pal) (GPL-3.0). Full peer and upstream attributions are maintained in [PEERS.md](PEERS.md).
