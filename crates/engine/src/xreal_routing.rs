//! Desktop Mode Xreal display window routing, active-game discovery, armed Full-SBS auto-launch,
//! 2D-standby pre-arm policy, and 1-click Relaunch in 3D (`SPEC.md` M9, M24, M40, M41; ruling 80).
//!
//! # Architectural Role
//! While `flat3d-app` is open (including minimized to the system tray, with zero background
//! service), 1 Hz DRM polling detects Xreal connector state transitions (`not-connected`,
//! `normal` `1920x1080`, `3d` `3840x1080` Full-SBS) and delegates all display-routing, live-control
//! toggling, and game-launch policy here:
//! 1. **Flat plug-in (`-> normal`)**: moves any running game window onto the Xreal display at
//!    `1.0x` scale in flat `1920x1080` mode (`stereo_3d = false, sbs = false`).
//! 2. **Switch to Full-SBS (`-> 3d`)**:
//!    - If a pre-armed (`standby` or `3d`) game is running, moves its window onto the
//!      re-enumerated `3840x1080` Xreal connector (`1.0x` scale) and flips its
//!      [`crate::live_control`] record to `stereo_3d = true, sbs = true` so the in-process stereo
//!      proxy resizes to `3840x1080` Full-SBS in-place without losing gameplay progress.
//!    - If an unhooked game is running, moves its window onto the Xreal connector without closing
//!      it and returns [`TransitionOutcome::NeedsRelaunchForFullSbs`] so the Desktop Mode banner
//!      offers a 1-click **Relaunch in 3D** action.
//!    - If no game is running and [`XrealAutoPrefs::auto_launch_on_sbs`] is enabled with an
//!      [`XrealAutoPrefs::armed_store_key`], launches that armed game directly into Full-SBS 3D.
//! 3. **Switch back to flat (`3d -> normal`) or unplug (`-> not-connected`)**: flips pre-armed
//!    routes back to flat (`stereo_3d = false, sbs = false`) and moves the window onto the flat
//!    Xreal output (`normal`) or back onto the built-in display (`not-connected`) without closing
//!    the game.

use crate::api::GlassesState;
use crate::exec::CommandRunner;
use crate::face::desktop::pid_alive;
use crate::paths::EnginePaths;
use crate::recipes::{self, Recipe, StoreKey};
use crate::runs::{parse_run_record, RunMode};
use crate::state::runs_dir;
use crate::store::{InstalledGame, Store, STEAM_STORE};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Persistent filename under `<paths.config>` storing Desktop Mode Xreal automation preferences.
pub const AUTO_PREFS_FILENAME: &str = "xreal-auto.json";

/// Ephemeral filename under `<paths.state_dir>` authorizing one app-initiated 3D launch (`120 s` TTL).
pub const FORCE_3D_FILENAME: &str = "force-3d.txt";

/// Wire header for [`FORCE_3D_FILENAME`].
const FORCE_3D_HEADER: &str = "flat3d-force-3d 1";

/// Validity window (seconds) for an app-initiated one-shot 3D launch override.
pub const FORCE_3D_TTL_SECS: u64 = 120;

/// Post-launch window-placement watch window (seconds) so newly spawned Proton/Vulkan windows are
/// moved onto the Xreal connector as soon as they map on screen.
pub const POST_LAUNCH_ROUTE_WATCH_SECS: u64 = 18;

/// Steam runtime / Proton helper AppIDs ignored when scanning `/proc` for unhooked running games.
const STEAM_HELPER_APPIDS: &[u32] = &[
    0, 228980, 1070560, 1391110, 1493710, 1628350, 1826330, 2180100, 2805730,
];

/// Persisted Desktop Mode preferences for Xreal display auto-routing and armed Full-SBS launch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct XrealAutoPrefs {
    /// Move running game windows onto Xreal on plug-in / mode switch and back to built-in on unplug.
    pub auto_route_display: bool,
    /// Automatically launch [`Self::armed_store_key`] when Xreals switch to `3d` with no game running.
    pub auto_launch_on_sbs: bool,
    /// Canonical store key (`"steam:<id>"`, `"epic:<name>"`, `"native:<slug>"`) armed for Full-SBS launch.
    pub armed_store_key: Option<String>,
}

impl Default for XrealAutoPrefs {
    fn default() -> Self {
        Self {
            auto_route_display: true,
            auto_launch_on_sbs: true,
            armed_store_key: None,
        }
    }
}

/// Snapshot of a currently running game discovered from `runs/run-*.txt` or `/proc`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveRunInfo {
    /// Store key when known (`steam:<appid>`, `epic:<name>`, `native:<slug>`).
    pub store_key: Option<StoreKey>,
    /// Steam AppID (`0` for non-Steam titles).
    pub appid: u32,
    /// Root game or wrapper process ID.
    pub pid: u32,
    /// Human-readable game title resolved from recipes or installed store manifests.
    pub name: Option<String>,
    /// Recorded launch mode (`ThreeD` or `Flat`).
    pub mode: RunMode,
    /// Standby route ID when flat launch pre-armed an in-process stereo hook (`standby\t<route>`).
    pub standby_route: Option<String>,
    /// `true` iff this running process has a hot-switchable stereo hook loaded in memory.
    pub can_hot_switch: bool,
    /// `true` iff the game is running flat without a hot-switchable stereo hook.
    pub unhooked: bool,
}

/// Parsed KDE Plasma / KWin display output entry from `kscreen-doctor -j`.
#[derive(Debug, Clone, PartialEq)]
pub struct KscreenOutput {
    /// Output connector name in KWin (e.g. `"eDP-1"`, `"DP-1"`, `"KRDP-virtual"`).
    pub name: String,
    /// Whether the connector is physically/virtually attached.
    pub connected: bool,
    /// Whether the output is active in the desktop layout.
    pub enabled: bool,
    /// Desktop logical top-left coordinate `(x, y)`.
    pub pos: (i32, i32),
    /// Current logical or reported size `(width, height)`.
    pub size: (u32, u32),
    /// Active pixel mode `(width, height)` resolved from `currentModeId` in `modes`.
    pub mode_pixels: (u32, u32),
    /// KDE fractional scale factor (`1.0` required on Xreal for pixel-exact Full-SBS).
    pub scale: f64,
}

