//! Windows x64 `version.dll` 17-export forwarder, `InitOnceExecuteOnce` post-loader detour
//! installer, `VK_F8` / `VK_F9` hotkey poller, same-frame two-real-views Full-SBS stereo renderer
//! (`W4` `#300`, ruling 78), and Coherent Gameface + `renderHUD` dual-eye HUD isolation (`W5`
//! `#301`) for `AlanWake2.exe` (`#293`, `#299`, `#300`, `#301`).
//!
//! # Loader-Lock, Build-Pin & ABI Safety
//!
//! - **Zero `LoadLibraryW` or code patching in `DllMain`**: `DllMain` appends only the single
//!   proof-of-load line (`flat3d-aw2-proxy: loaded into <exe> pid <pid>`) required by `W2`
//!   (`tests/load.rs`). All module resolution and Ruling-52 hook installation defer past NT loader
//!   initialization, synchronized once via `Once`.
//! - **Non-target executables run untouched**: If the host executable basename is not
//!   `AlanWake2.exe` (for example `cargo test`'s `load-*.exe`), this module acts purely as a
//!   transparent `version.dll` forwarder.
//! - **SHA-256 + byte-signature refusal (`docs/hooks/epic-alan-wake-2.md`)**: Reads `AlanWake2.exe`
//!   from disk and verifies its exact size (`61,416,960` bytes), SHA-256
//!   (`09135f128c07cfa4598b22dd4754a98b2c1f4ff816bfcb1e336ecfb4462b4163`), and all 12 `verified`
//!   prologue signatures (plus Present call-site and active command-list helpers) in memory before
//!   patching `.text`. Any mismatch logs the reason and falls back cleanly to flat execution.
#![allow(non_snake_case)]

use std::ffi::c_void;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Mutex, Once, OnceLock};

use windows_sys::Win32::Foundation::CloseHandle;
use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress, LoadLibraryW};
use windows_sys::Win32::System::SystemInformation::GetSystemDirectoryW;
use windows_sys::Win32::System::Threading::GetCurrentProcessId;

use crate::config::{ShiftMode, StereoConfig, CONFIG_FILENAME};
use crate::live_control::{LiveControl, LiveControlPoller};
use crate::patterns::{
    self, HookSpec, ACQUIRE_ACTIVE_CMD_LIST_RVA, COHERENT_CREATE_VIEW, COHERENT_RESIZE_VIEW,
    DEVICE_PRESENT_FN, RELEASE_ACTIVE_CMD_LIST_RVA, RENDER_HUD, RENDER_WORLD,
    RENDER_WORLD_INTERNAL, REND_VIEW_SET_VIEW_TO_WORLD, REND_VIEW_SET_WORLD_TO_VIEW,
    RG_QUEUE_C_DRAIN, SET_VIEW_TO_CLIP, SUBMISSION_QUEUE_DRAIN, SWAPCHAIN_CREATE_FN,
    X64_ABS_JMP_LEN,
};
use crate::sbs_d3d12;
use crate::view_stereo::{
    enter_render_world_internal, Eye, FrameParamsSnapshot, StereoStateMachine,
    MIN_FRAME_PARAMS_SPAN_BYTES, MIN_VIEW_SPAN_BYTES,
};

/// Win32 `DLL_PROCESS_ATTACH` reason code.
const DLL_PROCESS_ATTACH: u32 = 1;

/// Log filename placed beside `AlanWake2.exe`.
const LOG_NAME: &str = "flat3d-aw2-proxy.log";

/// Win32 virtual-key codes for runtime stereo mode cycling (`F8` and `F9`).
const VK_F8: i32 = 0x77;
const VK_F9: i32 = 0x78;

/// Win32 memory allocation & protection constants.
const MEM_COMMIT: u32 = 0x1000;
const MEM_RESERVE: u32 = 0x2000;
const PAGE_EXECUTE_READ: u32 = 0x20;
const PAGE_EXECUTE_READWRITE: u32 = 0x40;

#[link(name = "kernel32")]
extern "system" {
    fn CreateThread(
        thread_attributes: *const c_void,
        stack_size: usize,
        start_address: Option<unsafe extern "system" fn(*mut c_void) -> u32>,
        parameter: *mut c_void,
        creation_flags: u32,
        thread_id: *mut u32,
    ) -> *mut c_void;
    fn VirtualAlloc(
        address: *const c_void,
        size: usize,
        allocation_type: u32,
        protect: u32,
    ) -> *mut u8;
    fn VirtualProtect(
        address: *const c_void,
        size: usize,
        new_protect: u32,
        old_protect: *mut u32,
    ) -> i32;
    fn FlushInstructionCache(process: *mut c_void, base_address: *const c_void, size: usize)
        -> i32;
    fn GetCurrentProcess() -> *mut c_void;
}

static HOOK_INIT_ONCE: Once = Once::new();

/// Cached `HMODULE` (as `usize`) of `<SystemDirectory>\version.dll`.
static REAL: OnceLock<usize> = OnceLock::new();

/// Directory holding the host executable and `flat3d-aw2-proxy.log`.
static LOG_DIR: OnceLock<PathBuf> = OnceLock::new();

/// Global stereo state machine protected by a `Mutex` across render and present hooks.
static STEREO_STATE: OnceLock<Mutex<StereoStateMachine>> = OnceLock::new();

/// Trampoline function pointers invoking the relocated original Northlight prologues.
const PAGE_READWRITE: u32 = 0x04;
const IOCTL_STORAGE_QUERY_PROPERTY: u32 = 0x002D_1400;
const STORAGE_DEVICE_SEEK_PENALTY_PROPERTY: u32 = 7;
const STORAGE_DEVICE_TRIM_PROPERTY: u32 = 8;

static ORIG_DEVICE_IO_CONTROL: AtomicUsize = AtomicUsize::new(0);
static ORIG_GET_CLIENT_RECT: AtomicUsize = AtomicUsize::new(0);
static ORIG_GET_MONITOR_INFO_A: AtomicUsize = AtomicUsize::new(0);
static LOGGED_SSD_SPOOF: AtomicBool = AtomicBool::new(false);
static LOGGED_CLIENT_RECT_CLAMP: AtomicBool = AtomicBool::new(false);
static LOGGED_MONITOR_INFO_CLAMP: AtomicBool = AtomicBool::new(false);
static ORIG_RENDER_WORLD: AtomicUsize = AtomicUsize::new(0);
static ORIG_RENDER_HUD: AtomicUsize = AtomicUsize::new(0);
static ORIG_COHERENT_CREATE_VIEW: AtomicUsize = AtomicUsize::new(0);
static ORIG_COHERENT_RESIZE_VIEW: AtomicUsize = AtomicUsize::new(0);
static ORIG_RENDER_WORLD_INTERNAL: AtomicUsize = AtomicUsize::new(0);
static ORIG_SUBMISSION_QUEUE_DRAIN: AtomicUsize = AtomicUsize::new(0);
static ORIG_RG_QUEUE_C_DRAIN: AtomicUsize = AtomicUsize::new(0);
static IN_TWO_VIEW_PASS1: AtomicBool = AtomicBool::new(false);
static LOGGED_QUEUE_REPLAY: AtomicBool = AtomicBool::new(false);
static LOGGED_QC_REPLAY: AtomicBool = AtomicBool::new(false);
static LOGGED_HUD_DUPLICATION: AtomicBool = AtomicBool::new(false);
static LOGGED_COHERENT_CLAMP: AtomicBool = AtomicBool::new(false);
static TWO_VIEW_FRAMES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static ORIG_SET_WORLD_TO_VIEW: AtomicUsize = AtomicUsize::new(0);
static ORIG_SET_VIEW_TO_WORLD: AtomicUsize = AtomicUsize::new(0);
static ORIG_SET_VIEW_TO_CLIP: AtomicUsize = AtomicUsize::new(0);
static ORIG_DEVICE_PRESENT: AtomicUsize = AtomicUsize::new(0);
static ORIG_SWAPCHAIN_CREATE: AtomicUsize = AtomicUsize::new(0);
static MODULE_BASE: AtomicUsize = AtomicUsize::new(0);
static FSR3_RESET_FLAG_RVA: AtomicUsize = AtomicUsize::new(0);
static LEFT_EYE_CAPTURED: AtomicBool = AtomicBool::new(false);
static HUD_SEEN: AtomicBool = AtomicBool::new(false);
static LEFT_HUD_BAKED: AtomicBool = AtomicBool::new(false);
static HAS_VALID_LEFT_TEX: AtomicBool = AtomicBool::new(false);
static LOGGED_STAGE2_PROBE: AtomicBool = AtomicBool::new(false);
static LOGGED_PRESENT_PROBE: AtomicBool = AtomicBool::new(false);
static LOGGED_M40_SBS_OFF: AtomicBool = AtomicBool::new(false);
static LOGGED_FLAT_MIRROR: AtomicBool = AtomicBool::new(false);
static LIVE_CONTROL: OnceLock<Mutex<LiveControlPoller>> = OnceLock::new();
static FPS_WINDOW_START: OnceLock<Mutex<std::time::Instant>> = OnceLock::new();

/// Previous key-down edge state for `VK_F8` and `VK_F9`.
static PREV_F8_DOWN: AtomicBool = AtomicBool::new(false);
static PREV_F9_DOWN: AtomicBool = AtomicBool::new(false);

/// Lazily resolved `user32.dll!GetAsyncKeyState` pointer (`0` = unresolved, `1` = unavailable) so
/// `version.dll` carries zero static `user32.dll` PE import entries.
static GET_ASYNC_KEY_STATE_FN: AtomicUsize = AtomicUsize::new(0);

/// Last swapchain seen at `Present`, so changes are logged once.
static SWAPCHAIN_TRACKER: OnceLock<Mutex<SwapchainTracker>> = OnceLock::new();

type DeviceIoControlFn = unsafe extern "system" fn(
    *mut c_void,
    u32,
    *const c_void,
    u32,
    *mut c_void,
    u32,
    *mut u32,
    *mut c_void,
) -> i32;
type RenderWorldFn =
    unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_void, *const c_void) -> u64;
type RenderHudFn = unsafe extern "C" fn(*mut c_void);
type CoherentCreateViewFn =
    unsafe extern "C" fn(*mut c_void, *mut c_void, u32, i32, i32, *mut c_void) -> i32;
type CoherentResizeViewFn = unsafe extern "C" fn(*mut c_void, *mut c_void, i32, i32, u32);
type RenderWorldInternalFn = unsafe extern "C" fn(
    this: *mut c_void,
    current_view: *mut u8,
    prev_view: *mut u8,
    dir_light: *mut c_void,
    frame_capture: *const c_void,
) -> u64;
type SubmissionQueueDrainFn = unsafe extern "C" fn(this: *mut c_void, arg1: *mut c_void);

type ViewSetMatrixFn = unsafe extern "C" fn(this: *mut u8, matrix: *const c_void) -> *mut u8;
type DevicePresentFn =
    unsafe extern "C" fn(this: *mut c_void, arg1: u64, arg2: u64, arg3: u64) -> u64;
type SwapchainCreateFn =
    unsafe extern "C" fn(this: *mut c_void, arg1: u64, arg2: u64, arg3: u64) -> u64;
type GetAsyncKeyStateFn = unsafe extern "system" fn(vkey: i32) -> i16;

fn fail() -> ! {
    std::process::abort()
}

pub(crate) fn log_line(msg: &str) {
    let dir = LOG_DIR.get_or_init(|| {
        std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(Path::to_path_buf))
            .unwrap_or_else(|| PathBuf::from("."))
    });
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join(LOG_NAME))
    {
        let _ = writeln!(file, "{msg}");
    }
}

fn real_module() -> usize {
    *REAL.get_or_init(|| {
        let mut path = vec![0u16; 512];
        // SAFETY: `path` has capacity `512` UTF-16 code units.
        let n = unsafe { GetSystemDirectoryW(path.as_mut_ptr(), path.len() as u32) } as usize;
        let suffix: Vec<u16> = "\\version.dll".encode_utf16().chain([0]).collect();
        if n == 0 || n + suffix.len() > path.len() {
            fail();
        }
        path.truncate(n);
        path.extend(suffix);
        // SAFETY: `path` is a valid NUL-terminated UTF-16 string.
        let module = unsafe { LoadLibraryW(path.as_ptr()) };
        if module.is_null() {
            fail();
        }
        module as usize
    })
}

fn resolve(name: &[u8]) -> usize {
    ensure_hooks_initialized();
    // SAFETY: `real_module` returns a valid `HMODULE` and `name` is NUL-terminated ASCII.
    match unsafe { GetProcAddress(real_module() as _, name.as_ptr()) } {
        Some(function) => function as usize,
        None => fail(),
    }
}

fn ensure_hooks_initialized() {
    HOOK_INIT_ONCE.call_once(install_northlight_hooks);
}