/// Result of handling a live [`GlassesState`] transition in Desktop Mode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransitionOutcome {
    /// Nothing needed to be routed or launched.
    NoAction,
    /// Running game moved to Xreal in flat `1920x1080` mode (`hot_switched` if `sbs` flipped `1 -> 0`).
    RoutedFlatOnXreal {
        game_name: String,
        output_name: String,
        hot_switched: bool,
    },
    /// Pre-armed running game moved to Xreal and hot-switched in-place to `3840x1080` Full-SBS.
    HotSwitchedToFullSbs {
        store_key: String,
        game_name: String,
        output_name: String,
    },
    /// Unhooked running game moved to Xreal; banner should offer a 1-click Relaunch in 3D button.
    NeedsRelaunchForFullSbs {
        store_key: Option<String>,
        appid: u32,
        pid: u32,
        game_name: String,
    },
    /// Idle transition to Full-SBS automatically launched the user's armed game in 3D.
    AutoLaunchedFullSbs {
        store_key: String,
        game_name: String,
    },
    /// Unplug transition flipped any pre-armed game to flat and moved it back to the built-in screen.
    MovedToBuiltinFlat {
        game_name: String,
        output_name: String,
        hot_switched: bool,
    },
}

/// Path to `xreal-auto.json` inside `paths.config`.
pub fn auto_prefs_path(paths: &EnginePaths) -> PathBuf {
    paths.config.join(AUTO_PREFS_FILENAME)
}

/// Loads [`XrealAutoPrefs`] from `<paths.config>/xreal-auto.json`, returning [`Default::default`]
/// when the file does not exist or cannot be parsed.
pub fn load_auto_prefs(paths: &EnginePaths) -> XrealAutoPrefs {
    let path = auto_prefs_path(paths);
    fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

/// Atomically persists `prefs` to `<paths.config>/xreal-auto.json`.
pub fn save_auto_prefs(paths: &EnginePaths, prefs: &XrealAutoPrefs) -> Result<(), String> {
    let path = auto_prefs_path(paths);
    let bytes = serde_json::to_vec_pretty(prefs).map_err(|e| e.to_string())?;
    crate::fsx::write_atomic(&path, &bytes).map_err(|e| format!("{}: {e}", path.display()))
}

/// Decides whether `flat3d-run` should pre-arm a standby-capable stereo hook during a non-3D launch.
///
/// Pre-arming engages when:
/// - the Xreals are already plugged in flat (`GlassesState::Normal`) and `auto_route_display` is on, OR
/// - the user has persisted `xreal-auto.json` from `flat3d-app` with `auto_route_display == true`
///   (allowing a game started on the built-in screen to hot-switch later when Xreals are plugged in).
pub fn standby_prearm_enabled(paths: &EnginePaths, glasses: GlassesState) -> bool {
    let path = auto_prefs_path(paths);
    if path.is_file() {
        return load_auto_prefs(paths).auto_route_display;
    }
    glasses == GlassesState::Normal
}

/// Writes a short-lived (`120 s`) one-shot token authorizing `store_key` to launch in 3D even if
/// its recipe is still at `stereo-status: build`.
pub fn write_force_3d_token(
    paths: &EnginePaths,
    store_key: &StoreKey,
    now_secs: u64,
) -> Result<(), String> {
    let path = paths.state_dir.join(FORCE_3D_FILENAME);
    let expires = now_secs.saturating_add(FORCE_3D_TTL_SECS);
    let payload = format!("{FORCE_3D_HEADER}\nstore_key\t{store_key}\nexpires\t{expires}\n");
    crate::fsx::write_atomic(&path, payload.as_bytes())
        .map_err(|e| format!("{}: {e}", path.display()))
}

/// Checks and consumes any valid one-shot 3D launch token matching `store_key` at `now_secs`.
pub fn consume_force_3d_token(paths: &EnginePaths, store_key: &StoreKey, now_secs: u64) -> bool {
    let path = paths.state_dir.join(FORCE_3D_FILENAME);
    let Ok(text) = fs::read_to_string(&path) else {
        return false;
    };
    let mut lines = text.lines();
    if lines.next() != Some(FORCE_3D_HEADER) {
        return false;
    }
    let mut recorded_key: Option<&str> = None;
    let mut expires: u64 = 0;
    for line in lines {
        if let Some((k, v)) = line.split_once('\t') {
            match k {
                "store_key" => recorded_key = Some(v.trim()),
                "expires" => expires = v.trim().parse::<u64>().unwrap_or(0),
                _ => {}
            }
        }
    }
    let wanted = store_key.to_string();
    if recorded_key == Some(wanted.as_str()) && now_secs <= expires {
        let _ = fs::remove_file(&path);
        true
    } else {
        if now_secs > expires {
            let _ = fs::remove_file(&path);
        }
        false
    }
}

/// Strips a Linux DRM card prefix (`"card0-DP-1"` -> `"DP-1"`) to match KWin / `kscreen-doctor`
/// connector names.
pub fn drm_connector_to_output_name(connector: &str) -> &str {
    let trimmed = connector.trim();
    if let Some(rest) = trimmed.strip_prefix("card") {
        if let Some(idx) = rest.find('-') {
            if idx > 0 && rest[..idx].chars().all(|c| c.is_ascii_digit()) {
                return &rest[idx + 1..];
            }
        }
    }
    trimmed
}

/// Parses `kscreen-doctor -j` JSON output into [`KscreenOutput`] records.
pub fn parse_kscreen_outputs(json_text: &str) -> Vec<KscreenOutput> {
    // Strip ANSI escape sequences if kscreen-doctor emitted any.
    let cleaned = strip_ansi(json_text);
    let Ok(root) = serde_json::from_str::<Value>(&cleaned) else {
        return Vec::new();
    };
    let Some(outputs) = root.get("outputs").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut parsed = Vec::new();
    for item in outputs {
        let Some(name) = item.get("name").and_then(Value::as_str) else {
            continue;
        };
        let connected = item
            .get("connected")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let enabled = item
            .get("enabled")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let pos_x = item
            .get("pos")
            .and_then(|p| p.get("x"))
            .and_then(Value::as_i64)
            .unwrap_or(0) as i32;
        let pos_y = item
            .get("pos")
            .and_then(|p| p.get("y"))
            .and_then(Value::as_i64)
            .unwrap_or(0) as i32;
        let size_w = item
            .get("size")
            .and_then(|s| s.get("width"))
            .and_then(Value::as_u64)
            .unwrap_or(0) as u32;
        let size_h = item
            .get("size")
            .and_then(|s| s.get("height"))
            .and_then(Value::as_u64)
            .unwrap_or(0) as u32;
        let scale = item.get("scale").and_then(Value::as_f64).unwrap_or(1.0);
        let current_mode_id = item
            .get("currentModeId")
            .and_then(Value::as_str)
            .unwrap_or("");
        let mut mode_pixels = (size_w, size_h);
        if let Some(modes) = item.get("modes").and_then(Value::as_array) {
            for m in modes {
                if m.get("id").and_then(Value::as_str) == Some(current_mode_id) {
                    let mw = m
                        .get("size")
                        .and_then(|s| s.get("width"))
                        .and_then(Value::as_u64)
                        .unwrap_or(size_w as u64) as u32;
                    let mh = m
                        .get("size")
                        .and_then(|s| s.get("height"))
                        .and_then(Value::as_u64)
                        .unwrap_or(size_h as u64) as u32;
                    mode_pixels = (mw, mh);
                    break;
                }
            }
        }
        parsed.push(KscreenOutput {
            name: name.to_string(),
            connected,
            enabled,
            pos: (pos_x, pos_y),
            size: (size_w, size_h),
            mode_pixels,
            scale,
        });
    }
    parsed
}

fn strip_ansi(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            if chars.peek() == Some(&'[') {
                let _ = chars.next();
                for next in chars.by_ref() {
                    if ('@'..='~').contains(&next) {
                        break;
                    }
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

fn is_internal_panel(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.starts_with("edp") || lower.starts_with("lvds") || lower.starts_with("dsi")
}

/// Picks the target KWin output for `glasses` (`DP-1` / external / virtual SBS when connected,
/// built-in `eDP-*` when unplugged).
pub fn select_target_output(
    outputs: &[KscreenOutput],
    glasses: GlassesState,
    drm_connector: Option<&str>,
) -> Option<KscreenOutput> {
    let active: Vec<&KscreenOutput> = outputs
        .iter()
        .filter(|o| o.connected && o.enabled)
        .collect();
    if active.is_empty() {
        return None;
    }

    match glasses {
        GlassesState::NotConnected => active
            .iter()
            .find(|o| is_internal_panel(&o.name))
            .or_else(|| active.first())
            .map(|o| (*o).clone()),
        GlassesState::Normal | GlassesState::ThreeD => {
            if let Some(conn) = drm_connector {
                let wanted = drm_connector_to_output_name(conn);
                if let Some(exact) = active.iter().find(|o| o.name.eq_ignore_ascii_case(wanted)) {
                    return Some((*exact).clone());
                }
            }
            let desired_pixels = if glasses == GlassesState::ThreeD {
                (3840, 1080)
            } else {
                (1920, 1080)
            };
            active
                .iter()
                .find(|o| !is_internal_panel(&o.name) && o.mode_pixels == desired_pixels)
                .or_else(|| active.iter().find(|o| !is_internal_panel(&o.name)))
                .map(|o| (*o).clone())
        }
    }
}

/// Checks that `pid` is a live user-space process owned by the current effective UID (preventing
/// stale `run-<pid>.txt` files from matching recycled root/kernel PIDs).
fn user_pid_alive(pid: u32) -> bool {
    use std::os::unix::fs::MetadataExt;
    if !pid_alive(pid) {
        return false;
    }
    let proc_dir = PathBuf::from(format!("/proc/{pid}"));
    let Ok(meta) = fs::metadata(&proc_dir) else {
        return false;
    };
    if meta.uid() != crate::sys::current_uid() {
        return false;
    }
    fs::read(proc_dir.join("cmdline"))
        .map(|b| !b.is_empty())
        .unwrap_or(false)
}

/// Discovers the currently running game, checking live `runs/run-*.txt` wrapper records first and
/// falling back to `/proc` scanning for unhooked Steam or native game processes.
pub fn detect_active_run(paths: &EnginePaths) -> Option<ActiveRunInfo> {
    detect_active_run_with(paths, &user_pid_alive)
}

fn load_all_recipes(dirs: &[PathBuf]) -> BTreeMap<StoreKey, Recipe> {
    let mut merged = BTreeMap::new();
    for dir in dirs.iter().rev() {
        if let Ok(part) = recipes::load_recipes_keyed(dir) {
            merged.extend(part);
        }
    }
    merged
}

/// Testable core of [`detect_active_run`] with injected `alive(pid)` predicate.
pub fn detect_active_run_with(
    paths: &EnginePaths,
    alive: &dyn Fn(u32) -> bool,
) -> Option<ActiveRunInfo> {
    let recipes_map = load_all_recipes(&paths.recipe_dirs);
    let dir = runs_dir(&paths.state_dir.to_string_lossy());
    if let Ok(entries) = fs::read_dir(dir) {
        let mut candidates: Vec<(u32, ActiveRunInfo)> = Vec::new();
        for entry in entries.flatten() {
            let fname = entry.file_name();
            let fname = fname.to_string_lossy();
            if !fname.starts_with("run-") || !fname.ends_with(".txt") {
                continue;
            }
            let Ok(text) = fs::read_to_string(entry.path()) else {
                continue;
            };
            let Some(record) = parse_run_record(&text) else {
                continue;
            };
            if !alive(record.pid) {
                continue;
            }
            let extras = parse_extra_run_lines(&text);
            let store_key = extras
                .get("store_key")
                .and_then(|s| parse_store_key(s))
                .or_else(|| (record.appid > 0).then_some(StoreKey::Steam(record.appid)));
            let standby_route = extras
                .get("standby")
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            let recipe = store_key.as_ref().and_then(|k| recipes_map.get(k));
            let route_supports_hot = standby_route.is_some()
                || (record.mode == RunMode::ThreeD
                    && recipe
                        .and_then(|r| r.route_id.as_deref())
                        .and_then(|id| crate::injectors::find_route(id))
                        .is_some_and(|h| {
                            h.standby_env(&crate::injectors::RouteEnv::default())
                                .is_some()
                        }));
            let name = recipe
                .map(|r| r.name.clone())
                .or_else(|| lookup_installed_name(paths, store_key.as_ref()));
            candidates.push((
                record.pid,
                ActiveRunInfo {
                    store_key,
                    appid: record.appid,
                    pid: record.pid,
                    name,
                    mode: record.mode,
                    standby_route,
                    can_hot_switch: route_supports_hot,
                    unhooked: !route_supports_hot && record.mode == RunMode::Flat,
                },
            ));
        }
        candidates.sort_by_key(|(pid, _)| *pid);
        if let Some((_, newest)) = candidates.pop() {
            return Some(newest);
        }
    }

    scan_proc_for_unhooked_game(paths, &recipes_map)
}

fn parse_extra_run_lines(text: &str) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    for line in text.lines().skip(1) {
        if let Some((k, v)) = line.split_once('\t') {
            map.insert(k.trim().to_string(), v.trim().to_string());
        }
    }
    map
}

/// Parses a `"steam:<id>"`, `"epic:<name>"`, or `"native:<slug>"` string into a [`StoreKey`].
pub fn parse_store_key(raw: &str) -> Option<StoreKey> {
    let trimmed = raw.trim();
    if let Some(rest) = trimmed.strip_prefix("steam:") {
        rest.parse::<u32>().ok().map(StoreKey::Steam)
    } else if let Some(rest) = trimmed.strip_prefix("epic:") {
        (!rest.is_empty()).then(|| StoreKey::Epic(rest.to_string()))
    } else if let Some(rest) = trimmed.strip_prefix("native:") {
        (!rest.is_empty()).then(|| StoreKey::Native(rest.to_string()))
    } else {
        trimmed.parse::<u32>().ok().map(StoreKey::Steam)
    }
}

fn lookup_installed_name(paths: &EnginePaths, key: Option<&StoreKey>) -> Option<String> {
    let target = key?;
    STEAM_STORE
        .installed_games(paths)
        .ok()?
        .into_iter()
        .find(|g| &g.key == target)
        .map(|g| g.name)
}

/// Fallback `/proc` scan finding running Steam (`reaper SteamLaunch AppId=<id>`) or native games
/// that were started without `flat3d-run`.
fn scan_proc_for_unhooked_game(
    paths: &EnginePaths,
    recipes_map: &BTreeMap<StoreKey, Recipe>,
) -> Option<ActiveRunInfo> {
    let entries = fs::read_dir("/proc").ok()?;
    let installed: Vec<InstalledGame> = STEAM_STORE.installed_games(paths).unwrap_or_default();
    let current_uid = crate::sys::current_uid();
    for entry in entries.flatten() {
        let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else {
            continue;
        };
        {
            use std::os::unix::fs::MetadataExt;
            if fs::metadata(entry.path()).ok().map(|m| m.uid()) != Some(current_uid) {
                continue;
            }
        }
        let Ok(cmdline) = fs::read(entry.path().join("cmdline")) else {
            continue;
        };
        if cmdline.is_empty() {
            continue;
        }
        let args: Vec<&str> = cmdline
            .split(|b| *b == 0)
            .filter_map(|s| std::str::from_utf8(s).ok())
            .filter(|s| !s.is_empty())
            .collect();
        if args.is_empty() {
            continue;
        }
        for arg in &args {
            if let Some(id_str) = arg.strip_prefix("AppId=") {
                if let Ok(appid) = id_str.parse::<u32>() {
                    if STEAM_HELPER_APPIDS.contains(&appid) {
                        continue;
                    }
                    let key = StoreKey::Steam(appid);
                    let name = recipes_map
                        .get(&key)
                        .map(|r| r.name.clone())
                        .or_else(|| {
                            installed
                                .iter()
                                .find(|g| g.key == key)
                                .map(|g| g.name.clone())
                        })
                        .unwrap_or_else(|| format!("Steam App {appid}"));
                    return Some(ActiveRunInfo {
                        store_key: Some(key),
                        appid,
                        pid,
                        name: Some(name),
                        mode: RunMode::Flat,
                        standby_route: None,
                        can_hot_switch: false,
                        unhooked: true,
                    });
                }
            }
        }
        let first_base = Path::new(args[0])
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("");
        for (slug, bin_hint) in [
            ("totk-universal", "totk-universal"),
            ("wipeout-universal", "wipeout"),
            ("acnh-universal", "acnh-universal"),
        ] {
            if first_base.eq_ignore_ascii_case(bin_hint) {
                let key = StoreKey::Native(slug.to_string());
                let name = recipes_map
                    .get(&key)
                    .map(|r| r.name.clone())
                    .unwrap_or_else(|| slug.to_string());
                return Some(ActiveRunInfo {
                    store_key: Some(key),
                    appid: 0,
                    pid,
                    name: Some(name),
                    mode: RunMode::Flat,
                    standby_route: None,
                    can_hot_switch: false,
                    unhooked: true,
                });
            }
        }
    }
    None
}

/// Collects `root_pid` and all descendant PIDs currently live in `/proc`.
pub fn collect_process_tree_pids(root_pid: u32) -> Vec<u32> {
    if root_pid == 0 {
        return Vec::new();
    }
    let mut children_by_ppid: BTreeMap<u32, Vec<u32>> = BTreeMap::new();
    if let Ok(entries) = fs::read_dir("/proc") {
        for entry in entries.flatten() {
            let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else {
                continue;
            };
            let Ok(stat) = fs::read_to_string(entry.path().join("stat")) else {
                continue;
            };
            // `/proc/<pid>/stat`: `<pid> (<comm>) <state> <ppid> ...`
            if let Some(rparen) = stat.rfind(')') {
                let rest: Vec<&str> = stat[rparen + 1..].split_whitespace().collect();
                if let Some(ppid) = rest.get(1).and_then(|s| s.parse::<u32>().ok()) {
                    children_by_ppid.entry(ppid).or_default().push(pid);
                }
            }
        }
    }
    let mut visited = BTreeSet::new();
    let mut stack = vec![root_pid];
    while let Some(pid) = stack.pop() {
        if visited.insert(pid) {
            if let Some(kids) = children_by_ppid.get(&pid) {
                stack.extend(kids.iter().copied());
            }
        }
    }
    visited.into_iter().collect()
}

/// Builds the temporary KWin 6 JavaScript snippet that moves matching game windows onto
/// `output_name` and fits them to the target screen geometry.
pub fn build_kwin_move_script(output_name: &str, appid: u32, pids: &[u32]) -> String {
    let escaped_out = output_name.replace('\\', "\\\\").replace('"', "\\\"");
    let pid_list = pids
        .iter()
        .map(u32::to_string)
        .collect::<Vec<_>>()
        .join(",");
    let steam_class = if appid > 0 {
        format!("steam_app_{appid}")
    } else {
        String::new()
    };
    format!(
        r#"(function() {{
    var targetName = "{escaped_out}";
    var targetPids = [{pid_list}];
    var steamClass = "{steam_class}";
    var screens = workspace.screens;
    if (!screens || screens.length === 0) {{ return; }}
    var targetScreen = null;
    for (var i = 0; i < screens.length; ++i) {{
        if (screens[i].name === targetName) {{
            targetScreen = screens[i];
            break;
        }}
    }}
    if (!targetScreen) {{ return; }}
    var wins = workspace.windowList();
    var matched = [];
    var fallbackFs = [];
    for (var j = 0; j < wins.length; ++j) {{
        var w = wins[j];
        if (!w || w.specialWindow || w.desktopWindow || w.dock) {{ continue; }}
        var rc = (w.resourceClass || "").toString().toLowerCase();
        var rn = (w.resourceName || "").toString().toLowerCase();
        var cap = (w.caption || "").toString().toLowerCase();
        if (rc.indexOf("flat3d") !== -1 || cap.indexOf("flat to 3d") !== -1) {{ continue; }}
        var hit = false;
        if (targetPids.indexOf(w.pid) !== -1) {{ hit = true; }}
        if (steamClass !== "" && (rc === steamClass || rn === steamClass)) {{ hit = true; }}
        if (rc.indexOf("steam_app_") === 0 && steamClass === "") {{ hit = true; }}
        if (hit) {{
            matched.push(w);
        }} else if (w.normalWindow && w.fullScreen) {{
            fallbackFs.push(w);
        }}
    }}
    var list = matched.length > 0 ? matched : fallbackFs;
    for (var k = 0; k < list.length; ++k) {{
        var win = list[k];
        var wasFs = win.fullScreen;
        if (wasFs) {{ win.fullScreen = false; }}
        workspace.sendClientToScreen(win, targetScreen);
        win.frameGeometry = targetScreen.geometry;
        win.fullScreen = true;
        workspace.activeWindow = win;
    }}
}})();
"#
    )
}