/// Reads `SizeOfImage` from a live PE64 module header in memory so signature verification slices
/// the exact mapped virtual address range safely.
unsafe fn read_pe_size_of_image(module_base: *const u8) -> Option<usize> {
    if module_base.is_null() {
        return None;
    }
    // DOS `"MZ"` magic (`0x5A4D`) and `e_lfanew` at `+0x3C`.
    let mz = u16::from_le_bytes([*module_base, *module_base.add(1)]);
    if mz != 0x5A4D {
        return None;
    }
    let lfanew = u32::from_le_bytes([
        *module_base.add(0x3c),
        *module_base.add(0x3d),
        *module_base.add(0x3e),
        *module_base.add(0x3f),
    ]) as usize;
    if lfanew > 0x1000 {
        return None;
    }
    let nt = module_base.add(lfanew);
    let pe_sig = u32::from_le_bytes([*nt, *nt.add(1), *nt.add(2), *nt.add(3)]);
    if pe_sig != 0x0000_4550 {
        return None;
    }
    // `IMAGE_NT_HEADERS64::OptionalHeader` starts at `+0x18`; `SizeOfImage` is at `+0x38` inside
    // `OptionalHeader` (`+0x50` from `nt`).
    let size_of_image =
        u32::from_le_bytes([*nt.add(0x50), *nt.add(0x51), *nt.add(0x52), *nt.add(0x53)]) as usize;
    if size_of_image < 0x10000 {
        return None;
    }
    Some(size_of_image)
}

/// Encodes a 14-byte x64 absolute indirect jump `FF 25 00 00 00 00 <u64 target_addr>`.
fn write_abs_jmp_x64(dst: &mut [u8], target_addr: usize) {
    dst[0] = 0xFF;
    dst[1] = 0x25;
    dst[2..6].fill(0x00);
    dst[6..14].copy_from_slice(&(target_addr as u64).to_le_bytes());
}

/// Installs an instruction-aligned x64 trampoline detour on `module_base + spec.rva`, returning the
/// callable trampoline address.
unsafe fn install_detour(
    module_base: *mut u8,
    spec: &HookSpec,
    detour_fn: usize,
    slab: *mut u8,
    slab_offset: &mut usize,
) -> Result<usize, String> {
    const SLAB_SIZE: usize = 4096;
    let tramp_len = spec.prologue_len + X64_ABS_JMP_LEN;
    let aligned_next = (*slab_offset + tramp_len + 15) & !15;
    if aligned_next > SLAB_SIZE {
        return Err(format!("trampoline slab exhausted on {}", spec.symbol));
    }

    let target = module_base.add(spec.rva);
    let tramp = slab.add(*slab_offset);

    // 1. Copy exact position-independent prologue bytes into trampoline, followed by an absolute
    //    jump back to `target + spec.prologue_len`.
    ptr::copy_nonoverlapping(target, tramp, spec.prologue_len);
    let resume_addr = (target as usize) + spec.prologue_len;
    let jmp_back = std::slice::from_raw_parts_mut(tramp.add(spec.prologue_len), X64_ABS_JMP_LEN);
    write_abs_jmp_x64(jmp_back, resume_addr);
    let _ = FlushInstructionCache(GetCurrentProcess(), tramp.cast(), tramp_len);

    // 2. Patch `target` with `FF 25 00 00 00 00 <detour_fn>` + trailing `0x90` NOPs up to
    //    `spec.prologue_len`.
    let mut old_protect = 0u32;
    if VirtualProtect(
        target.cast(),
        spec.prologue_len,
        PAGE_EXECUTE_READWRITE,
        &mut old_protect,
    ) == 0
    {
        return Err(format!(
            "VirtualProtect failed for {} at RVA 0x{:x}",
            spec.symbol, spec.rva
        ));
    }
    let patch = std::slice::from_raw_parts_mut(target, spec.prologue_len);
    write_abs_jmp_x64(&mut patch[..X64_ABS_JMP_LEN], detour_fn);
    patch[X64_ABS_JMP_LEN..spec.prologue_len].fill(0x90);

    let mut dummy = 0u32;
    let _ = VirtualProtect(target.cast(), spec.prologue_len, old_protect, &mut dummy);
    let _ = FlushInstructionCache(GetCurrentProcess(), target.cast(), spec.prologue_len);

    *slab_offset = aligned_next;
    Ok(tramp as usize)
}

fn load_runtime_config(exe_dir: &Path) -> StereoConfig {
    let ini_path = exe_dir.join(CONFIG_FILENAME);
    let mut cfg = match std::fs::read_to_string(&ini_path) {
        Ok(text) => StereoConfig::parse_ini(&text),
        Err(_) => StereoConfig::default(),
    };
    let env_keys = [
        "FLAT3D_AW2_ENABLED",
        "FLAT3D_AW2_IPD_MM",
        "FLAT3D_AW2_CONVERGENCE_M",
        "FLAT3D_AW2_MODE",
        "FLAT3D_AW2_SBS_WIDTH",
        "FLAT3D_AW2_SBS_HEIGHT",
        "FLAT3D_AW2_RENDER_SCALE",
    ];
    let owned: Vec<(String, String)> = env_keys
        .iter()
        .filter_map(|&k| std::env::var(k).ok().map(|v| (k.to_string(), v)))
        .collect();
    cfg.apply_env_pairs(owned.iter().map(|(k, v)| (k.as_str(), v.as_str())));
    cfg
}

fn install_northlight_hooks() {
    let Ok(exe_path) = std::env::current_exe() else {
        return;
    };
    let is_aw2 = exe_path
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|name| name.eq_ignore_ascii_case(patterns::EXPECTED_EXE_NAME));
    if !is_aw2 {
        return;
    }

    // SAFETY: `GetModuleHandleW(null)` returns the base address of the host `.exe` image.
    let module_base = unsafe { GetModuleHandleW(ptr::null()) }.cast::<u8>();
    MODULE_BASE.store(module_base as usize, Ordering::Release);
    // SAFETY: `module_base` points to the live PE64 image of `AlanWake2.exe`.
    let Some(image_size) = (unsafe { read_pe_size_of_image(module_base) }) else {
        log_line("flat3d-aw2-proxy: could not parse PE64 SizeOfImage; running flat");
        return;
    };
    // Patch `DeviceIoControl` IAT early so Wine/Proton `Z:\` never triggers the false-positive
    // "Game Installed on HDD" warning even before the 61 MB SHA-256 read completes.
    // SAFETY: `module_base` and `image_size` describe the live PE64 image.
    unsafe {
        install_ssd_seek_penalty_iat_hook(module_base, image_size);
    }

    let exe_dir = exe_path.parent().unwrap_or_else(|| Path::new("."));
    let config = load_runtime_config(exe_dir);
    if !config.enabled {
        log_line("flat3d-aw2-proxy: stereo disabled in flat3d-aw2.ini; running flat");
        return;
    }

    let disk_bytes = match std::fs::read(&exe_path) {
        Ok(bytes) => bytes,
        Err(err) => {
            log_line(&format!(
                "flat3d-aw2-proxy: cannot read {} for SHA-256 check ({err}); running flat",
                exe_path.display()
            ));
            return;
        }
    };

    // SAFETY: `[module_base .. module_base + image_size)` is the mapped module virtual span.
    let mapped_image = unsafe { std::slice::from_raw_parts(module_base, image_size) };

    let verified = match patterns::verify_exe_and_image(&disk_bytes, mapped_image) {
        Ok(v) => v,
        Err(reason) => {
            log_line(&format!(
                "flat3d-aw2-proxy: Ruling-52 check refused hook install ({reason}); running flat"
            ));
            return;
        }
    };

    // Allocate one 4 KiB page for trampolines, write all trampolines while RWX, then tighten to RX.
    // SAFETY: `VirtualAlloc` allocates a private page in the current process.
    let slab = unsafe {
        VirtualAlloc(
            ptr::null(),
            4096,
            MEM_COMMIT | MEM_RESERVE,
            PAGE_EXECUTE_READWRITE,
        )
    };
    if slab.is_null() {
        log_line("flat3d-aw2-proxy: VirtualAlloc for trampoline slab failed; running flat");
        return;
    }

    let _ = STEREO_STATE.set(Mutex::new(StereoStateMachine::new(config.clone())));
    let _ = SWAPCHAIN_TRACKER.set(Mutex::new(SwapchainTracker::default()));
    FSR3_RESET_FLAG_RVA.store(verified.fsr3_reset_flag, Ordering::Release);
    let poller = LiveControlPoller::from_env();
    let init_live = poller.current();
    let live_path_desc = poller
        .path()
        .map_or_else(|| "<none>".to_string(), |p| p.display().to_string());
    let _ = LIVE_CONTROL.set(Mutex::new(poller));
    log_line(&format!(
        "flat3d-aw2-proxy: M41 live control init path={live_path_desc} depth={} stereo_3d={} sbs={} fsr3_reset_rva=0x{:x}",
        init_live.depth,
        init_live.stereo_3d,
        init_live.sbs,
        verified.fsr3_reset_flag,
    ));

    let mut slab_offset = 0usize;
    // SAFETY: all 10 detour targets passed SHA-256 and exact prologue signature verification above,
    // and each `prologue_len` (`15..=19`) is instruction-aligned with zero RIP-relative operands.
    let result = unsafe {
        (|| -> Result<(), String> {
            let t_rw = install_detour(
                module_base,
                &RENDER_WORLD,
                detour_render_world as *const () as usize,
                slab,
                &mut slab_offset,
            )?;
            ORIG_RENDER_WORLD.store(t_rw, Ordering::Release);

            let t_hud = install_detour(
                module_base,
                &RENDER_HUD,
                detour_render_hud as *const () as usize,
                slab,
                &mut slab_offset,
            )?;
            ORIG_RENDER_HUD.store(t_hud, Ordering::Release);

            let t_ccv = install_detour(
                module_base,
                &COHERENT_CREATE_VIEW,
                detour_coherent_create_view as *const () as usize,
                slab,
                &mut slab_offset,
            )?;
            ORIG_COHERENT_CREATE_VIEW.store(t_ccv, Ordering::Release);

            let t_crv = install_detour(
                module_base,
                &COHERENT_RESIZE_VIEW,
                detour_coherent_resize_view as *const () as usize,
                slab,
                &mut slab_offset,
            )?;
            ORIG_COHERENT_RESIZE_VIEW.store(t_crv, Ordering::Release);

            let t_rwi = install_detour(
                module_base,
                &RENDER_WORLD_INTERNAL,
                detour_render_world_internal as *const () as usize,
                slab,
                &mut slab_offset,
            )?;
            ORIG_RENDER_WORLD_INTERNAL.store(t_rwi, Ordering::Release);

            let t_drain = install_detour(
                module_base,
                &SUBMISSION_QUEUE_DRAIN,
                detour_submission_queue_drain as *const () as usize,
                slab,
                &mut slab_offset,
            )?;
            ORIG_SUBMISSION_QUEUE_DRAIN.store(t_drain, Ordering::Release);

            let t_qc = install_detour(
                module_base,
                &RG_QUEUE_C_DRAIN,
                detour_rg_queue_c_drain as *const () as usize,
                slab,
                &mut slab_offset,
            )?;
            ORIG_RG_QUEUE_C_DRAIN.store(t_qc, Ordering::Release);

            let t_w2v = install_detour(
                module_base,
                &REND_VIEW_SET_WORLD_TO_VIEW,
                detour_set_world_to_view as *const () as usize,
                slab,
                &mut slab_offset,
            )?;
            ORIG_SET_WORLD_TO_VIEW.store(t_w2v, Ordering::Release);

            let t_v2w = install_detour(
                module_base,
                &REND_VIEW_SET_VIEW_TO_WORLD,
                detour_set_view_to_world as *const () as usize,
                slab,
                &mut slab_offset,
            )?;
            ORIG_SET_VIEW_TO_WORLD.store(t_v2w, Ordering::Release);

            let t_v2c = install_detour(
                module_base,
                &SET_VIEW_TO_CLIP,
                detour_set_view_to_clip as *const () as usize,
                slab,
                &mut slab_offset,
            )?;
            ORIG_SET_VIEW_TO_CLIP.store(t_v2c, Ordering::Release);

            let t_present = install_detour(
                module_base,
                &DEVICE_PRESENT_FN,
                detour_device_present as *const () as usize,
                slab,
                &mut slab_offset,
            )?;
            ORIG_DEVICE_PRESENT.store(t_present, Ordering::Release);

            let t_sc = install_detour(
                module_base,
                &SWAPCHAIN_CREATE_FN,
                detour_swapchain_create as *const () as usize,
                slab,
                &mut slab_offset,
            )?;
            ORIG_SWAPCHAIN_CREATE.store(t_sc, Ordering::Release);
            Ok(())
        })()
    };

    // Tighten trampoline page permissions from RWX to RX once populated.
    let mut old_slab_prot = 0u32;
    // SAFETY: `slab` is the 4096-byte page returned by `VirtualAlloc` above.
    unsafe {
        let _ = VirtualProtect(slab.cast(), 4096, PAGE_EXECUTE_READ, &mut old_slab_prot);
    }

    match result {
        Ok(()) => log_line(&format!(
            "flat3d-aw2-proxy: verified Epic {} SHA-256 {}; installed Northlight hooks (rw=0x{:x}, hud=0x{:x}, rwi=0x{:x}, drain=0x{:x}, qcdrain=0x{:x}, w2v=0x{:x}, v2w=0x{:x}, v2c=0x{:x}, present=0x{:x}, swapchain=0x{:x}) mode={} ipd_mm={:.1} conv_m={:.2} render_scale={:.3}",
            patterns::EXPECTED_EPIC_BUILD,
            patterns::EXPECTED_EXE_SHA256,
            verified.render_world,
            verified.render_hud,
            verified.render_world_internal,
            verified.submission_queue_drain,
            verified.rg_queue_c_drain,
            verified.rend_view_set_world_to_view,
            verified.rend_view_set_view_to_world,
            verified.set_view_to_clip,
            verified.device_present_fn,
            verified.swapchain_create_fn,
            config.initial_mode.as_str(),
            config.ipd_mm,
            config.convergence_m,
            config.render_scale,
        )),
        Err(err) => log_line(&format!("flat3d-aw2-proxy: detour install error: {err}")),
    }
}