fn run_compositor_cmd(
    runner: &mut dyn CommandRunner,
    args: &[String],
) -> crate::exec::CommandOutput {
    let mut cmd = Vec::with_capacity(args.len() + 2);
    cmd.push("timeout".to_string());
    cmd.push("3".to_string());
    cmd.extend_from_slice(args);
    runner.run(&cmd)
}

/// Moves the active game window onto the target display for `glasses` (`DP-1` / Xreal at `1.0x`
/// scale when connected, or built-in `eDP-*` when unplugged).
pub fn route_window_to_display(
    paths: &EnginePaths,
    runner: &mut dyn CommandRunner,
    glasses: GlassesState,
    drm_connector: Option<&str>,
    run: Option<&ActiveRunInfo>,
) -> Result<String, String> {
    let probe = run_compositor_cmd(runner, &["kscreen-doctor".to_string(), "-j".to_string()]);
    if !probe.success {
        return Err(format!(
            "kscreen-doctor query failed: {}",
            probe.stderr.trim()
        ));
    }
    let mut outputs = parse_kscreen_outputs(&probe.stdout);
    let Some(mut target) = select_target_output(&outputs, glasses, drm_connector) else {
        return Err("no matching active display output found".to_string());
    };

    // Fix `kde-x11-scale-125` automatically on Xreal outputs so `1920x1080` flat and `3840x1080`
    // Full-SBS map 1:1 with zero Xwayland fractional shrink.
    if glasses != GlassesState::NotConnected && (target.scale - 1.0).abs() > 0.01 {
        let _ = run_compositor_cmd(
            runner,
            &[
                "kscreen-doctor".to_string(),
                format!("output.{}.scale.1", target.name),
            ],
        );
        let refreshed =
            run_compositor_cmd(runner, &["kscreen-doctor".to_string(), "-j".to_string()]);
        if refreshed.success {
            outputs = parse_kscreen_outputs(&refreshed.stdout);
            if let Some(updated) = select_target_output(&outputs, glasses, drm_connector) {
                target = updated;
            }
        }
    }

    let appid = run.map_or(0, |r| r.appid);
    let pids = run
        .map(|r| collect_process_tree_pids(r.pid))
        .unwrap_or_default();

    // 1. KWin 6 Wayland window routing via temporary DBus script.
    let script_path = paths.state_dir.join("kwin-route.js");
    let script_body = build_kwin_move_script(&target.name, appid, &pids);
    if crate::fsx::write_atomic(&script_path, script_body.as_bytes()).is_ok() {
        let plugin_name = "flat3d_xreal_route";
        let qdbus = select_qdbus_bin(runner);
        let _ = run_compositor_cmd(
            runner,
            &[
                qdbus.clone(),
                "org.kde.KWin".into(),
                "/Scripting".into(),
                "org.kde.kwin.Scripting.unloadScript".into(),
                plugin_name.into(),
            ],
        );
        let loaded = run_compositor_cmd(
            runner,
            &[
                qdbus.clone(),
                "org.kde.KWin".into(),
                "/Scripting".into(),
                "org.kde.kwin.Scripting.loadScript".into(),
                script_path.to_string_lossy().into_owned(),
                plugin_name.into(),
            ],
        );
        if loaded.success {
            if let Ok(script_id) = loaded.stdout.trim().parse::<u32>() {
                // KWin 6 exposes `/Scripting/Script<N>`; Plasma 5 used `/<N>`. Try both harmlessly.
                let run_v6 = run_compositor_cmd(
                    runner,
                    &[
                        qdbus.clone(),
                        "org.kde.KWin".into(),
                        format!("/Scripting/Script{script_id}"),
                        "org.kde.kwin.Script.run".into(),
                    ],
                );
                if !run_v6.success {
                    let _ = run_compositor_cmd(
                        runner,
                        &[
                            qdbus.clone(),
                            "org.kde.KWin".into(),
                            "/Scripting".into(),
                            "org.kde.kwin.Scripting.start".into(),
                        ],
                    );
                }
            }
            let _ = run_compositor_cmd(
                runner,
                &[
                    qdbus,
                    "org.kde.KWin".into(),
                    "/Scripting".into(),
                    "org.kde.kwin.Scripting.unloadScript".into(),
                    plugin_name.into(),
                ],
            );
        }
    }

    // 2. Xwayland `xdotool` geometry sync so Wine/Proton receives an immediate `ConfigureNotify`
    //    matching the target monitor's pixel coordinates and dimensions.
    let (target_w, target_h) = match glasses {
        GlassesState::ThreeD => (3840u32, 1080u32),
        GlassesState::Normal => (1920u32, 1080u32),
        GlassesState::NotConnected => {
            if target.mode_pixels.0 > 0 && target.mode_pixels.1 > 0 {
                target.mode_pixels
            } else {
                target.size
            }
        }
    };
    let mut x11_windows: Vec<String> = Vec::new();
    if appid > 0 {
        let out = run_compositor_cmd(
            runner,
            &[
                "xdotool".into(),
                "search".into(),
                "--class".into(),
                format!("steam_app_{appid}"),
            ],
        );
        if out.success {
            x11_windows.extend(
                out.stdout
                    .lines()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned),
            );
        }
    }
    if x11_windows.is_empty() {
        for pid in pids.iter().take(16) {
            let out = run_compositor_cmd(
                runner,
                &[
                    "xdotool".into(),
                    "search".into(),
                    "--pid".into(),
                    pid.to_string(),
                ],
            );
            if out.success {
                x11_windows.extend(
                    out.stdout
                        .lines()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(ToOwned::to_owned),
                );
            }
        }
    }
    for wid in x11_windows {
        let _ = run_compositor_cmd(
            runner,
            &[
                "xdotool".into(),
                "windowmove".into(),
                wid.clone(),
                target.pos.0.to_string(),
                target.pos.1.to_string(),
            ],
        );
        if target_w > 0 && target_h > 0 {
            let _ = run_compositor_cmd(
                runner,
                &[
                    "xdotool".into(),
                    "windowsize".into(),
                    wid,
                    target_w.to_string(),
                    target_h.to_string(),
                ],
            );
        }
    }

    Ok(target.name)
}

fn select_qdbus_bin(runner: &mut dyn CommandRunner) -> String {
    let probe = run_compositor_cmd(
        runner,
        &["qdbus6".into(), "org.kde.KWin".into(), "/Scripting".into()],
    );
    if probe.success {
        "qdbus6".into()
    } else {
        "qdbus".into()
    }
}

/// Launches `store_key` from Desktop Mode, pre-authorizing Full-SBS 3D when `force_3d` is `true`.
pub fn launch_game_in_mode(
    paths: &EnginePaths,
    runner: &mut dyn CommandRunner,
    store_key: &StoreKey,
    force_3d: bool,
    now_secs: u64,
) -> Result<String, String> {
    let recipes_map = load_all_recipes(&paths.recipe_dirs);
    let recipe = recipes_map.get(store_key);
    let game_name = recipe
        .map(|r| r.name.clone())
        .or_else(|| lookup_installed_name(paths, Some(store_key)))
        .unwrap_or_else(|| store_key.to_string());

    if force_3d {
        let _ = write_force_3d_token(paths, store_key, now_secs);
        let _ = crate::live_control::set(paths, store_key, None, Some(true), Some(true));
    } else {
        let _ = crate::live_control::set(paths, store_key, None, Some(false), Some(false));
    }

    match store_key {
        StoreKey::Steam(appid) => {
            // Ensure `flat3d-run %command%` is persisted in `localconfig.vdf` when missing, and
            // pre-stage proxy files when launching into 3D.
            let _ = STEAM_STORE.add_wrapper(paths, store_key);
            if force_3d {
                if let (Some(rec), Ok(games)) = (recipe, STEAM_STORE.installed_games(paths)) {
                    if let Some(game) = games.into_iter().find(|g| g.key == *store_key) {
                        if let Ok(Some((_, text))) =
                            recipes::find_recipe(&paths.recipe_dirs, store_key)
                        {
                            let rsettings = recipes::route_settings(&text);
                            let _ = crate::injectors::ensure_applied(
                                game, rec, &rsettings, paths, runner,
                            );
                        }
                    }
                }
            }
            let uri = format!("steam://rungameid/{appid}");
            let out = runner.run(&[
                "sh".into(),
                "-c".into(),
                "xdg-open \"$1\" </dev/null >/dev/null 2>&1 &".into(),
                "_".into(),
                uri,
            ]);
            if !out.success {
                return Err(format!(
                    "failed to launch {game_name}: {}",
                    out.stderr.trim()
                ));
            }
            Ok(game_name)
        }
        StoreKey::Native(slug) => {
            let local_bin = paths.home.join(".local/bin").join(slug);
            let bin_str = if local_bin.is_file() {
                local_bin.to_string_lossy().into_owned()
            } else {
                slug.clone()
            };
            let mut exports = String::new();
            if let Some(rec) = recipe {
                let dummy_game = InstalledGame {
                    key: store_key.clone(),
                    name: game_name.clone(),
                    install_dir: paths.home.clone(),
                };
                if force_3d {
                    if let Ok(env) = crate::injectors::ensure_applied(
                        dummy_game,
                        rec,
                        &BTreeMap::new(),
                        paths,
                        runner,
                    ) {
                        for (k, v) in
                            env.env
                                .into_iter()
                                .chain(crate::live_control::launch_env_with_mode(
                                    paths, store_key, &rec.depth, true, true,
                                ))
                        {
                            exports.push_str(&format!(
                                "export {}='{}'; ",
                                k,
                                v.replace('\'', "'\\''")
                            ));
                        }
                    }
                }
            }
            let script = format!(
                "{exports}nohup '{}' </dev/null >/dev/null 2>&1 &",
                bin_str.replace('\'', "'\\''")
            );
            let out = runner.run(&["sh".into(), "-c".into(), script]);
            if !out.success {
                return Err(format!(
                    "failed to launch {game_name}: {}",
                    out.stderr.trim()
                ));
            }
            Ok(game_name)
        }
        StoreKey::Epic(app_name) => {
            let uri = format!("com.epicgames.launcher://apps/{app_name}?action=launch&silent=true");
            let out = runner.run(&[
                "sh".into(),
                "-c".into(),
                "xdg-open \"$1\" </dev/null >/dev/null 2>&1 &".into(),
                "_".into(),
                uri,
            ]);
            if !out.success {
                return Err(format!(
                    "failed to launch {game_name}: {}",
                    out.stderr.trim()
                ));
            }
            Ok(game_name)
        }
    }
}