/// Intercepts `IOCTL_STORAGE_QUERY_PROPERTY` (`StorageDeviceSeekPenaltyProperty`) and reports
/// `IncursSeekPenalty = false` so Wine/Proton `Z:\` mounts on NVMe never trigger Alan Wake 2's
/// false-positive "Game Installed on HDD" warning.
unsafe extern "system" fn detour_device_io_control(
    h_device: *mut c_void,
    io_control_code: u32,
    in_buffer: *const c_void,
    in_buffer_size: u32,
    out_buffer: *mut c_void,
    out_buffer_size: u32,
    bytes_returned: *mut u32,
    overlapped: *mut c_void,
) -> i32 {
    if io_control_code == IOCTL_STORAGE_QUERY_PROPERTY
        && !in_buffer.is_null()
        && in_buffer_size >= 8
        && !out_buffer.is_null()
        && out_buffer_size >= 12
    {
        let property_id = ptr::read_unaligned(in_buffer.cast::<u32>());
        if property_id == STORAGE_DEVICE_SEEK_PENALTY_PROPERTY
            || property_id == STORAGE_DEVICE_TRIM_PROPERTY
        {
            #[repr(C)]
            #[derive(Clone, Copy)]
            struct StorageBoolDescriptor {
                version: u32,
                size: u32,
                flag: u8,
                _pad: [u8; 3],
            }
            // `StorageDeviceSeekPenaltyProperty` (7): `IncursSeekPenalty = 0` (no seek penalty).
            // `StorageDeviceTrimProperty` (8): `TrimEnabled = 1` (SSD/NVMe TRIM supported).
            let desc = StorageBoolDescriptor {
                version: 12,
                size: 12,
                flag: u8::from(property_id == STORAGE_DEVICE_TRIM_PROPERTY),
                _pad: [0; 3],
            };
            ptr::write_unaligned(out_buffer.cast::<StorageBoolDescriptor>(), desc);
            if !bytes_returned.is_null() {
                ptr::write_unaligned(bytes_returned, 12);
            }
            if !LOGGED_SSD_SPOOF.swap(true, Ordering::AcqRel) {
                log_line(&format!(
                    "flat3d-aw2-proxy: reported SSD/NVMe descriptor (property_id={}, flag={}) for IOCTL_STORAGE_QUERY_PROPERTY",
                    property_id, desc.flag
                ));
            }
            return 1;
        }
    }
    let orig_addr = ORIG_DEVICE_IO_CONTROL.load(Ordering::Acquire);
    if orig_addr == 0 {
        return 0;
    }
    let orig: DeviceIoControlFn = std::mem::transmute(orig_addr);
    orig(
        h_device,
        io_control_code,
        in_buffer,
        in_buffer_size,
        out_buffer,
        out_buffer_size,
        bytes_returned,
        overlapped,
    )
}