/// Gracefully stops the running unhooked game `pid` and relaunches `store_key` in Full-SBS 3D.
pub fn relaunch_in_3d(
    paths: &EnginePaths,
    runner: &mut dyn CommandRunner,
    store_key: &StoreKey,
    pid: u32,
    now_secs: u64,
) -> Result<String, String> {
    if pid > 0 {
        let tree = collect_process_tree_pids(pid);
        if !tree.is_empty() {
            let mut term_cmd = vec!["kill".to_string(), "-TERM".to_string()];
            term_cmd.extend(tree.iter().rev().map(u32::to_string));
            let _ = runner.run(&term_cmd);
            for _ in 0..25 {
                if !pid_alive(pid) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            if pid_alive(pid) {
                let mut kill_cmd = vec!["kill".to_string(), "-KILL".to_string()];
                kill_cmd.extend(tree.iter().rev().map(u32::to_string));
                let _ = runner.run(&kill_cmd);
            }
        }
    }
    launch_game_in_mode(paths, runner, store_key, true, now_secs)
}

/// Executes the Ruling 80 state-transition policy when Xreal glasses transition to `next`.
pub fn handle_glasses_transition(
    paths: &EnginePaths,
    runner: &mut dyn CommandRunner,
    next: GlassesState,
    drm_connector: Option<&str>,
    now_secs: u64,
) -> TransitionOutcome {
    let prefs = load_auto_prefs(paths);
    let active = detect_active_run(paths);

    match next {
        GlassesState::Normal => {
            if !prefs.auto_route_display {
                return TransitionOutcome::NoAction;
            }
            let Some(run) = active else {
                return TransitionOutcome::NoAction;
            };
            let game_name = run
                .name
                .clone()
                .unwrap_or_else(|| format!("App {}", run.appid));
            let mut hot_switched = false;
            if run.can_hot_switch {
                if let Some(key) = &run.store_key {
                    let _ = crate::live_control::set(paths, key, None, Some(false), Some(false));
                    hot_switched = true;
                }
            }
            let output_name =
                route_window_to_display(paths, runner, next, drm_connector, Some(&run))
                    .unwrap_or_else(|_| {
                        drm_connector
                            .map(drm_connector_to_output_name)
                            .unwrap_or("Xreal")
                            .to_string()
                    });
            TransitionOutcome::RoutedFlatOnXreal {
                game_name,
                output_name,
                hot_switched,
            }
        }
        GlassesState::ThreeD => {
            if let Some(run) = active {
                let game_name = run
                    .name
                    .clone()
                    .unwrap_or_else(|| format!("App {}", run.appid));
                if prefs.auto_route_display {
                    let _ = route_window_to_display(paths, runner, next, drm_connector, Some(&run));
                }
                if run.can_hot_switch {
                    if let Some(key) = &run.store_key {
                        let _ = crate::live_control::set(paths, key, None, Some(true), Some(true));
                        let output_name = drm_connector
                            .map(drm_connector_to_output_name)
                            .unwrap_or("Xreal")
                            .to_string();
                        return TransitionOutcome::HotSwitchedToFullSbs {
                            store_key: key.to_string(),
                            game_name,
                            output_name,
                        };
                    }
                }
                return TransitionOutcome::NeedsRelaunchForFullSbs {
                    store_key: run.store_key.as_ref().map(ToString::to_string),
                    appid: run.appid,
                    pid: run.pid,
                    game_name,
                };
            }

            if prefs.auto_launch_on_sbs {
                if let Some(raw_key) = prefs.armed_store_key.as_deref() {
                    if let Some(key) = parse_store_key(raw_key) {
                        if let Ok(game_name) =
                            launch_game_in_mode(paths, runner, &key, true, now_secs)
                        {
                            return TransitionOutcome::AutoLaunchedFullSbs {
                                store_key: key.to_string(),
                                game_name,
                            };
                        }
                    }
                }
            }
            TransitionOutcome::NoAction
        }
        GlassesState::NotConnected => {
            if !prefs.auto_route_display {
                return TransitionOutcome::NoAction;
            }
            let Some(run) = active else {
                return TransitionOutcome::NoAction;
            };
            let game_name = run
                .name
                .clone()
                .unwrap_or_else(|| format!("App {}", run.appid));
            let mut hot_switched = false;
            if run.can_hot_switch {
                if let Some(key) = &run.store_key {
                    let _ = crate::live_control::set(paths, key, None, Some(false), Some(false));
                    hot_switched = true;
                }
            }
            let output_name = route_window_to_display(paths, runner, next, None, Some(&run))
                .unwrap_or_else(|_| "eDP-1".to_string());
            TransitionOutcome::MovedToBuiltinFlat {
                game_name,
                output_name,
                hot_switched,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::FakeRunner;

    #[test]
    fn drm_connector_prefix_strips_cleanly() {
        assert_eq!(drm_connector_to_output_name("card0-DP-1"), "DP-1");
        assert_eq!(drm_connector_to_output_name("card12-HDMI-A-2"), "HDMI-A-2");
        assert_eq!(drm_connector_to_output_name("DP-2"), "DP-2");
    }

    #[test]
    fn kscreen_json_selects_xreal_and_builtin_outputs() {
        let sample = r#"{
            "outputs": [
                {
                    "name": "eDP-1",
                    "connected": true,
                    "enabled": true,
                    "pos": {"x": 0, "y": 0},
                    "size": {"width": 1920, "height": 1200},
                    "scale": 1.5,
                    "currentModeId": "10",
                    "modes": [{"id": "10", "size": {"width": 1920, "height": 1200}}]
                },
                {
                    "name": "DP-1",
                    "connected": true,
                    "enabled": true,
                    "pos": {"x": 1920, "y": 0},
                    "size": {"width": 3840, "height": 1080},
                    "scale": 1.25,
                    "currentModeId": "2",
                    "modes": [{"id": "2", "size": {"width": 3840, "height": 1080}}]
                }
            ]
        }"#;
        let outs = parse_kscreen_outputs(sample);
        assert_eq!(outs.len(), 2);

        let xreal = select_target_output(&outs, GlassesState::ThreeD, Some("card0-DP-1")).unwrap();
        assert_eq!(xreal.name, "DP-1");
        assert_eq!(xreal.mode_pixels, (3840, 1080));

        let builtin = select_target_output(&outs, GlassesState::NotConnected, None).unwrap();
        assert_eq!(builtin.name, "eDP-1");
    }

    #[test]
    fn force_3d_token_round_trips_and_is_one_shot() {
        let root = std::env::temp_dir().join(format!("flat3d-xreal-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let env = BTreeMap::from([
            (
                "HOME".into(),
                root.join("home").to_string_lossy().into_owned(),
            ),
            (
                "XDG_RUNTIME_DIR".into(),
                root.join("run").to_string_lossy().into_owned(),
            ),
        ]);
        fs::create_dir_all(root.join("home")).unwrap();
        fs::create_dir_all(root.join("run")).unwrap();
        let paths = EnginePaths::from_env(&env, 1000).unwrap();
        let key = StoreKey::Steam(482400);

        write_force_3d_token(&paths, &key, 500).unwrap();
        assert!(!consume_force_3d_token(&paths, &StoreKey::Steam(999), 510));
        assert!(consume_force_3d_token(&paths, &key, 510));
        assert!(!consume_force_3d_token(&paths, &key, 511));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn idle_switch_to_3d_auto_launches_armed_game() {
        let root = std::env::temp_dir().join(format!("flat3d-autolaunch-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("recipes")).unwrap();
        fs::write(
            root.join("recipes/482400-system-shock.recipe"),
            "name: System Shock\nstereo-status: build\nroute: ue4-sbs\nstereo-route: ue4\nstereo-engine: unreal\nstereo-api: dx11\nstereo-mod: none\nstereo-free: yes\nstereo-safe: yes\nstereo-checked: 2026-12-27\n",
        )
        .unwrap();
        fs::create_dir_all(root.join("home")).unwrap();
        fs::create_dir_all(root.join("run")).unwrap();
        let env = BTreeMap::from([
            (
                "HOME".into(),
                root.join("home").to_string_lossy().into_owned(),
            ),
            (
                "XDG_RUNTIME_DIR".into(),
                root.join("run").to_string_lossy().into_owned(),
            ),
        ]);
        let mut paths = EnginePaths::from_env(&env, 1000).unwrap();
        paths.recipe_dirs = vec![root.join("recipes")];
        save_auto_prefs(
            &paths,
            &XrealAutoPrefs {
                auto_route_display: true,
                auto_launch_on_sbs: true,
                armed_store_key: Some("steam:482400".into()),
            },
        )
        .unwrap();

        let mut runner = FakeRunner::new();
        let outcome = handle_glasses_transition(
            &paths,
            &mut runner,
            GlassesState::ThreeD,
            Some("card0-DP-1"),
            1000,
        );
        assert_eq!(
            outcome,
            TransitionOutcome::AutoLaunchedFullSbs {
                store_key: "steam:482400".into(),
                game_name: "System Shock".into(),
            }
        );

        let _ = fs::remove_dir_all(&root);
    }
}