#[repr(C)]
#[derive(Clone, Copy)]
struct WinRect {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct WinMonitorInfo {
    cb_size: u32,
    rc_monitor: WinRect,
    rc_work: WinRect,
    dw_flags: u32,
}

type GetClientRectFn = unsafe extern "system" fn(*mut c_void, *mut WinRect) -> i32;
type GetMonitorInfoAFn = unsafe extern "system" fn(*mut c_void, *mut WinMonitorInfo) -> i32;

fn clamp_inflated_32_9_rect(r: &mut WinRect) -> Option<(i32, i32)> {
    let w = r.right.saturating_sub(r.left);
    let h = r.bottom.saturating_sub(r.top);
    if w > 3840 && h > 1080 && (i64::from(w) * 9 == i64::from(h) * 32) {
        r.right = r.left.saturating_add(3840);
        r.bottom = r.top.saturating_add(1080);
        Some((w, h))
    } else {
        None
    }
}

unsafe extern "system" fn detour_get_client_rect(hwnd: *mut c_void, rect: *mut WinRect) -> i32 {
    let orig_addr = ORIG_GET_CLIENT_RECT.load(Ordering::Acquire);
    if orig_addr == 0 {
        return 0;
    }
    let orig: GetClientRectFn = std::mem::transmute(orig_addr);
    let ok = orig(hwnd, rect);
    if ok != 0 && !rect.is_null() {
        if let Some((w, h)) = clamp_inflated_32_9_rect(&mut *rect) {
            if !LOGGED_CLIENT_RECT_CLAMP.swap(true, Ordering::AcqRel) {
                log_line(&format!(
                    "flat3d-aw2-proxy: clamped GetClientRect {w}x{h} -> 3840x1080 (Xwayland fractional-scale guard)"
                ));
            }
        }
    }
    ok
}

unsafe extern "system" fn detour_get_monitor_info_a(
    hmon: *mut c_void,
    lpmi: *mut WinMonitorInfo,
) -> i32 {
    let orig_addr = ORIG_GET_MONITOR_INFO_A.load(Ordering::Acquire);
    if orig_addr == 0 {
        return 0;
    }
    let orig: GetMonitorInfoAFn = std::mem::transmute(orig_addr);
    let ok = orig(hmon, lpmi);
    if ok != 0 && !lpmi.is_null() && (*lpmi).cb_size >= std::mem::size_of::<WinMonitorInfo>() as u32
    {
        let c1 = clamp_inflated_32_9_rect(&mut (*lpmi).rc_monitor);
        let c2 = clamp_inflated_32_9_rect(&mut (*lpmi).rc_work);
        if let Some((w, h)) = c1.or(c2) {
            if !LOGGED_MONITOR_INFO_CLAMP.swap(true, Ordering::AcqRel) {
                log_line(&format!(
                    "flat3d-aw2-proxy: clamped GetMonitorInfoA {w}x{h} -> 3840x1080 (Xwayland fractional-scale guard)"
                ));
            }
        }
    }
    ok
}

/// Walks `AlanWake2.exe`'s PE64 import directory and patches `KERNEL32.dll!DeviceIoControl`
/// (NVMe seek-penalty spoof) and `USER32.dll!GetClientRect` / `GetMonitorInfoA` (Xwayland
/// `5760x1620 -> 3840x1080` fractional-scale guard).
unsafe fn install_ssd_seek_penalty_iat_hook(module_base: *mut u8, image_size: usize) {
    if module_base.is_null() || image_size < 0x1000 {
        return;
    }
    let lfanew = ptr::read_unaligned(module_base.add(0x3c).cast::<u32>()) as usize;
    if lfanew + 0x98 > image_size {
        return;
    }
    // `IMAGE_DIRECTORY_ENTRY_IMPORT` is DataDirectory[1] at OptionalHeader+0x78 (`nt + 0x90`).
    let import_rva = ptr::read_unaligned(module_base.add(lfanew + 0x90).cast::<u32>()) as usize;
    if import_rva == 0 || import_rva + 20 > image_size {
        return;
    }
    let mut desc_off = import_rva;
    while desc_off + 20 <= image_size {
        let orig_first_thunk =
            ptr::read_unaligned(module_base.add(desc_off).cast::<u32>()) as usize;
        let name_rva = ptr::read_unaligned(module_base.add(desc_off + 12).cast::<u32>()) as usize;
        let first_thunk =
            ptr::read_unaligned(module_base.add(desc_off + 16).cast::<u32>()) as usize;
        if orig_first_thunk == 0 && name_rva == 0 && first_thunk == 0 {
            break;
        }
        desc_off += 20;
        if name_rva == 0 || name_rva >= image_size || first_thunk == 0 || first_thunk >= image_size
        {
            continue;
        }
        let dll_name = std::ffi::CStr::from_ptr(module_base.add(name_rva).cast()).to_string_lossy();
        let is_kernel32 = dll_name.eq_ignore_ascii_case("kernel32.dll");
        let is_user32 = dll_name.eq_ignore_ascii_case("user32.dll");
        if !is_kernel32 && !is_user32 {
            continue;
        }
        let mut oft = if orig_first_thunk != 0 {
            orig_first_thunk
        } else {
            first_thunk
        };
        let mut ft = first_thunk;
        while oft + 8 <= image_size && ft + 8 <= image_size {
            let thunk = ptr::read_unaligned(module_base.add(oft).cast::<u64>());
            if thunk == 0 {
                break;
            }
            // Skip ordinal imports (bit 63 set).
            if (thunk & (1u64 << 63)) == 0 {
                let ibn_rva = thunk as usize;
                if ibn_rva + 2 < image_size {
                    let fn_name = std::ffi::CStr::from_ptr(module_base.add(ibn_rva + 2).cast())
                        .to_string_lossy();
                    let patch_target: Option<(&AtomicUsize, usize, &str)> =
                        if is_kernel32 && fn_name == "DeviceIoControl" {
                            Some((
                                &ORIG_DEVICE_IO_CONTROL,
                                detour_device_io_control as *const () as usize,
                                "DeviceIoControl SSD seek-penalty",
                            ))
                        } else if is_user32 && fn_name == "GetClientRect" {
                            Some((
                                &ORIG_GET_CLIENT_RECT,
                                detour_get_client_rect as *const () as usize,
                                "GetClientRect 32:9 scale-clamp",
                            ))
                        } else if is_user32 && fn_name == "GetMonitorInfoA" {
                            Some((
                                &ORIG_GET_MONITOR_INFO_A,
                                detour_get_monitor_info_a as *const () as usize,
                                "GetMonitorInfoA 32:9 scale-clamp",
                            ))
                        } else {
                            None
                        };
                    if let Some((orig_slot, hook_addr, label)) = patch_target {
                        let slot = module_base.add(ft).cast::<usize>();
                        let mut old_prot = 0u32;
                        if VirtualProtect(slot.cast(), 8, PAGE_READWRITE, &mut old_prot) != 0 {
                            let orig = ptr::read(slot);
                            orig_slot.store(orig, Ordering::Release);
                            ptr::write(slot, hook_addr);
                            let mut tmp = 0u32;
                            let _ = VirtualProtect(slot.cast(), 8, old_prot, &mut tmp);
                            log_line(&format!("flat3d-aw2-proxy: installed {label} IAT hook"));
                        }
                    }
                }
            }
            oft += 8;
            ft += 8;
        }
    }
}

#[repr(C)]
struct D3d12ResourceDesc {
    dimension: u32,
    alignment: u64,
    width: u64,
    height: u32,
    depth_or_array_size: u16,
    mip_levels: u16,
    format: u32,
    sample_count: u32,
    sample_quality: u32,
    layout: u32,
    flags: u32,
}

unsafe fn query_d3d12_resource_desc(res: *mut c_void) -> Option<(u64, u32, u32)> {
    if res.is_null() {
        return None;
    }
    let vtbl = *(res.cast::<*const usize>());
    if vtbl.is_null() {
        return None;
    }
    // `ID3D12Resource::GetDesc` is vtable slot 10 (`+0x50`); MSVC x64 passes sret in `rdx`.
    type GetDescFn =
        unsafe extern "system" fn(*mut c_void, *mut D3d12ResourceDesc) -> *mut D3d12ResourceDesc;
    let get_desc: GetDescFn = std::mem::transmute(*vtbl.add(10));
    let mut desc: D3d12ResourceDesc = std::mem::zeroed();
    let _ = get_desc(res, &mut desc);
    Some((desc.width, desc.height, desc.format))
}

unsafe fn read_tex_res_and_state(tex: *const u8) -> (*mut c_void, u32) {
    if tex.is_null() {
        return (ptr::null_mut(), u32::MAX);
    }
    let res = *(tex.add(0x70).cast::<*mut c_void>());
    let state_ptr = *(tex.add(0x40).cast::<*const u8>());
    let tracker = if !state_ptr.is_null() {
        state_ptr
    } else {
        tex.add(0x30)
    };
    let state = *(tracker.add(0x18).cast::<u32>());
    (res, state)
}

unsafe fn with_active_cmd_list<R>(base: *const u8, f: impl FnOnce(*mut c_void) -> R) -> Option<R> {
    if base.is_null() {
        return None;
    }
    #[repr(C)]
    struct CmdListGuard {
        lock: *mut c_void,
        list: *mut c_void,
    }
    type AcquireFn = unsafe extern "C" fn(*mut CmdListGuard) -> *mut CmdListGuard;
    type ReleaseFn = unsafe extern "C" fn(*mut CmdListGuard);
    let acquire: AcquireFn = std::mem::transmute(base.add(ACQUIRE_ACTIVE_CMD_LIST_RVA));
    let release: ReleaseFn = std::mem::transmute(base.add(RELEASE_ACTIVE_CMD_LIST_RVA));
    let mut guard = CmdListGuard {
        lock: ptr::null_mut(),
        list: ptr::null_mut(),
    };
    let _ = acquire(&mut guard);
    let res = if !guard.list.is_null() {
        Some(f(guard.list))
    } else {
        None
    };
    release(&mut guard);
    res
}

unsafe fn probe_cmd_list(base: *const u8) -> *mut c_void {
    with_active_cmd_list(base, |list| list).unwrap_or(ptr::null_mut())
}

unsafe fn log_stage2_probe(renderer: *mut c_void, frame_params: *mut c_void) {
    let base = MODULE_BASE.load(Ordering::Acquire) as *const u8;
    if base.is_null() || renderer.is_null() {
        return;
    }
    let sc_w = *(base.add(0x3ae4680).cast::<u32>());
    let sc_h = *(base.add(0x3ae4684).cast::<u32>());
    let vp_x = *(base.add(0x3ae4688).cast::<u32>());
    let vp_y = *(base.add(0x3ae468c).cast::<u32>());
    let ren_w = *(base.add(0x3ae46a0).cast::<u32>());
    let ren_h = *(base.add(0x3ae46a4).cast::<u32>());
    let out_w = *(base.add(0x3ae46b8).cast::<u32>());
    let out_h = *(base.add(0x3ae46bc).cast::<u32>());
    let aa_next = *(base.add(0x38a6fa4).cast::<u32>());
    let aa_cur = *(base.add(0x38a6fa8).cast::<u32>());

    let r = renderer.cast::<u8>();
    let this_ren_w = *(r.add(0x678).cast::<u32>());
    let this_ren_h = *(r.add(0x67c).cast::<u32>());
    let holder = *(r.add(0x48).cast::<*const u8>());
    let (bb_idx, h_w, h_h, bb_res, bb_state, bb_desc) = if !holder.is_null() {
        let idx = *(holder.add(0x38).cast::<i32>());
        let hw = *(holder.add(0x40).cast::<u32>());
        let hh = *(holder.add(0x44).cast::<u32>());
        let tex = if (0..3).contains(&idx) {
            *(holder.add(0x8 + (idx as usize) * 8).cast::<*const u8>())
        } else {
            ptr::null()
        };
        let (res, st) = read_tex_res_and_state(tex);
        let desc = query_d3d12_resource_desc(res).unwrap_or((0, 0, 0));
        (idx, hw, hh, res as usize, st, desc)
    } else {
        (-1, 0, 0, 0, u32::MAX, (0, 0, 0))
    };

    let created_rt = *(r.add(0x448).cast::<*const *const u8>());
    let (cr_res, cr_state, cr_desc) = if !created_rt.is_null() {
        let tex = *created_rt;
        let (res, st) = read_tex_res_and_state(tex);
        let desc = query_d3d12_resource_desc(res).unwrap_or((0, 0, 0));
        (res as usize, st, desc)
    } else {
        (0, u32::MAX, (0, 0, 0))
    };

    let queue_mgr = *(base.add(0x38a6ce0).cast::<*const u8>());
    let queue = if !queue_mgr.is_null() {
        *(queue_mgr.add(0x10).cast::<usize>())
    } else {
        0
    };
    let cmd_list = probe_cmd_list(base) as usize;
    let (p00, p11, p20, p23) = if !frame_params.is_null() {
        let p = frame_params.cast::<u8>().add(0xd0).cast::<f64>();
        (*p.add(0), *p.add(5), *p.add(8), *p.add(11))
    } else {
        (0.0, 0.0, 0.0, 0.0)
    };
    log_line(&format!(
        "flat3d-aw2-proxy: STAGE2-PROBE sc={}x{} vp=({},{}) out={}x{} ren={}x{} this_ren={}x{} aa={}/{} proj=({:.4},{:.4},{:.4},{:.1}) holder_idx={} holder_wh={}x{} bb=0x{:x}({}x{} fmt={} st=0x{:x}) created_rt=0x{:x}(res=0x{:x} {}x{} fmt={} st=0x{:x}) queue=0x{:x} cmd_list=0x{:x}",
        sc_w, sc_h, vp_x, vp_y, out_w, out_h, ren_w, ren_h, this_ren_w, this_ren_h, aa_next, aa_cur,
        p00, p11, p20, p23,
        bb_idx, h_w, h_h, bb_res, bb_desc.0, bb_desc.1, bb_desc.2, bb_state,
        created_rt as usize, cr_res, cr_desc.0, cr_desc.1, cr_desc.2, cr_state,
        queue, cmd_list
    ));
}

unsafe fn log_present_probe(holder: *mut c_void) {
    let base = MODULE_BASE.load(Ordering::Acquire) as *const u8;
    if base.is_null() || holder.is_null() {
        return;
    }
    let h = holder.cast::<u8>();
    let idx = *(h.add(0x38).cast::<i32>());
    let tex = if (0..3).contains(&idx) {
        *(h.add(0x8 + (idx as usize) * 8).cast::<*const u8>())
    } else {
        ptr::null()
    };
    let (res, st) = read_tex_res_and_state(tex);
    let desc = query_d3d12_resource_desc(res).unwrap_or((0, 0, 0));
    let cmd_list = probe_cmd_list(base) as usize;
    log_line(&format!(
        "flat3d-aw2-proxy: PRESENT-PROBE idx={} bb=0x{:x}({}x{} fmt={} st=0x{:x}) cmd_list=0x{:x}",
        idx, res as usize, desc.0, desc.1, desc.2, st, cmd_list
    ));
}

fn current_live_control() -> LiveControl {
    LIVE_CONTROL
        .get()
        .and_then(|lock| lock.lock().ok())
        .map_or_else(LiveControl::default, |p| p.current())
}

fn poll_live_control() {
    let Some(lock) = LIVE_CONTROL.get() else {
        return;
    };
    let Ok(mut poller) = lock.lock() else {
        return;
    };
    if let Some(updated) = poller.poll_if_due() {
        log_line(&format!(
            "flat3d-aw2-proxy: M41 live control updated depth={} stereo_3d={} sbs={} seq={}",
            updated.depth, updated.stereo_3d, updated.sbs, updated.seq
        ));
        if !updated.sbs && !LOGGED_M40_SBS_OFF.swap(true, Ordering::AcqRel) {
            log_line(
                "flat3d-aw2-proxy: M40 sbs=0 requested live on Full-SBS swapchain; rendering single-pass 16:9 centre-view mirror until game restart shrinks swapchain",
            );
        }
    }
}

unsafe extern "C" fn detour_render_world(
    this: *mut c_void,
    frame_params: *mut c_void,
    dir_light: *mut c_void,
    frame_capture: *const c_void,
) -> u64 {
    let orig_addr = ORIG_RENDER_WORLD.load(Ordering::Acquire);
    let orig: RenderWorldFn = std::mem::transmute(orig_addr);

    let live = current_live_control();
    let stereo_state = STEREO_STATE
        .get()
        .and_then(|lock| lock.lock().ok())
        .map(|sm| {
            let cfg = sm.config().clone();
            let mode = sm.mode();
            (cfg, mode)
        });

    let Some((cfg, mode)) = stereo_state else {
        return orig(this, frame_params, dir_light, frame_capture);
    };
    if !cfg.enabled {
        return orig(this, frame_params, dir_light, frame_capture);
    }

    let base = MODULE_BASE.load(Ordering::Acquire) as *mut u8;
    let mut sbs_active = false;
    if !base.is_null() && !this.is_null() {
        let sc_w = *(base.add(0x3ae4680).cast::<u32>());
        let sc_h = *(base.add(0x3ae4684).cast::<u32>());
        if sc_w >= 3840 && sc_h >= 1080 {
            sbs_active = true;
            let eye_w = sc_w / 2;
            let eye_h = sc_h;
            // Cap internal render dimensions against logical 1920x1080 per eye so KDE Xwayland
            // fractional-scale inflation (5760x1620 -> 2880x1620 per eye) does not inflate the
            // internal 3D render from 1280x720 to 1920x1080 (2.25x pixel load).
            let logical_w = eye_w.min(cfg.eye_width());
            let logical_h = eye_h.min(cfg.sbs_height);
            let (target_ren_w, target_ren_h) = cfg.scaled_eye_render_size(logical_w, logical_h);
            // Render each eye at half swapchain width and position `endOfFrame` on the right half
            // `[eye_w..sc_w)` so Left can be blitted cleanly into `[0..eye_w)` at Present.
            *(base.add(0x3ae46b8).cast::<u32>()) = eye_w;
            *(base.add(0x3ae46bc).cast::<u32>()) = eye_h;
            *(base.add(0x3ae4688).cast::<u32>()) = eye_w;
            *(base.add(0x3ae468c).cast::<u32>()) = 0;

            let ren_w_ptr = this.cast::<u8>().add(0x678).cast::<u32>();
            let ren_h_ptr = this.cast::<u8>().add(0x67c).cast::<u32>();
            if *ren_w_ptr != target_ren_w || *ren_h_ptr != target_ren_h {
                *ren_w_ptr = target_ren_w;
                *ren_h_ptr = target_ren_h;
            }
        }
    }
    // Only run Full-SBS stereo/centre-view mirror when the swapchain is in Full-SBS 3D mode
    // (`>= 3840x1080`) so launching on a flat `1920x1080` monitor stays flat at full frame rate.
    if !sbs_active {
        return orig(this, frame_params, dir_light, frame_capture);
    }

    // Effective IPD integrates `flat3d-aw2.ini` base IPD, live `FLAT3D_LIVE_CONTROL` depth/toggles,
    // and `VK_F8`/`VK_F9` mode switches. On a Full-SBS swapchain, `effective_ipd_m == 0.0` (e.g.
    // `depth == 0`, `stereo-3d == 0`, `sbs == 0`, or `ShiftMode::Flat`) runs the single-pass 16:9
    // centre-view mirror (~2x FPS, 0 px disparity in both eyes) instead of a split 32:9 image.
    let eff_ipd_mm = if mode == ShiftMode::TwoView {
        live.effective_ipd_mm(cfg.ipd_mm)
    } else {
        0.0
    };
    let ipd_m = eff_ipd_mm * 0.001;
    let conv_m = cfg.convergence_m;

    let frame_params_backup = if !frame_params.is_null() {
        let fp_slice =
            std::slice::from_raw_parts(frame_params.cast::<u8>(), MIN_FRAME_PARAMS_SPAN_BYTES);
        FrameParamsSnapshot::read_from(fp_slice)
    } else {
        None
    };

    // Single-pass 16:9 centre-view mirror on Full-SBS swapchain (`M41` flat / `depth == 0` /
    // `stereo-3d == 0` / `ShiftMode::Flat`). Leaves `LEFT_EYE_CAPTURED = false` so
    // `detour_render_hud` draws `16:9` HUD once and mirrors the combined world+HUD into both eyes.
    if mode == ShiftMode::Flat || (mode == ShiftMode::TwoView && ipd_m <= 1e-6) {
        if let Some(ref snap) = frame_params_backup {
            let fp_slice = std::slice::from_raw_parts_mut(
                frame_params.cast::<u8>(),
                MIN_FRAME_PARAMS_SPAN_BYTES,
            );
            let _ = snap.write_eye_shifted_into(fp_slice, Eye::Left, 0.0, conv_m, sbs_active);
        }
        LEFT_EYE_CAPTURED.store(false, Ordering::Release);
        LEFT_HUD_BAKED.store(false, Ordering::Release);
        let ret = orig(this, frame_params, dir_light, frame_capture);
        if let Some(ref snap) = frame_params_backup {
            let fp_slice = std::slice::from_raw_parts_mut(
                frame_params.cast::<u8>(),
                MIN_FRAME_PARAMS_SPAN_BYTES,
            );
            let _ = snap.write_into(fp_slice);
        }
        if !LOGGED_FLAT_MIRROR.swap(true, Ordering::AcqRel) {
            log_line(
                "flat3d-aw2-proxy: M41 single-pass 16:9 centre-view mirror active on Full-SBS swapchain",
            );
        }
        return ret;
    }

    if mode != ShiftMode::TwoView {
        return orig(this, frame_params, dir_light, frame_capture);
    }

    // W4 (#300, ruling 78): render both real views (Eye::Left then Eye::Right) in the same frame.
    // Signal Northlight's FSR3/TAA-only temporal reset byte (`0x3b6f3cb`, decoded from `0x22672fd`,
    // 8 xrefs) before each eye so FSR3 history never bleeds across eyes while volumetric fog, GI,
    // and SSR temporal buffers remain smooth (zero "television static").
    let fsr3_rva = FSR3_RESET_FLAG_RVA.load(Ordering::Acquire);
    let reset_flag_ptr = if !base.is_null() && fsr3_rva != 0 {
        Some(base.add(fsr3_rva))
    } else {
        None
    };
    if let Some(p) = reset_flag_ptr {
        *p = 1;
    }

    let mut left_shear = None;
    if let Some(ref snap) = frame_params_backup {
        let fp_slice =
            std::slice::from_raw_parts_mut(frame_params.cast::<u8>(), MIN_FRAME_PARAMS_SPAN_BYTES);
        left_shear = snap.write_eye_shifted_into(fp_slice, Eye::Left, ipd_m, conv_m, sbs_active);
    }
    if let Some(lock) = STEREO_STATE.get() {
        if let Ok(mut sm) = lock.lock() {
            sm.set_two_view_eye(Some(Eye::Left));
        }
    }
    IN_TWO_VIEW_PASS1.store(true, Ordering::Release);
    let _left_ret = orig(this, frame_params, dir_light, frame_capture);
    IN_TWO_VIEW_PASS1.store(false, Ordering::Release);

    if !LOGGED_STAGE2_PROBE.swap(true, Ordering::AcqRel) {
        log_stage2_probe(this, frame_params);
        if let Some(ref snap) = frame_params_backup {
            let l_vp =
                std::slice::from_raw_parts(frame_params.cast::<u8>().add(0xb8).cast::<f64>(), 3);
            log_line(&format!(
                "flat3d-aw2-proxy: STEREO-SHIFT left_shear={left_shear:?} center_vp=({:.4},{:.4},{:.4}) left_vp=({:.4},{:.4},{:.4}) ipd_m={:.4} conv_m={:.2}",
                snap.view_to_world[9],
                snap.view_to_world[10],
                snap.view_to_world[11],
                l_vp[0],
                l_vp[1],
                l_vp[2],
                ipd_m,
                conv_m
            ));
        }
    }

    if sbs_active && !this.is_null() && !base.is_null() {
        // App Opt #1: Bake Eye::Left's 1920x1080 HUD directly onto `m_pCreatedColorTarget` before
        // `capture_left_eye` once `renderHUD` has been observed on this session. This eliminates
        // 4 full-screen `1920x1080` `CopyResource` passes, 8 D3D12 barriers, and `right_eye_tex`
        // every frame (`renderHUD` submits idempotent Coherent + 2D UI draw lists cleared later
        // by `endOfFrame`).
        let mut left_hud_done = false;
        if HUD_SEEN.load(Ordering::Acquire) {
            let hud_orig_addr = ORIG_RENDER_HUD.load(Ordering::Acquire);
            if hud_orig_addr != 0 {
                let sc_w_ptr = base.add(0x3ae4680).cast::<u32>();
                let saved_sc_w = *sc_w_ptr;
                if saved_sc_w >= 3840 {
                    *sc_w_ptr = saved_sc_w / 2;
                    let hud_orig: RenderHudFn = std::mem::transmute(hud_orig_addr);
                    hud_orig(this);
                    *sc_w_ptr = saved_sc_w;
                    left_hud_done = true;
                }
            }
        }
        LEFT_HUD_BAKED.store(left_hud_done, Ordering::Release);

        let created_rt = *(this.cast::<u8>().add(0x448).cast::<*const *const u8>());
        if !created_rt.is_null() {
            let tex = *created_rt;
            let (res, st) = read_tex_res_and_state(tex);
            let ok = with_active_cmd_list(base, |cmd_list| {
                sbs_d3d12::capture_left_eye(cmd_list, res, st)
            })
            .unwrap_or(false);
            LEFT_EYE_CAPTURED.store(ok, Ordering::Release);
            if ok {
                HAS_VALID_LEFT_TEX.store(true, Ordering::Release);
            }
        }
    }

    if let Some(p) = reset_flag_ptr {
        *p = 1;
    }
    if let Some(ref snap) = frame_params_backup {
        let fp_slice =
            std::slice::from_raw_parts_mut(frame_params.cast::<u8>(), MIN_FRAME_PARAMS_SPAN_BYTES);
        let _ = snap.write_eye_shifted_into(fp_slice, Eye::Right, ipd_m, conv_m, sbs_active);
    }
    if let Some(lock) = STEREO_STATE.get() {
        if let Ok(mut sm) = lock.lock() {
            sm.set_two_view_eye(Some(Eye::Right));
        }
    }
    let right_ret = orig(this, frame_params, dir_light, frame_capture);

    if let Some(ref snap) = frame_params_backup {
        let fp_slice =
            std::slice::from_raw_parts_mut(frame_params.cast::<u8>(), MIN_FRAME_PARAMS_SPAN_BYTES);
        let _ = snap.write_into(fp_slice);
    }

    if let Some(lock) = STEREO_STATE.get() {
        if let Ok(mut sm) = lock.lock() {
            sm.set_two_view_eye(None);
        }
    }
    let frames = TWO_VIEW_FRAMES.fetch_add(1, Ordering::Relaxed) + 1;
    let start_lock = FPS_WINDOW_START.get_or_init(|| Mutex::new(std::time::Instant::now()));
    if frames == 1 {
        if let Ok(mut t) = start_lock.lock() {
            *t = std::time::Instant::now();
        }
        let sdr_gamma = if !base.is_null() {
            *(base.add(0x3755788).cast::<f32>())
        } else {
            0.0
        };
        log_line(&format!(
            "flat3d-aw2-proxy: W4 two-view renderWorld frame=1 (L+R rendered in same frame, sbs={sbs_active}, sdr_gamma={sdr_gamma:.4})"
        ));
    } else if frames.is_multiple_of(300) {
        let fps = start_lock
            .lock()
            .ok()
            .map(|mut t| {
                let now = std::time::Instant::now();
                let secs = now.duration_since(*t).as_secs_f64();
                *t = now;
                if secs > 0.001 {
                    300.0 / secs
                } else {
                    0.0
                }
            })
            .unwrap_or(0.0);
        log_line(&format!(
            "flat3d-aw2-proxy: W4 two-view renderWorld frame={frames} ({fps:.1} real fps)"
        ));
    }
    right_ret
}

/// Preserves Northlight's render-submission Queue A (`[this+0x48]`, `u32` count `[this+0x50]`)
/// and Queue B (`[this+0x38]`, `u32` count `[this+0x40]`) across Pass 1 -> Pass 2 in two-view
/// stereo (`0x23480f0`, callee #4 of `p25` `0x2234670`).
///
/// Normally `0x23480f0` zeroes `[this+0x50]` and `[this+0x40]` after draining both queues on
/// Pass 1, leaving Pass 2 with empty queues (causing Cauldron Lake ground water puddles and queued
/// surface decals to disappear from Pass 2). On Pass 1 we also snapshot and restore each Queue-A
/// element's append cursor (`u32 [obj+0x938]`) so Pass 2 replays the identical slots cleanly
/// without double-appending, then drains both queues to `0` at the end of Pass 2.
unsafe extern "C" fn detour_submission_queue_drain(this: *mut c_void, arg1: *mut c_void) {
    let orig_addr = ORIG_SUBMISSION_QUEUE_DRAIN.load(Ordering::Acquire);
    let orig: SubmissionQueueDrainFn = std::mem::transmute(orig_addr);

    if !IN_TWO_VIEW_PASS1.load(Ordering::Acquire) || this.is_null() {
        orig(this, arg1);
        return;
    }

    let base = this.cast::<u8>();
    let qa_ptr = *(base.add(0x48).cast::<*const *mut u8>());
    let qa_count = *(base.add(0x50).cast::<u32>());
    let qb_count = *(base.add(0x40).cast::<u32>());

    thread_local! {
        static QA_CURSORS: std::cell::RefCell<Vec<(*mut u8, u32)>> =
            std::cell::RefCell::new(Vec::with_capacity(64));
    }

    QA_CURSORS.with(|cell| {
        let mut saved_qa_cursors = cell.borrow_mut();
        saved_qa_cursors.clear();
        if !qa_ptr.is_null() && qa_count > 0 && qa_count <= 4096 {
            for i in 0..(qa_count as usize) {
                let obj = *qa_ptr.add(i);
                if !obj.is_null() {
                    let cursor = *(obj.add(0x938).cast::<u32>());
                    saved_qa_cursors.push((obj, cursor));
                }
            }
        }

        orig(this, arg1);

        for &(obj, cursor) in saved_qa_cursors.iter() {
            *(obj.add(0x938).cast::<u32>()) = cursor;
        }
    });
    *(base.add(0x50).cast::<u32>()) = qa_count;
    *(base.add(0x40).cast::<u32>()) = qb_count;

    if (qa_count > 0 || qb_count > 0) && !LOGGED_QUEUE_REPLAY.swap(true, Ordering::AcqRel) {
        log_line(&format!(
            "flat3d-aw2-proxy: W4 preserved Pass-1 submission queues for Pass 2 (qA={qa_count}, qB={qb_count})"
        ));
    }
}

/// Preserves Northlight's render-graph Queue C (`[this+0x28]`, `u32` count `[this+0x30]`) across
/// Pass 1 -> Pass 2 in two-view stereo (`0x2348390`, called at `renderWorldInternal` epilogue
/// right before `RenderGraph::Execute`).
///
/// Normally `0x2348390` registers Queue C's custom render-graph passes + dependency edges into
/// the render graph and then zeroes `[this+0x30] = 0`, leaving Pass 2 with zero Queue-C passes
/// (dropping ground water puddles and foreground particles in Pass 2). On Pass 1 we preserve
/// `[this+0x28]` / `[this+0x30]` so Pass 2 registers the identical Queue-C passes and drains
/// `[this+0x30]` cleanly to `0`.
unsafe extern "C" fn detour_rg_queue_c_drain(this: *mut c_void, arg1: *mut c_void) {
    let orig_addr = ORIG_RG_QUEUE_C_DRAIN.load(Ordering::Acquire);
    let orig: SubmissionQueueDrainFn = std::mem::transmute(orig_addr);

    if !IN_TWO_VIEW_PASS1.load(Ordering::Acquire) || this.is_null() {
        orig(this, arg1);
        return;
    }

    let base = this.cast::<u8>();
    let qc_ptr = *(base.add(0x28).cast::<usize>());
    let qc_count = *(base.add(0x30).cast::<u32>());

    orig(this, arg1);

    *(base.add(0x28).cast::<usize>()) = qc_ptr;
    *(base.add(0x30).cast::<u32>()) = qc_count;

    if qc_count > 0 && !LOGGED_QC_REPLAY.swap(true, Ordering::AcqRel) {
        log_line(&format!(
            "flat3d-aw2-proxy: W4 preserved Pass-1 Queue C for Pass 2 (qC={qc_count})"
        ));
    }
}

/// W5 (`#301`) Full-SBS HUD, menu, and Bink video isolation/duplication detour on
/// `rend::RendererInterface::renderHUD` (`0x223aa00`):
///
/// 1. Temporarily narrows `sc_w` (`0x3ae4680`) from `3840 -> 1920` for the duration of `renderHUD`
///    so Coherent Gameface (`[this+0x5a8]->vtable[1](&0x3ae4680)`) and Northlight's 2D UI scissor
///    (`0x220b323`) size and lay out every HUD element, menu, and prompt inside `1920x1080`
///    instead of clipping off the right edge.
/// 2. On 3D gameplay frames (`LEFT_EYE_CAPTURED == true`), swaps `left_eye_tex` into
///    `m_pCreatedColorTarget`, runs `orig(this)` for `Eye::Left`, restores `Eye::Right`, and runs
///    `orig(this)` for `Eye::Right` so both eyes receive pixel-identical `0 px` disparity HUD.
/// 3. On menu / loading / Bink FMV frames (`LEFT_EYE_CAPTURED == false`), ensures `out = 1920x1080`
///    and `vp = (1920, 0)`, runs `orig(this)` once, and captures `m_pCreatedColorTarget` into
///    `left_eye_tex` so both eyes display the identical flat `16:9` menu/FMV at `0 px` disparity.
unsafe extern "C" fn detour_render_hud(this: *mut c_void) {
    let orig_addr = ORIG_RENDER_HUD.load(Ordering::Acquire);
    let orig: RenderHudFn = std::mem::transmute(orig_addr);

    let hud_sbs_enabled = STEREO_STATE
        .get()
        .and_then(|lock| lock.lock().ok())
        .is_some_and(|sm| {
            sm.config().enabled && matches!(sm.mode(), ShiftMode::TwoView | ShiftMode::Flat)
        });

    let base = MODULE_BASE.load(Ordering::Acquire) as *mut u8;
    if !hud_sbs_enabled || base.is_null() || this.is_null() {
        orig(this);
        return;
    }

    let sc_w_ptr = base.add(0x3ae4680).cast::<u32>();
    let sc_w = *sc_w_ptr;
    let sc_h = *(base.add(0x3ae4684).cast::<u32>());
    if sc_w < 3840 || sc_h < 1080 {
        orig(this);
        return;
    }

    let eye_w = sc_w / 2;
    let eye_h = sc_h;
    *(base.add(0x3ae46b8).cast::<u32>()) = eye_w;
    *(base.add(0x3ae46bc).cast::<u32>()) = eye_h;
    *(base.add(0x3ae4688).cast::<u32>()) = eye_w;
    *(base.add(0x3ae468c).cast::<u32>()) = 0;

    // Report `1920x1080` display width to Coherent Gameface (`0x223b7a0`) and 2D UI scissor
    // (`0x220b323`) while `renderHUD` executes, then restore `3840` immediately on return.
    *sc_w_ptr = eye_w;

    HUD_SEEN.store(true, Ordering::Release);
    if LEFT_EYE_CAPTURED.load(Ordering::Acquire) {
        if LEFT_HUD_BAKED.swap(false, Ordering::AcqRel) {
            // Eye::Left already received its 1920x1080 HUD before `capture_left_eye`; draw
            // Eye::Right's HUD once in-place with zero intermediate `CopyResource` swaps.
            orig(this);
            if !LOGGED_HUD_DUPLICATION.swap(true, Ordering::AcqRel) {
                log_line(&format!(
                    "flat3d-aw2-proxy: W5 HUD direct-baked to both {eye_w}x{eye_h} eyes (zero-swap fast path, sc_w clamped {sc_w}->{eye_w})"
                ));
            }
        } else {
            let created_rt = *(this.cast::<u8>().add(0x448).cast::<*const *const u8>());
            let mut swapped = false;
            if !created_rt.is_null() {
                let tex = *created_rt;
                let (res, st) = read_tex_res_and_state(tex);
                swapped = with_active_cmd_list(base, |cmd_list| {
                    sbs_d3d12::swap_in_left_eye_for_hud(cmd_list, res, st)
                })
                .unwrap_or(false);
            }
            if swapped {
                // Draw 1920x1080 HUD onto Eye::Left inside `m_pCreatedColorTarget`.
                orig(this);

                let created_rt_after = *(this.cast::<u8>().add(0x448).cast::<*const *const u8>());
                if !created_rt_after.is_null() {
                    let tex = *created_rt_after;
                    let (res, st) = read_tex_res_and_state(tex);
                    let _ = with_active_cmd_list(base, |cmd_list| {
                        sbs_d3d12::restore_right_eye_after_left_hud(cmd_list, res, st)
                    });
                }
                // Draw identical 1920x1080 HUD onto Eye::Right inside `m_pCreatedColorTarget`.
                orig(this);

                if !LOGGED_HUD_DUPLICATION.swap(true, Ordering::AcqRel) {
                    log_line(&format!(
                        "flat3d-aw2-proxy: W5 HUD duplicated to both {eye_w}x{eye_h} eyes (sc_w clamped {sc_w}->{eye_w} during renderHUD)"
                    ));
                }
            } else {
                orig(this);
            }
        }
    } else {
        // Menu / loading / Bink FMV frame (`renderWorld` did not run): render once at 1920x1080
        // and mirror `m_pCreatedColorTarget` to Left eye for 0 px screen-plane parity.
        orig(this);
        let created_rt = *(this.cast::<u8>().add(0x448).cast::<*const *const u8>());
        if !created_rt.is_null() {
            let tex = *created_rt;
            let (res, st) = read_tex_res_and_state(tex);
            let ok = with_active_cmd_list(base, |cmd_list| {
                sbs_d3d12::capture_left_eye(cmd_list, res, st)
            })
            .unwrap_or(false);
            LEFT_EYE_CAPTURED.store(ok, Ordering::Release);
            if ok {
                HAS_VALID_LEFT_TEX.store(true, Ordering::Release);
            }
        }
    }

    *sc_w_ptr = sc_w;
}

/// Clamps super-ultrawide (`32:9`, e.g. `3840x1080`) Coherent Gameface view creation widths to
/// single-eye `16:9` (`1920x1080`) in `TwoView` mode (`W5`, `#301`).
unsafe extern "C" fn detour_coherent_create_view(
    this: *mut c_void,
    desc: *mut c_void,
    flags: u32,
    mut width: i32,
    mut height: i32,
    extra: *mut c_void,
) -> i32 {
    let orig: CoherentCreateViewFn =
        std::mem::transmute(ORIG_COHERENT_CREATE_VIEW.load(Ordering::Acquire));
    let eye_dims = STEREO_STATE
        .get()
        .and_then(|lock| lock.lock().ok())
        .and_then(|sm| {
            if sm.config().enabled && matches!(sm.mode(), ShiftMode::TwoView | ShiftMode::Flat) {
                Some((
                    sm.config().eye_width() as i32,
                    sm.config().sbs_height as i32,
                ))
            } else {
                None
            }
        });
    let orig_w = width;
    let orig_h = height;
    let mut clamped = false;
    let mut sys_w_before = 0i32;
    let mut sys_w_after = 0i32;
    if let Some((eye_w, eye_h)) = eye_dims {
        if !this.is_null() {
            let sys_w_ptr = this.cast::<u8>().add(0x30).cast::<i32>();
            let sys_h_ptr = this.cast::<u8>().add(0x34).cast::<i32>();
            let sw = *sys_w_ptr;
            let sh = *sys_h_ptr;
            sys_w_before = sw;
            if sw >= 2560 && sh > 0 && (f64::from(sw) / f64::from(sh)) > 2.4 {
                *sys_w_ptr = sw / 2;
                clamped = true;
            }
            sys_w_after = *sys_w_ptr;
        }
        if width >= 2560 && height > 0 && (f64::from(width) / f64::from(height)) > 2.4 {
            width /= 2;
            clamped = true;
        } else if width <= 0 && flags != 0 {
            width = eye_w;
            if height <= 0 {
                height = eye_h;
            }
        }
    }
    if clamped && !LOGGED_COHERENT_CLAMP.swap(true, Ordering::AcqRel) {
        log_line(&format!(
            "flat3d-aw2-proxy: W5 Coherent createView clamped 32:9 -> 16:9 per eye (sys_w={sys_w_before}->{sys_w_after}, req={orig_w}x{orig_h}->{width}x{height})"
        ));
    }
    orig(this, desc, flags, width, height, extra)
}

/// Clamps super-ultrawide (`32:9`, e.g. `3840x1080`) Coherent Gameface `View::Resize` widths to
/// single-eye `16:9` (`1920x1080`) across all 4 resize call sites (`W5`, `#301`).
unsafe extern "C" fn detour_coherent_resize_view(
    this: *mut c_void,
    view: *mut c_void,
    mut width: i32,
    height: i32,
    flags: u32,
) {
    let orig: CoherentResizeViewFn =
        std::mem::transmute(ORIG_COHERENT_RESIZE_VIEW.load(Ordering::Acquire));
    let clamp_sbs = STEREO_STATE
        .get()
        .and_then(|lock| lock.lock().ok())
        .is_some_and(|sm| {
            sm.config().enabled && matches!(sm.mode(), ShiftMode::TwoView | ShiftMode::Flat)
        });
    if clamp_sbs {
        if !this.is_null() {
            let sys_w_ptr = this.cast::<u8>().add(0x30).cast::<i32>();
            let sys_h_ptr = this.cast::<u8>().add(0x34).cast::<i32>();
            let sw = *sys_w_ptr;
            let sh = *sys_h_ptr;
            if sw >= 2560 && sh > 0 && (f64::from(sw) / f64::from(sh)) > 2.4 {
                *sys_w_ptr = sw / 2;
            }
        }
        if width >= 2560 && height > 0 && (f64::from(width) / f64::from(height)) > 2.4 {
            width /= 2;
        }
    }
    orig(this, view, width, height, flags);
}

unsafe extern "C" fn detour_render_world_internal(
    this: *mut c_void,
    current_view: *mut u8,
    prev_view: *mut u8,
    dir_light: *mut c_void,
    frame_capture: *const c_void,
) -> u64 {
    let orig_addr = ORIG_RENDER_WORLD_INTERNAL.load(Ordering::Acquire);
    let orig: RenderWorldInternalFn = std::mem::transmute(orig_addr);

    let _world_scope = enter_render_world_internal();
    let mut prev_backup = None;

    if !current_view.is_null() {
        if let Some(lock) = STEREO_STATE.get() {
            if let Ok(mut sm) = lock.lock() {
                let cur_slice = std::slice::from_raw_parts_mut(current_view, MIN_VIEW_SPAN_BYTES);
                let prev_slice = if !prev_view.is_null() && prev_view != current_view {
                    Some(std::slice::from_raw_parts_mut(
                        prev_view,
                        MIN_VIEW_SPAN_BYTES,
                    ))
                } else {
                    None
                };
                prev_backup =
                    sm.on_render_world_internal(current_view as usize, cur_slice, prev_slice);
            }
        }
    }

    let ret = orig(this, current_view, prev_view, dir_light, frame_capture);

    if let Some(backup) = prev_backup {
        if !prev_view.is_null() && prev_view != current_view {
            let prev_slice = std::slice::from_raw_parts_mut(prev_view, MIN_VIEW_SPAN_BYTES);
            backup.write_into(prev_slice);
        }
    }
    ret
}

unsafe extern "C" fn detour_set_world_to_view(this: *mut u8, matrix: *const c_void) -> *mut u8 {
    let orig: ViewSetMatrixFn = std::mem::transmute(ORIG_SET_WORLD_TO_VIEW.load(Ordering::Acquire));
    let ret = orig(this, matrix);
    if !this.is_null() {
        if let Some(lock) = STEREO_STATE.get() {
            if let Ok(mut sm) = lock.lock() {
                let slice = std::slice::from_raw_parts_mut(this, MIN_VIEW_SPAN_BYTES);
                sm.on_view_transform_setter(this as usize, slice);
            }
        }
    }
    ret
}

unsafe extern "C" fn detour_set_view_to_world(this: *mut u8, matrix: *const c_void) -> *mut u8 {
    let orig: ViewSetMatrixFn = std::mem::transmute(ORIG_SET_VIEW_TO_WORLD.load(Ordering::Acquire));
    let ret = orig(this, matrix);
    if !this.is_null() {
        if let Some(lock) = STEREO_STATE.get() {
            if let Ok(mut sm) = lock.lock() {
                let slice = std::slice::from_raw_parts_mut(this, MIN_VIEW_SPAN_BYTES);
                sm.on_view_transform_setter(this as usize, slice);
            }
        }
    }
    ret
}

unsafe extern "C" fn detour_set_view_to_clip(this: *mut u8, matrix: *const c_void) -> *mut u8 {
    let orig: ViewSetMatrixFn = std::mem::transmute(ORIG_SET_VIEW_TO_CLIP.load(Ordering::Acquire));
    let ret = orig(this, matrix);
    if !this.is_null() {
        if let Some(lock) = STEREO_STATE.get() {
            if let Ok(sm) = lock.lock() {
                let slice = std::slice::from_raw_parts_mut(this, MIN_VIEW_SPAN_BYTES);
                sm.on_view_to_clip_setter(slice);
            }
        }
    }
    ret
}

fn poll_hotkeys() {
    let fn_addr = match GET_ASYNC_KEY_STATE_FN.load(Ordering::Acquire) {
        0 => {
            let user32: Vec<u16> = "user32.dll\0".encode_utf16().collect();
            // SAFETY: `user32` is NUL-terminated UTF-16; `GetModuleHandleW` never loads new DLLs if
            // `user32.dll` is not mapped yet.
            let module = unsafe { GetModuleHandleW(user32.as_ptr()) };
            if module.is_null() {
                return;
            }
            // SAFETY: `module` is valid and symbol string is NUL-terminated ASCII.
            let resolved = unsafe { GetProcAddress(module, c"GetAsyncKeyState".as_ptr().cast()) }
                .map_or(1, |f| f as usize);
            GET_ASYNC_KEY_STATE_FN.store(resolved, Ordering::Release);
            resolved
        }
        cached => cached,
    };
    if fn_addr <= 1 {
        return;
    }
    // SAFETY: `fn_addr` is `user32.dll!GetAsyncKeyState`.
    let get_key: GetAsyncKeyStateFn = unsafe { std::mem::transmute(fn_addr) };
    // SAFETY: querying virtual key states has no memory preconditions.
    let f8_down = unsafe { (get_key(VK_F8) as u16 & 0x8000) != 0 };
    // SAFETY: querying virtual key states has no memory preconditions.
    let f9_down = unsafe { (get_key(VK_F9) as u16 & 0x8000) != 0 };

    let was_f8 = PREV_F8_DOWN.swap(f8_down, Ordering::AcqRel);
    let was_f9 = PREV_F9_DOWN.swap(f9_down, Ordering::AcqRel);

    if (f8_down && !was_f8) || (f9_down && !was_f9) {
        if let Some(lock) = STEREO_STATE.get() {
            if let Ok(mut sm) = lock.lock() {
                let next = if f8_down && !was_f8 {
                    sm.on_hotkey_f8()
                } else {
                    sm.on_hotkey_f9()
                };
                log_line(&format!(
                    "flat3d-aw2-proxy: hotkey switched ShiftMode -> {} (frame {})",
                    next.as_str(),
                    sm.frame_index()
                ));
            }
        }
    }
}

// Minimal raw DXGI COM ABI definitions for `[[rcx]+8]` swapchain inspection with zero external
// crate dependencies.

#[repr(C)]
struct Guid {
    data1: u32,
    data2: u16,
    data3: u16,
    data4: [u8; 8],
}

#[repr(C)]
struct DxgiModeDesc {
    width: u32,
    height: u32,
    refresh_num: u32,
    refresh_den: u32,
    format: u32,
    scanline_ordering: u32,
    scaling: u32,
}

#[repr(C)]
struct DxgiSampleDesc {
    count: u32,
    quality: u32,
}

#[repr(C)]
struct DxgiSwapChainDesc {
    buffer_desc: DxgiModeDesc,
    sample_desc: DxgiSampleDesc,
    buffer_usage: u32,
    buffer_count: u32,
    output_window: *mut c_void,
    windowed: i32,
    swap_effect: u32,
    flags: u32,
}

#[repr(C)]
struct IdxgiSwapChainVtbl {
    query_interface: unsafe extern "system" fn(*mut c_void, *const Guid, *mut *mut c_void) -> i32,
    add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
    set_private_data: *const c_void,
    set_private_data_interface: *const c_void,
    get_private_data: *const c_void,
    get_parent: *const c_void,
    get_device: unsafe extern "system" fn(*mut c_void, *const Guid, *mut *mut c_void) -> i32,
    present: *const c_void,
    get_buffer: unsafe extern "system" fn(*mut c_void, u32, *const Guid, *mut *mut c_void) -> i32,
    set_fullscreen_state: *const c_void,
    get_fullscreen_state: *const c_void,
    get_desc: unsafe extern "system" fn(*mut c_void, *mut DxgiSwapChainDesc) -> i32,
}

#[derive(Default)]
struct SwapchainTracker {
    last_swapchain: usize,
    last_width: u32,
    last_height: u32,
    last_format: u32,
}

/// Extracts `IDXGISwapChain*` from `[[device_util]+8]` (verified in `docs/hooks/epic-alan-wake-2.md`
/// row 7: `0x204b4e0` calls `Present` `+0x40` on `[[rcx]+8]`, below `sl.interposer.dll`) and queries
/// its live backbuffer dimensions (`3840x1080` in Xreal One Pro 3D mode vs `1920x1080` in normal).
unsafe fn query_swapchain_from_device_util(
    device_util: *mut c_void,
) -> Option<(*mut c_void, DxgiSwapChainDesc)> {
    if device_util.is_null() {
        return None;
    }
    let inner = *(device_util.cast::<*mut u8>());
    if inner.is_null() {
        return None;
    }
    let swapchain = *(inner.add(8).cast::<*mut c_void>());
    if swapchain.is_null() {
        return None;
    }
    let vtbl = *(swapchain.cast::<*const IdxgiSwapChainVtbl>());
    if vtbl.is_null() {
        return None;
    }
    let mut desc: DxgiSwapChainDesc = std::mem::zeroed();
    let hr = ((*vtbl).get_desc)(swapchain, &mut desc);
    if hr < 0 || desc.buffer_desc.width == 0 || desc.buffer_desc.height == 0 {
        return None;
    }
    Some((swapchain, desc))
}

unsafe fn record_present_swapchain(swapchain: *mut c_void, desc: &DxgiSwapChainDesc) {
    let Some(lock) = SWAPCHAIN_TRACKER.get() else {
        return;
    };
    let Ok(mut ret) = lock.lock() else {
        return;
    };
    let sc_addr = swapchain as usize;
    if ret.last_swapchain != sc_addr
        || ret.last_width != desc.buffer_desc.width
        || ret.last_height != desc.buffer_desc.height
    {
        ret.last_swapchain = sc_addr;
        ret.last_width = desc.buffer_desc.width;
        ret.last_height = desc.buffer_desc.height;
        ret.last_format = desc.buffer_desc.format;
        log_line(&format!(
            "flat3d-aw2-proxy: swapchain 0x{sc_addr:x} active {}x{} fmt={} buffers={}",
            desc.buffer_desc.width,
            desc.buffer_desc.height,
            desc.buffer_desc.format,
            desc.buffer_count
        ));
    }
}

static LAST_WINDOW_SYNC_FRAME: AtomicU64 = AtomicU64::new(0);

unsafe extern "system" fn find_sbs_monitor_cb(
    hmon: *mut c_void,
    _hdc: *mut c_void,
    _lprect: *mut WinRect,
    lparam: isize,
) -> i32 {
    if lparam == 0 || hmon.is_null() {
        return 1;
    }
    const USER32_UTF16: &[u16] = &[
        b'u' as u16,
        b's' as u16,
        b'e' as u16,
        b'r' as u16,
        b'3' as u16,
        b'2' as u16,
        b'.' as u16,
        b'd' as u16,
        b'l' as u16,
        b'l' as u16,
        0,
    ];
    let user32 = GetModuleHandleW(USER32_UTF16.as_ptr());
    if user32.is_null() {
        return 1;
    }
    let Some(p_info) = GetProcAddress(user32, c"GetMonitorInfoW".as_ptr().cast::<u8>()) else {
        return 1;
    };
    type GetMonitorInfoWFn = unsafe extern "system" fn(*mut c_void, *mut WinMonitorInfo) -> i32;
    let get_monitor_info_w: GetMonitorInfoWFn = std::mem::transmute(p_info);
    let mut mi = WinMonitorInfo {
        cb_size: std::mem::size_of::<WinMonitorInfo>() as u32,
        rc_monitor: WinRect {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        },
        rc_work: WinRect {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        },
        dw_flags: 0,
    };
    if get_monitor_info_w(hmon, &mut mi) != 0 {
        let _ = clamp_inflated_32_9_rect(&mut mi.rc_monitor);
        let w = mi.rc_monitor.right.saturating_sub(mi.rc_monitor.left);
        let h = mi.rc_monitor.bottom.saturating_sub(mi.rc_monitor.top);
        if w >= 3840 && h >= 1080 && w >= h.saturating_mul(3) {
            *(lparam as *mut WinRect) = mi.rc_monitor;
            return 0;
        }
    }
    1
}

unsafe fn sync_aw2_window_to_live_sbs(desc: &DxgiSwapChainDesc, frame: u64) {
    let hwnd = desc.output_window;
    if hwnd.is_null() {
        return;
    }
    let want_sbs = current_live_control().sbs;
    let cur_sbs = desc.buffer_desc.width >= 3840 && desc.buffer_desc.height >= 1080;
    if want_sbs == cur_sbs {
        return;
    }
    let last = LAST_WINDOW_SYNC_FRAME.load(Ordering::Relaxed);
    if last != 0 && frame < last.saturating_add(45) {
        return;
    }

    type MonitorFromWindowFn = unsafe extern "system" fn(*mut c_void, u32) -> *mut c_void;
    type GetMonitorInfoWFn = unsafe extern "system" fn(*mut c_void, *mut WinMonitorInfo) -> i32;
    type EnumDisplayMonitorsFn = unsafe extern "system" fn(
        *mut c_void,
        *const WinRect,
        unsafe extern "system" fn(*mut c_void, *mut c_void, *mut WinRect, isize) -> i32,
        isize,
    ) -> i32;
    type GetWindowThreadProcessIdFn = unsafe extern "system" fn(*mut c_void, *mut u32) -> u32;
    type GetCurrentThreadIdFn = unsafe extern "system" fn() -> u32;
    type GetWindowLongPtrWFn = unsafe extern "system" fn(*mut c_void, i32) -> isize;
    type SetWindowLongPtrWFn = unsafe extern "system" fn(*mut c_void, i32, isize) -> isize;
    type SetWindowPosFn =
        unsafe extern "system" fn(*mut c_void, *mut c_void, i32, i32, i32, i32, u32) -> i32;

    const USER32_UTF16: &[u16] = &[
        b'u' as u16,
        b's' as u16,
        b'e' as u16,
        b'r' as u16,
        b'3' as u16,
        b'2' as u16,
        b'.' as u16,
        b'd' as u16,
        b'l' as u16,
        b'l' as u16,
        0,
    ];
    const KERNEL32_UTF16: &[u16] = &[
        b'k' as u16,
        b'e' as u16,
        b'r' as u16,
        b'n' as u16,
        b'e' as u16,
        b'l' as u16,
        b'3' as u16,
        b'2' as u16,
        b'.' as u16,
        b'd' as u16,
        b'l' as u16,
        b'l' as u16,
        0,
    ];
    let user32 = GetModuleHandleW(USER32_UTF16.as_ptr());
    let kernel32 = GetModuleHandleW(KERNEL32_UTF16.as_ptr());
    if user32.is_null() || kernel32.is_null() {
        return;
    }
    let (Some(p_mon), Some(p_info), Some(p_enum), Some(p_wtid), Some(p_ctid), Some(p_pos)) = (
        GetProcAddress(user32, c"MonitorFromWindow".as_ptr().cast::<u8>()),
        GetProcAddress(user32, c"GetMonitorInfoW".as_ptr().cast::<u8>()),
        GetProcAddress(user32, c"EnumDisplayMonitors".as_ptr().cast::<u8>()),
        GetProcAddress(user32, c"GetWindowThreadProcessId".as_ptr().cast::<u8>()),
        GetProcAddress(kernel32, c"GetCurrentThreadId".as_ptr().cast::<u8>()),
        GetProcAddress(user32, c"SetWindowPos".as_ptr().cast::<u8>()),
    ) else {
        return;
    };
    let monitor_from_window: MonitorFromWindowFn = std::mem::transmute(p_mon);
    let get_monitor_info_w: GetMonitorInfoWFn = std::mem::transmute(p_info);
    let enum_display_monitors: EnumDisplayMonitorsFn = std::mem::transmute(p_enum);
    let get_window_tid: GetWindowThreadProcessIdFn = std::mem::transmute(p_wtid);
    let get_current_tid: GetCurrentThreadIdFn = std::mem::transmute(p_ctid);
    let set_window_pos: SetWindowPosFn = std::mem::transmute(p_pos);

    const MONITOR_DEFAULTTONEAREST: u32 = 2;
    const GWL_STYLE: i32 = -16;
    const WS_POPUP: isize = 0x8000_0000u32 as i32 as isize;
    const WS_CAPTION: isize = 0x00C0_0000;
    const WS_THICKFRAME: isize = 0x0004_0000;
    const WS_MINIMIZEBOX: isize = 0x0002_0000;
    const WS_MAXIMIZEBOX: isize = 0x0001_0000;
    const SWP_NOZORDER: u32 = 0x0004;
    const SWP_NOACTIVATE: u32 = 0x0010;
    const SWP_FRAMECHANGED: u32 = 0x0020;
    const SWP_ASYNCWINDOWPOS: u32 = 0x4000;

    let hmon = monitor_from_window(hwnd, MONITOR_DEFAULTTONEAREST);
    if hmon.is_null() {
        return;
    }
    let mut mi = WinMonitorInfo {
        cb_size: std::mem::size_of::<WinMonitorInfo>() as u32,
        rc_monitor: WinRect {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        },
        rc_work: WinRect {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        },
        dw_flags: 0,
    };
    if get_monitor_info_w(hmon, &mut mi) == 0 {
        return;
    }
    let _ = clamp_inflated_32_9_rect(&mut mi.rc_monitor);
    let mut mon_x = mi.rc_monitor.left;
    let mut mon_y = mi.rc_monitor.top;
    let mut mon_w = mi.rc_monitor.right.saturating_sub(mi.rc_monitor.left);
    let mut mon_h = mi.rc_monitor.bottom.saturating_sub(mi.rc_monitor.top);

    let (target_w, target_h) = if want_sbs {
        if mon_w < 3840 || mon_h < 1080 {
            let mut sbs_rect = WinRect {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            };
            let _ = enum_display_monitors(
                ptr::null_mut(),
                ptr::null(),
                find_sbs_monitor_cb,
                (&mut sbs_rect as *mut WinRect) as isize,
            );
            let sw = sbs_rect.right.saturating_sub(sbs_rect.left);
            let sh = sbs_rect.bottom.saturating_sub(sbs_rect.top);
            if sw < 3840 || sh < 1080 {
                return;
            }
            mon_x = sbs_rect.left;
            mon_y = sbs_rect.top;
            mon_w = sw;
            mon_h = sh;
        }
        (mon_w.min(3840), mon_h.min(1080))
    } else if mon_w > 0 && mon_w < 3840 && mon_h > 0 {
        (mon_w, mon_h)
    } else {
        (1920, 1080)
    };

    LAST_WINDOW_SYNC_FRAME.store(frame, Ordering::Relaxed);
    let wnd_tid = get_window_tid(hwnd, ptr::null_mut());
    let same_thread = wnd_tid != 0 && wnd_tid == get_current_tid();
    if same_thread {
        if let (Some(p_gwl), Some(p_swl)) = (
            GetProcAddress(user32, c"GetWindowLongPtrW".as_ptr().cast::<u8>()),
            GetProcAddress(user32, c"SetWindowLongPtrW".as_ptr().cast::<u8>()),
        ) {
            let get_style: GetWindowLongPtrWFn = std::mem::transmute(p_gwl);
            let set_style: SetWindowLongPtrWFn = std::mem::transmute(p_swl);
            let style = get_style(hwnd, GWL_STYLE);
            if (style & (WS_CAPTION | WS_THICKFRAME)) != 0 {
                let borderless = (style
                    & !(WS_CAPTION | WS_THICKFRAME | WS_MINIMIZEBOX | WS_MAXIMIZEBOX))
                    | WS_POPUP;
                let _ = set_style(hwnd, GWL_STYLE, borderless);
            }
        }
        let _ = set_window_pos(
            hwnd,
            ptr::null_mut(),
            mon_x,
            mon_y,
            target_w,
            target_h,
            SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
        );
    } else {
        type AdjustWindowRectExFn = unsafe extern "system" fn(*mut WinRect, u32, i32, u32) -> i32;
        const GWL_EXSTYLE: i32 = -20;
        let mut outer = WinRect {
            left: mon_x,
            top: mon_y,
            right: mon_x.saturating_add(target_w),
            bottom: mon_y.saturating_add(target_h),
        };
        if let (Some(p_gwl), Some(p_adj)) = (
            GetProcAddress(user32, c"GetWindowLongPtrW".as_ptr().cast::<u8>()),
            GetProcAddress(user32, c"AdjustWindowRectEx".as_ptr().cast::<u8>()),
        ) {
            let get_style: GetWindowLongPtrWFn = std::mem::transmute(p_gwl);
            let adjust_rect: AdjustWindowRectExFn = std::mem::transmute(p_adj);
            let style = get_style(hwnd, GWL_STYLE);
            if (style & (WS_CAPTION | WS_THICKFRAME)) != 0 {
                let ex_style = get_style(hwnd, GWL_EXSTYLE);
                let _ = adjust_rect(&mut outer, style as u32, 0, ex_style as u32);
            }
        }
        let _ = set_window_pos(
            hwnd,
            ptr::null_mut(),
            outer.left,
            outer.top,
            outer.right.saturating_sub(outer.left),
            outer.bottom.saturating_sub(outer.top),
            SWP_NOZORDER | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS,
        );
    }
    log_line(&format!(
        "flat3d-aw2-proxy: live mode resize {}x{} -> {}x{} at ({},{}) (want_sbs={} async={})",
        desc.buffer_desc.width,
        desc.buffer_desc.height,
        target_w,
        target_h,
        mon_x,
        mon_y,
        want_sbs,
        !same_thread
    ));
}

static PRESENT_FRAMES: AtomicU64 = AtomicU64::new(0);

unsafe extern "C" fn detour_device_present(
    this: *mut c_void,
    arg1: u64,
    arg2: u64,
    arg3: u64,
) -> u64 {
    poll_hotkeys();
    poll_live_control();
    let present_frame = PRESENT_FRAMES.fetch_add(1, Ordering::Relaxed) + 1;

    let sc_info = query_swapchain_from_device_util(this);

    if let Some(lock) = STEREO_STATE.get() {
        if let Ok(mut sm) = lock.lock() {
            let _ = sm.on_present();
        }
    }
    if let Some((swapchain, ref desc)) = sc_info {
        record_present_swapchain(swapchain, desc);
    }
    if TWO_VIEW_FRAMES.load(Ordering::Acquire) >= 1
        && !LOGGED_PRESENT_PROBE.swap(true, Ordering::AcqRel)
    {
        log_present_probe(this);
    }

    let captured_this_frame = LEFT_EYE_CAPTURED.swap(false, Ordering::AcqRel);
    if captured_this_frame || HAS_VALID_LEFT_TEX.load(Ordering::Acquire) {
        let base = MODULE_BASE.load(Ordering::Acquire) as *const u8;
        if let Some((_, ref desc)) = sc_info {
            if !base.is_null() && !this.is_null() && desc.buffer_desc.width >= 3840 {
                let h = this.cast::<u8>();
                let idx = *(h.add(0x38).cast::<i32>());
                if (0..3).contains(&idx) {
                    let bb_tex = *(h.add(0x8 + (idx as usize) * 8).cast::<*const u8>());
                    let (bb_res, bb_st) = read_tex_res_and_state(bb_tex);
                    // `m_pCreatedColorTarget` (`R11G11B10_FLOAT`) holds linear HDR/tonemapped RGB;
                    // `inv_gamma < 0.0` selects exact sRGB OETF in `sbs_d3d12.rs` (`12.92*c` toe +
                    // `1.055*c^(1/2.4)-0.055`), matching `endOfFrame`'s `B8G8R8A8_UNORM_SRGB` copy.
                    let inv_gamma = -1.0f32;
                    let _ = with_active_cmd_list(base, |cmd_list| {
                        sbs_d3d12::composite_left_eye(
                            cmd_list,
                            bb_res,
                            bb_st,
                            desc.buffer_desc.width,
                            desc.buffer_desc.height,
                            desc.buffer_desc.format,
                            inv_gamma,
                        )
                    });
                }
            }
        }
    }

    let orig: DevicePresentFn = std::mem::transmute(ORIG_DEVICE_PRESENT.load(Ordering::Acquire));
    let ret = orig(this, arg1, arg2, arg3);
    if let Some((_, ref desc)) = sc_info {
        sync_aw2_window_to_live_sbs(desc, present_frame);
    }
    ret
}

unsafe extern "C" fn detour_swapchain_create(
    this: *mut c_void,
    arg1: u64,
    mut arg2: u64,
    mut arg3: u64,
) -> u64 {
    // Clamp KDE Xwayland fractional-scale 32:9 backbuffer inflation (e.g. 5760x1620 -> 3840x1080)
    // so both Desktop Mode (1.5x eDP-1 scale) and Game Mode create a native 3840x1080 Full-SBS
    // swapchain (1920x1080 per eye, 1280x720 FSR Quality) while preserving fullscreen display fill.
    let req_w = arg2 as u32;
    let req_h = arg3 as u32;
    if u64::from(req_w) * 9 == u64::from(req_h) * 32 && req_w > 3840 && req_h > 1080 {
        let (target_w, target_h) = STEREO_STATE
            .get()
            .and_then(|lock| lock.lock().ok())
            .map_or((3840u32, 1080u32), |sm| {
                (sm.config().sbs_width, sm.config().sbs_height)
            });
        log_line(&format!(
            "flat3d-aw2-proxy: clamped inflated 32:9 swapchain request {req_w}x{req_h} -> {target_w}x{target_h}"
        ));
        arg2 = u64::from(target_w);
        arg3 = u64::from(target_h);
    }
    let orig: SwapchainCreateFn =
        std::mem::transmute(ORIG_SWAPCHAIN_CREATE.load(Ordering::Acquire));
    let ret = orig(this, arg1, arg2, arg3);
    if let Some((swapchain, desc)) = query_swapchain_from_device_util(this) {
        log_line(&format!(
            "flat3d-aw2-proxy: swapchain_create -> 0x{:x} ({}x{}, buffers={}, windowed={})",
            swapchain as usize,
            desc.buffer_desc.width,
            desc.buffer_desc.height,
            desc.buffer_count,
            desc.windowed
        ));
    }
    ret
}

macro_rules! forward {
    ($($name:ident($($arg:ident: $ty:ty),* $(,)?) -> $ret:ty;)*) => {
        $(
            #[doc = concat!("Forwards `", stringify!($name), "` to the system `version.dll`.")]
            #[no_mangle]
            #[allow(clippy::too_many_arguments)]
            pub unsafe extern "system" fn $name($($arg: $ty),*) -> $ret {
                type Target = unsafe extern "system" fn($($ty),*) -> $ret;
                // SAFETY: symbol matches Microsoft's documented `version.dll` export signature.
                let target: Target = std::mem::transmute(resolve(concat!(stringify!($name), "\0").as_bytes()));
                target($($arg),*)
            }
        )*
    };
}

forward! {
    GetFileVersionInfoA(file: *const u8, handle: u32, len: u32, data: *mut c_void) -> i32;
    GetFileVersionInfoByHandle(flags: u32, file: *mut c_void, data: *mut *mut c_void, len: *mut u32) -> i32;
    GetFileVersionInfoExA(flags: u32, file: *const u8, handle: u32, len: u32, data: *mut c_void) -> i32;
    GetFileVersionInfoExW(flags: u32, file: *const u16, handle: u32, len: u32, data: *mut c_void) -> i32;
    GetFileVersionInfoSizeA(file: *const u8, handle: *mut u32) -> u32;
    GetFileVersionInfoSizeExA(flags: u32, file: *const u8, handle: *mut u32) -> u32;
    GetFileVersionInfoSizeExW(flags: u32, file: *const u16, handle: *mut u32) -> u32;
    GetFileVersionInfoSizeW(file: *const u16, handle: *mut u32) -> u32;
    GetFileVersionInfoW(file: *const u16, handle: u32, len: u32, data: *mut c_void) -> i32;
    VerFindFileA(flags: u32, file: *mut u8, win_dir: *mut u8, app_dir: *mut u8, cur_dir: *mut u8, cur_dir_len: *mut u32, dest_dir: *mut u8, dest_dir_len: *mut u32) -> u32;
    VerFindFileW(flags: u32, file: *mut u16, win_dir: *mut u16, app_dir: *mut u16, cur_dir: *mut u16, cur_dir_len: *mut u32, dest_dir: *mut u16, dest_dir_len: *mut u32) -> u32;
    VerInstallFileA(flags: u32, src_file: *const u8, dest_file: *const u8, src_dir: *const u8, dest_dir: *const u8, cur_dir: *const u8, tmp_file: *mut u8, out_flags: *mut u32) -> u32;
    VerInstallFileW(flags: u32, src_file: *const u16, dest_file: *const u16, src_dir: *const u16, dest_dir: *const u16, cur_dir: *const u16, tmp_file: *mut u16, out_flags: *mut u32) -> u32;
    VerLanguageNameA(lang: u32, name: *mut u8, len: u32) -> u32;
    VerLanguageNameW(lang: u32, name: *mut u16, len: u32) -> u32;
    VerQueryValueA(block: *const c_void, sub_block: *const u8, buffer: *mut *mut c_void, len: *mut u32) -> i32;
    VerQueryValueW(block: *const c_void, sub_block: *const u16, buffer: *mut *mut c_void, len: *mut u32) -> i32;
}

/// Appends `"flat3d-aw2-proxy: loaded into <exe> pid <pid>\n"` to `flat3d-aw2-proxy.log` in the
/// host executable's parent directory during `DLL_PROCESS_ATTACH` (`W2`, `#293`).
fn log_load() {
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let Some(dir) = exe.parent() else {
        return;
    };
    let _ = LOG_DIR.set(dir.to_path_buf());
    // SAFETY: `GetCurrentProcessId` has no preconditions.
    let pid = unsafe { GetCurrentProcessId() };
    let line = format!(
        "flat3d-aw2-proxy: loaded into {} pid {}\n",
        exe.display(),
        pid
    );
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join(LOG_NAME))
    {
        let _ = file.write_all(line.as_bytes());
    }
}

fn is_alan_wake_2_exe() -> bool {
    let Ok(exe) = std::env::current_exe() else {
        return false;
    };
    let Some(name) = exe.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    name.eq_ignore_ascii_case("alanwake2.exe")
}

unsafe extern "system" fn deferred_init_thread(_param: *mut c_void) -> u32 {
    ensure_hooks_initialized();
    0
}

/// Win32 DLL entry point invoked by the Windows / Wine PE loader.
#[no_mangle]
pub extern "system" fn DllMain(_module: *mut c_void, reason: u32, _reserved: *mut c_void) -> i32 {
    if reason == DLL_PROCESS_ATTACH {
        log_load();
        if is_alan_wake_2_exe() {
            // Spawn a background thread so hooks arm even if AlanWake2.exe never calls
            // a forwarded version.dll export during startup.
            let handle = unsafe {
                CreateThread(
                    ptr::null(),
                    0,
                    Some(deferred_init_thread),
                    ptr::null_mut(),
                    0,
                    ptr::null_mut(),
                )
            };
            if !handle.is_null() {
                unsafe {
                    CloseHandle(handle);
                }
            }
        }
    }
    1
}
