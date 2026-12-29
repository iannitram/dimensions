//! Desktop Mode Xreal display window routing, active-game discovery, armed Full-SBS auto-launch,
//! 2D-standby pre-arm policy, and 1-click Relaunch in 3D (`SPEC.md` M9, M24, M40, M41; ruling 80).

use crate::api::GlassesState;
use crate::exec::CommandRunner;
use crate::face::desktop::pid_alive;
use crate::paths::EnginePaths;
use crate::recipes::{self, Recipe, StoreKey};
use crate::runs::{parse_run_record, RunMode, RunRecord};
use crate::state::{run_record_path, runs_dir};
use crate::store::{InstalledGame, Store, NATIVE_STORE, STEAM_STORE};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::Duration;

/// Persistent filename under `<paths.config>` storing Desktop Mode Xreal automation preferences.
pub const AUTO_PREFS_FILENAME: &str = "xreal-auto.json";

/// Ephemeral heartbeat file under `<paths.state_dir>` recording the open `flat3d-app` PID and
/// `/proc/<pid>/stat` start time so `flat3d-run` only pre-arms `NotConnected` standby while the
/// companion app is actually running.
pub const APP_HEARTBEAT_FILENAME: &str = "app-open.pid";

/// Wire header for per-game one-shot launch authorization tokens.
const FORCE_LAUNCH_HEADER: &str = "flat3d-force-launch 1";

/// Validity window (seconds) for an app-initiated one-shot launch override.
pub const FORCE_3D_TTL_SECS: u64 = 120;

/// Consecutive 1-Hz `NotConnected` polls required before treating a connector drop from `Normal`
/// or `ThreeD` as a genuine physical unplug (`>= 3 s` > Xreal One Pro `mode-switch-drop-ms: 1870`).
pub const UNPLUG_DEBOUNCE_TICKS: u8 = 3;

/// Post-launch window-placement watch window (seconds) so newly spawned Proton/Vulkan windows are
/// moved onto the Xreal connector as soon as they map on screen.
pub const POST_LAUNCH_ROUTE_WATCH_SECS: u64 = 18;

/// Process-wide lock serializing compositor (`kscreen-doctor` / `qdbus6` / `xdotool`) and
/// `live_control` transition work across background `off_thread` tasks.
static ROUTING_MUTEX: Mutex<()> = Mutex::new(());

/// Monotonic counter ensuring every temporary KWin script file and plugin name is unique.
static KWIN_SCRIPT_SEQ: AtomicU64 = AtomicU64::new(1);

/// Known non-game Steam runtime / Proton / SteamVR AppIDs ignored during `/proc` scanning.
const STEAM_HELPER_APPIDS: &[u32] = &[
    0, 228980, 250820, 1070560, 1391110, 1493710, 1628350, 1826330, 2180100, 2230260, 2348590,
    2805730, 3658110,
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

/// Verified identity of an unhooked running game eligible for a 1-click Relaunch in 3D.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RelaunchTarget {
    /// Canonical store key (`"steam:<appid>"`, `"native:<slug>"`).
    pub store_key: String,
    /// Root process ID observed at transition time.
    pub pid: u32,
    /// `/proc/<pid>/stat` field-22 `starttime` ticks (`0` in synthetic unit tests) preventing PID-recycle kills.
    pub start_ticks: u64,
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
    /// `/proc/<pid>/stat` start time ticks (`0` if unavailable).
    pub start_ticks: u64,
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
    /// Output connector name in KWin (e.g. `"eDP-1"`, `"DP-1"`, `"Virtual-3840x1080@1"`).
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
        start_ticks: u64,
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

/// Records that `flat3d-app` is currently open so `flat3d-run` knows Desktop Mode display routing
/// is actively watching for Xreal plug-ins.
pub fn touch_app_heartbeat(paths: &EnginePaths) {
    let pid = std::process::id();
    let start_ticks = proc_start_ticks(pid).unwrap_or(0);
    let path = paths.state_dir.join(APP_HEARTBEAT_FILENAME);
    let payload = format!("{pid}\t{start_ticks}\n");
    let _ = crate::fsx::write_atomic(&path, payload.as_bytes());
}

/// Returns `true` iff `flat3d-app` is currently alive in user space.
pub fn app_heartbeat_alive(paths: &EnginePaths) -> bool {
    let path = paths.state_dir.join(APP_HEARTBEAT_FILENAME);
    let Ok(text) = fs::read_to_string(path) else {
        return false;
    };
    let Some((pid_str, ticks_str)) = text.trim().split_once('\t') else {
        return false;
    };
    let (Ok(pid), Ok(recorded_ticks)) = (pid_str.parse::<u32>(), ticks_str.parse::<u64>()) else {
        return false;
    };
    if !user_pid_alive(pid) {
        return false;
    }
    recorded_ticks == 0 || proc_start_ticks(pid) == Some(recorded_ticks)
}

/// Decides whether `flat3d-run` should pre-arm a standby-capable stereo hook during a flat launch.
///
/// Never pre-arms when `glasses == GlassesState::ThreeD` (which either launches directly in 3D or
/// intentionally stays flat), or when `flat3d-app` is closed / running in SteamOS Game Mode
/// (`!app_heartbeat_alive`). Pre-arms only while `flat3d-app` is open with
/// `auto_route_display == true`.
pub fn standby_prearm_enabled(paths: &EnginePaths, glasses: GlassesState) -> bool {
    if glasses == GlassesState::ThreeD {
        return false;
    }
    let prefs = load_auto_prefs(paths);
    prefs.auto_route_display && app_heartbeat_alive(paths)
}

fn force_token_path(paths: &EnginePaths, store_key: &StoreKey) -> PathBuf {
    let safe: String = store_key
        .to_string()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();
    paths.state_dir.join(format!("force-launch-{safe}.txt"))
}

/// Writes a short-lived (`120 s`) per-game one-shot token authorizing an app-initiated launch
/// (`force_3d == true` for Full-SBS 3D, `false` for app-initiated 2D standby) even on a
/// `stereo-status: build` recipe.
pub fn write_force_launch_token(
    paths: &EnginePaths,
    store_key: &StoreKey,
    force_3d: bool,
    now_secs: u64,
) -> Result<(), String> {
    let path = force_token_path(paths, store_key);
    let expires = now_secs.saturating_add(FORCE_3D_TTL_SECS);
    let mode = if force_3d { "3d" } else { "standby" };
    let payload = format!(
        "{FORCE_LAUNCH_HEADER}\nstore_key\t{store_key}\nmode\t{mode}\nexpires\t{expires}\n"
    );
    crate::fsx::write_atomic(&path, payload.as_bytes())
        .map_err(|e| format!("{}: {e}", path.display()))
}

/// Backwards-compatible wrapper writing a 3D launch token.
pub fn write_force_3d_token(
    paths: &EnginePaths,
    store_key: &StoreKey,
    now_secs: u64,
) -> Result<(), String> {
    write_force_launch_token(paths, store_key, true, now_secs)
}

/// Always consumes and removes any matching per-game launch token, returning `Some(true)` for a
/// forced 3D launch, `Some(false)` for an app-initiated 2D standby launch, or `None` if absent/expired.
pub fn consume_force_launch_token(
    paths: &EnginePaths,
    store_key: &StoreKey,
    now_secs: u64,
) -> Option<bool> {
    let path = force_token_path(paths, store_key);
    let text = fs::read_to_string(&path).ok()?;
    let _ = fs::remove_file(&path);
    let mut lines = text.lines();
    if lines.next() != Some(FORCE_LAUNCH_HEADER) {
        return None;
    }
    let mut recorded_key: Option<&str> = None;
    let mut mode: Option<&str> = None;
    let mut expires: u64 = 0;
    for line in lines {
        if let Some((k, v)) = line.split_once('\t') {
            match k {
                "store_key" => recorded_key = Some(v.trim()),
                "mode" => mode = Some(v.trim()),
                "expires" => expires = v.trim().parse::<u64>().unwrap_or(0),
                _ => {}
            }
        }
    }
    let wanted = store_key.to_string();
    if recorded_key == Some(wanted.as_str()) && now_secs <= expires {
        match mode {
            Some("3d") => Some(true),
            Some("standby") => Some(false),
            _ => None,
        }
    } else {
        None
    }
}

/// Consumes a matching token and returns `true` iff it authorized a 3D launch.
pub fn consume_force_3d_token(paths: &EnginePaths, store_key: &StoreKey, now_secs: u64) -> bool {
    consume_force_launch_token(paths, store_key, now_secs) == Some(true)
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
            let desired_pixels = if glasses == GlassesState::ThreeD {
                (3840, 1080)
            } else {
                (1920, 1080)
            };
            if let Some(conn) = drm_connector {
                let wanted = drm_connector_to_output_name(conn);
                if let Some(exact) = active.iter().find(|o| o.name.eq_ignore_ascii_case(wanted)) {
                    return Some((*exact).clone());
                }
                return active
                    .iter()
                    .find(|o| !is_internal_panel(&o.name) && o.mode_pixels == desired_pixels)
                    .map(|o| (*o).clone());
            }
            active
                .iter()
                .find(|o| !is_internal_panel(&o.name) && o.mode_pixels == desired_pixels)
                .or_else(|| active.iter().find(|o| !is_internal_panel(&o.name)))
                .map(|o| (*o).clone())
        }
    }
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

/// Parses `(state_char, ppid, starttime_ticks)` from `/proc/<pid>/stat`.
pub fn proc_stat_info(pid: u32) -> Option<(char, u32, u64)> {
    if pid == 0 {
        return None;
    }
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let rparen = stat.rfind(')')?;
    let fields: Vec<&str> = stat[rparen + 1..].split_whitespace().collect();
    let state = fields.first()?.chars().next()?;
    let ppid = fields.get(1)?.parse::<u32>().ok()?;
    // Field 22 in `/proc/<pid>/stat` is index 19 after `(comm)`.
    let start_ticks = fields.get(19)?.parse::<u64>().ok()?;
    Some((state, ppid, start_ticks))
}

/// Reads field-22 `starttime` ticks from `/proc/<pid>/stat`.
pub fn proc_start_ticks(pid: u32) -> Option<u64> {
    proc_stat_info(pid).map(|(_, _, ticks)| ticks)
}

/// Checks that `pid` is a live, non-zombie user-space process owned by the current effective UID.
pub fn user_pid_alive(pid: u32) -> bool {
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
    let Some((state, _, _)) = proc_stat_info(pid) else {
        return false;
    };
    if matches!(state, 'Z' | 'X' | 'x') {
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
            if let Some(rec_ticks) = extras
                .get("start_ticks")
                .and_then(|s| s.parse::<u64>().ok())
                .filter(|t| *t > 0)
            {
                if let Some(cur_ticks) = proc_start_ticks(record.pid) {
                    if cur_ticks != rec_ticks {
                        continue;
                    }
                }
            }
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
                    start_ticks: proc_start_ticks(record.pid).unwrap_or(0),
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
    match target {
        StoreKey::Steam(_) => STEAM_STORE
            .installed_games(paths)
            .ok()?
            .into_iter()
            .find(|g| &g.key == target)
            .map(|g| g.name),
        StoreKey::Native(_) => NATIVE_STORE
            .installed_games(paths)
            .ok()?
            .into_iter()
            .find(|g| &g.key == target)
            .map(|g| g.name),
        StoreKey::Epic(name) => Some(name.clone()),
    }
}

fn is_steam_runtime_tool_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.starts_with("proton ")
        || lower == "proton"
        || lower.starts_with("steam linux runtime")
        || lower.starts_with("steamworks shared")
}

fn process_tree_has_live_control_env(root_pid: u32) -> bool {
    for pid in collect_process_tree_pids(root_pid) {
        if let Ok(environ) = fs::read(format!("/proc/{pid}/environ")) {
            for entry in environ.split(|b| *b == 0) {
                if entry.starts_with(b"FLAT3D_LIVE_CONTROL=") {
                    return true;
                }
            }
        }
    }
    false
}

/// Fallback `/proc` scan finding running Steam (`reaper SteamLaunch AppId=<id>`) or native games
/// that were started without `flat3d-run` (strictly ignoring `reaper ShaderCompile`).
fn scan_proc_for_unhooked_game(
    paths: &EnginePaths,
    recipes_map: &BTreeMap<StoreKey, Recipe>,
) -> Option<ActiveRunInfo> {
    use std::os::unix::fs::MetadataExt;
    let entries = fs::read_dir("/proc").ok()?;
    let installed: Vec<InstalledGame> = STEAM_STORE.installed_games(paths).unwrap_or_default();
    let current_uid = crate::sys::current_uid();

    for entry in entries.flatten() {
        let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else {
            continue;
        };
        if fs::metadata(entry.path()).ok().map(|m| m.uid()) != Some(current_uid) {
            continue;
        }
        let Some((state, _, start_ticks)) = proc_stat_info(pid) else {
            continue;
        };
        if matches!(state, 'Z' | 'X' | 'x') {
            continue;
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
        let first_base = Path::new(args[0])
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("");

        // 1. Steam launches always run under `reaper SteamLaunch AppId=<id> -- ...` (rejecting
        //    background `reaper ShaderCompile AppId=<id>` fossilize jobs).
        if first_base == "reaper" && args.contains(&"SteamLaunch") {
            for arg in &args {
                if let Some(id_str) = arg.strip_prefix("AppId=") {
                    if let Ok(appid) = id_str.parse::<u32>() {
                        if STEAM_HELPER_APPIDS.contains(&appid) {
                            continue;
                        }
                        let key = StoreKey::Steam(appid);
                        let inst_name = installed
                            .iter()
                            .find(|g| g.key == key)
                            .map(|g| g.name.clone());
                        if inst_name.as_deref().is_some_and(is_steam_runtime_tool_name) {
                            continue;
                        }
                        let recipe = recipes_map.get(&key);
                        let name = recipe
                            .map(|r| r.name.clone())
                            .or(inst_name)
                            .unwrap_or_else(|| format!("Steam App {appid}"));
                        let hooked_in_tree = process_tree_has_live_control_env(pid);
                        let route_supports_hot = hooked_in_tree
                            && recipe
                                .and_then(|r| r.route_id.as_deref())
                                .and_then(|id| crate::injectors::find_route(id))
                                .is_some_and(|h| {
                                    h.standby_env(&crate::injectors::RouteEnv::default())
                                        .is_some()
                                });
                        return Some(ActiveRunInfo {
                            store_key: Some(key),
                            appid,
                            pid,
                            start_ticks,
                            name: Some(name),
                            mode: if hooked_in_tree {
                                RunMode::ThreeD
                            } else {
                                RunMode::Flat
                            },
                            standby_route: None,
                            can_hot_switch: route_supports_hot,
                            unhooked: !hooked_in_tree,
                        });
                    }
                }
            }
        }

        // 2. Native titles matching `NativeStore` executable names.
        let lower_base = first_base.to_ascii_lowercase();
        let matched_slug = if matches!(lower_base.as_str(), "acnh" | "acnh-universal") {
            Some("acnh-universal")
        } else if matches!(
            lower_base.as_str(),
            "wipeout-universal.appimage"
                | "wipeout-x86_64.appimage"
                | "wipeout-launcher"
                | "wipeout-universal"
                | "gow3-probe"
        ) {
            Some("wipeout-universal")
        } else if matches!(
            lower_base.as_str(),
            "totk-universal.appimage" | "totk" | "totk-native" | "totk-universal"
        ) {
            Some("totk-universal")
        } else {
            None
        };
        if let Some(slug) = matched_slug {
            let key = StoreKey::Native(slug.to_string());
            let name = recipes_map
                .get(&key)
                .map(|r| r.name.clone())
                .unwrap_or_else(|| slug.to_string());
            let hooked = process_tree_has_live_control_env(pid);
            return Some(ActiveRunInfo {
                store_key: Some(key),
                appid: 0,
                pid,
                start_ticks,
                name: Some(name),
                mode: if hooked {
                    RunMode::ThreeD
                } else {
                    RunMode::Flat
                },
                standby_route: None,
                can_hot_switch: false,
                unhooked: !hooked,
            });
        }
    }
    None
}

/// Collects `root_pid` and all live user-owned descendant PIDs currently in `/proc`.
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
            if let Some((state, ppid, _)) = proc_stat_info(pid) {
                if !matches!(state, 'Z' | 'X' | 'x') {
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
    visited
        .into_iter()
        .filter(|pid| user_pid_alive(*pid))
        .collect()
}

/// Builds the temporary KWin 6 JavaScript snippet that moves matching game windows onto
/// `output_name` without touching unrelated desktop windows or tripping KWin 6's `Rect -> RectF`
/// `QMetaType` conversion.
pub fn build_kwin_move_script(output_name: &str, appid: u32, pids: &[u32]) -> String {
    let target_json = serde_json::to_string(output_name).unwrap_or_else(|_| "\"DP-1\"".to_string());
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
    let steam_class_json =
        serde_json::to_string(&steam_class).unwrap_or_else(|_| "\"\"".to_string());
    format!(
        r#"(function() {{
    var targetName = {target_json};
    var targetPids = [{pid_list}];
    var steamClass = {steam_class_json};
    if (targetPids.length === 0 && steamClass === "") {{ return; }}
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
    for (var j = 0; j < wins.length; ++j) {{
        var w = wins[j];
        if (!w || w.specialWindow || w.desktopWindow || w.dock || w.hidden || w.minimized || !w.fullScreenable || w.width < 320 || w.height < 200) {{ continue; }}
        var rc = (w.resourceClass || "").toString().toLowerCase();
        var rn = (w.resourceName || "").toString().toLowerCase();
        var cap = (w.caption || "").toString().toLowerCase();
        if (rc.indexOf("flat3d") !== -1 || cap.indexOf("flat to 3d") !== -1) {{ continue; }}
        var hit = false;
        if (targetPids.indexOf(w.pid) !== -1) {{ hit = true; }}
        if (steamClass !== "" && (rc === steamClass || rn === steamClass)) {{ hit = true; }}
        if (hit) {{
            matched.push(w);
        }}
    }}
    if (matched.length === 0) {{ return; }}
    var g = targetScreen.geometry;
    for (var k = 0; k < matched.length; ++k) {{
        var win = matched[k];
        var wasFs = win.fullScreen;
        var shouldFs = wasFs || (win.normalWindow && !win.dialog && !win.utility && !win.splash);
        if (wasFs) {{ win.fullScreen = false; }}
        workspace.sendClientToScreen(win, targetScreen);
        if (shouldFs) {{
            win.frameGeometry = {{ x: g.x, y: g.y, width: g.width, height: g.height }};
            win.fullScreen = true;
        }}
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
    let _guard = ROUTING_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
    route_window_to_display_locked(paths, runner, glasses, drm_connector, run)
}

fn route_window_to_display_locked(
    paths: &EnginePaths,
    runner: &mut dyn CommandRunner,
    glasses: GlassesState,
    drm_connector: Option<&str>,
    run: Option<&ActiveRunInfo>,
) -> Result<String, String> {
    let Some(run) = run else {
        return Err("no active game window to route".to_string());
    };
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

    let appid = run.appid;
    let pids = collect_process_tree_pids(run.pid);
    if appid == 0 && pids.is_empty() {
        return Err("active run process exited before routing".to_string());
    }

    // 1. KWin 6 Wayland window routing via unique per-invocation DBus script.
    let mut kwin_routed = false;
    let seq = KWIN_SCRIPT_SEQ.fetch_add(1, Ordering::Relaxed);
    let my_pid = std::process::id();
    let script_path = paths
        .state_dir
        .join(format!("kwin-route-{my_pid}-{seq}.js"));
    let plugin_name = format!("flat3d_xreal_route_{my_pid}_{seq}");
    let script_body = build_kwin_move_script(&target.name, appid, &pids);
    if crate::fsx::write_atomic(&script_path, script_body.as_bytes()).is_ok() {
        let qdbus = select_qdbus_bin(runner);
        let loaded = run_compositor_cmd(
            runner,
            &[
                qdbus.clone(),
                "org.kde.KWin".into(),
                "/Scripting".into(),
                "org.kde.kwin.Scripting.loadScript".into(),
                script_path.to_string_lossy().into_owned(),
                plugin_name.clone(),
            ],
        );
        if loaded.success {
            if let Ok(script_id) = loaded.stdout.trim().parse::<u32>() {
                let ran = run_compositor_cmd(
                    runner,
                    &[
                        qdbus.clone(),
                        "org.kde.KWin".into(),
                        format!("/Scripting/Script{script_id}"),
                        "org.kde.kwin.Script.run".into(),
                    ],
                );
                kwin_routed = ran.success;
            }
            let _ = run_compositor_cmd(
                runner,
                &[
                    qdbus,
                    "org.kde.KWin".into(),
                    "/Scripting".into(),
                    "org.kde.kwin.Scripting.unloadScript".into(),
                    plugin_name,
                ],
            );
        }
        let _ = fs::remove_file(&script_path);
    }

    // 2. X11 / Xwayland `xdotool --onlyvisible` fallback only when KWin DBus scripting was
    //    unavailable, resolving physical X11 `+X+Y` output coordinates via `xrandr --query` so
    //    scaled internal panels (`eDP-1` at 1.5x/1.6x) never skew window offsets.
    if !kwin_routed && glasses != GlassesState::NotConnected {
        let (target_w, target_h) = match glasses {
            GlassesState::ThreeD => (3840u32, 1080u32),
            GlassesState::Normal => (1920u32, 1080u32),
            GlassesState::NotConnected => (0, 0),
        };
        let (x11_x, x11_y) =
            resolve_xrandr_output_origin(runner, &target.name).unwrap_or(target.pos);
        let mut x11_windows: Vec<String> = Vec::new();
        if appid > 0 {
            let out = run_compositor_cmd(
                runner,
                &[
                    "xdotool".into(),
                    "search".into(),
                    "--onlyvisible".into(),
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
                        "--onlyvisible".into(),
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
            if !x11_window_is_main_surface(runner, &wid) {
                continue;
            }
            let _ = run_compositor_cmd(
                runner,
                &[
                    "xdotool".into(),
                    "windowmove".into(),
                    wid.clone(),
                    x11_x.to_string(),
                    x11_y.to_string(),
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
    }

    Ok(target.name)
}

fn resolve_xrandr_output_origin(
    runner: &mut dyn CommandRunner,
    output_name: &str,
) -> Option<(i32, i32)> {
    let out = run_compositor_cmd(runner, &["xrandr".into(), "--query".into()]);
    if !out.success {
        return None;
    }
    for line in out.stdout.lines() {
        let mut parts = line.split_whitespace();
        let Some(name) = parts.next() else {
            continue;
        };
        if !name.eq_ignore_ascii_case(output_name) {
            continue;
        }
        if parts.next() != Some("connected") {
            continue;
        }
        for tok in parts {
            // Match `<W>x<H>+<X>+<Y>` (e.g. `3840x1080+2560+0`).
            if let Some((_wh, xy)) = tok.split_once('+') {
                if let Some((xs, ys)) = xy.split_once('+') {
                    if let (Ok(x), Ok(y)) = (xs.parse::<i32>(), ys.parse::<i32>()) {
                        return Some((x, y));
                    }
                }
            }
        }
    }
    None
}

fn x11_window_is_main_surface(runner: &mut dyn CommandRunner, wid: &str) -> bool {
    let geom = run_compositor_cmd(
        runner,
        &[
            "xdotool".into(),
            "getwindowgeometry".into(),
            "--shell".into(),
            wid.to_string(),
        ],
    );
    if !geom.success {
        return false;
    }
    let mut w: u32 = 0;
    let mut h: u32 = 0;
    for line in geom.stdout.lines() {
        if let Some(val) = line.strip_prefix("WIDTH=") {
            w = val.trim().parse::<u32>().unwrap_or(0);
        } else if let Some(val) = line.strip_prefix("HEIGHT=") {
            h = val.trim().parse::<u32>().unwrap_or(0);
        }
    }
    w >= 320 && h >= 200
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

fn steam_client_running() -> bool {
    use std::os::unix::fs::MetadataExt;
    let Ok(entries) = fs::read_dir("/proc") else {
        return false;
    };
    let uid = crate::sys::current_uid();
    for entry in entries.flatten() {
        let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else {
            continue;
        };
        if fs::metadata(entry.path()).ok().map(|m| m.uid()) != Some(uid) {
            continue;
        }
        if let Ok(comm) = fs::read_to_string(entry.path().join("comm")) {
            if comm.trim() == "steam" && user_pid_alive(pid) {
                return true;
            }
        }
    }
    false
}

fn steam_wrapper_has_app_in_vdf(text: &str, appid: u32) -> bool {
    crate::steam::launch_options_in_localconfig(text, appid)
        .ok()
        .flatten()
        .is_some_and(|opts| crate::launch_options::has_wrapper(&opts))
}

fn steam_wrapper_already_in_localconfig(paths: &EnginePaths, appid: u32) -> bool {
    let steam_root = crate::steam::screenshots::default_steam_root(&paths.home);
    let userdata = steam_root.join("userdata");
    let Ok(users) = fs::read_dir(userdata) else {
        return true;
    };
    let mut saw_config = false;
    for user in users.flatten() {
        let cfg = user.path().join("config").join("localconfig.vdf");
        if let Ok(text) = fs::read_to_string(&cfg) {
            saw_config = true;
            if steam_wrapper_has_app_in_vdf(&text, appid) {
                return true;
            }
        }
    }
    // In hermetic unit tests without `userdata/*/config/localconfig.vdf`, allow URI dispatch.
    !saw_config
}

/// Returns `true` iff launching `store_key` flat from `flat3d-app` will pre-arm a 2D standby hook.
pub fn can_launch_in_standby(paths: &EnginePaths, store_key: &StoreKey) -> bool {
    let StoreKey::Steam(appid) = store_key else {
        return false;
    };
    let switches = crate::switches::read_settings(&paths.settings()).unwrap_or_default();
    if !switches.game_on(*appid) {
        return false;
    }
    let recipes_map = load_all_recipes(&paths.recipe_dirs);
    let Some(rec) = recipes_map.get(store_key) else {
        return false;
    };
    if rec.safe != "yes" {
        return false;
    }
    rec.route_id
        .as_deref()
        .and_then(crate::injectors::find_route)
        .and_then(|h| h.standby_env(&crate::injectors::RouteEnv::default()))
        .is_some()
}

/// Returns the canonical store key of an active, hooked 3D game session when one is running.
pub fn active_3d_store_key(paths: &EnginePaths) -> Option<String> {
    detect_active_run(paths)
        .filter(|r| !r.unhooked && (r.mode == RunMode::ThreeD || r.can_hot_switch))
        .and_then(|r| r.store_key)
        .map(|k| k.to_string())
}

fn resolve_native_executable(dir: &Path, slug: &str) -> Option<PathBuf> {
    let candidates: &[&str] = match slug {
        "acnh-universal" => &["acnh", "acnh-universal"],
        "wipeout-universal" => &[
            "Wipeout-Universal.AppImage",
            "wipeout-x86_64.AppImage",
            "wipeout-launcher",
            "wipeout-universal",
            "gow3-probe",
        ],
        "totk-universal" => &[
            "TOTK-Universal.AppImage",
            "totk-universal.AppImage",
            "totk",
            "totk-native",
            "totk-universal",
        ],
        _ => &[],
    };
    for name in candidates {
        let p = dir.join(name);
        if p.is_file() {
            return Some(p);
        }
    }
    None
}

fn valid_env_name(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn preflight_steam_wrapper(
    paths: &EnginePaths,
    store_key: &StoreKey,
    appid: u32,
    game_name: &str,
    require_wrapper_now: bool,
) -> Result<(), String> {
    let had_wrapper = steam_wrapper_already_in_localconfig(paths, appid);
    let _ = STEAM_STORE.add_wrapper(paths, store_key);
    if require_wrapper_now && !had_wrapper && steam_client_running() {
        return Err(format!(
            "Added flat3d-run to Steam launch options for {game_name}; restart Steam once (or sync in Game Mode) so Steam loads the launch wrapper."
        ));
    }
    Ok(())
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
    if let Some(rec) = recipe {
        if rec.safe != "yes" {
            return Err(format!(
                "refused: {} is marked stereo-safe: {}",
                rec.name, rec.safe
            ));
        }
    }
    let game_name = recipe
        .map(|r| r.name.clone())
        .or_else(|| lookup_installed_name(paths, Some(store_key)))
        .unwrap_or_else(|| store_key.to_string());

    match store_key {
        StoreKey::Steam(appid) => {
            let want_standby = !force_3d && can_launch_in_standby(paths, store_key);
            preflight_steam_wrapper(
                paths,
                store_key,
                *appid,
                &game_name,
                force_3d || want_standby,
            )?;
            if force_3d || want_standby {
                let _ = write_force_launch_token(paths, store_key, force_3d, now_secs);
            }
            let _ =
                crate::live_control::set(paths, store_key, None, Some(force_3d), Some(force_3d));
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
            let installed = NATIVE_STORE
                .installed_games(paths)
                .map_err(|e| format!("{}: {}", e.code, e.message))?
                .into_iter()
                .find(|g| g.key == *store_key)
                .ok_or_else(|| format!("not-found: {game_name} is not installed"))?;
            let exe = resolve_native_executable(&installed.install_dir, slug).ok_or_else(|| {
                format!(
                    "not-found: native executable for {game_name} not found in {}",
                    installed.install_dir.display()
                )
            })?;

            // Run from `installed.install_dir` and pass env overrides/unsets via `/usr/bin/env`
            // positional argv (zero shell string interpolation).
            let mut argv: Vec<String> = vec![
                "sh".into(),
                "-c".into(),
                "cd \"$1\" && shift && nohup \"$@\" </dev/null >/dev/null 2>&1 & printf '%s\\n' \"$!\""
                    .into(),
                "_".into(),
                installed.install_dir.to_string_lossy().into_owned(),
                "env".into(),
            ];
            if force_3d {
                if let Some(rec) = recipe {
                    let route_env = crate::injectors::ensure_applied(
                        installed,
                        rec,
                        &BTreeMap::new(),
                        paths,
                        runner,
                    )?;
                    for u in &route_env.unset {
                        if valid_env_name(u) {
                            argv.push("-u".into());
                            argv.push(u.clone());
                        }
                    }
                    for (k, v) in
                        route_env
                            .env
                            .into_iter()
                            .chain(crate::live_control::launch_env_with_mode(
                                paths, store_key, &rec.depth, true, true,
                            ))
                    {
                        if valid_env_name(&k) {
                            argv.push(format!("{k}={v}"));
                        }
                    }
                    argv.push(exe.to_string_lossy().into_owned());
                    argv.extend(route_env.args);
                } else {
                    argv.push(exe.to_string_lossy().into_owned());
                }
            } else {
                let _ = crate::live_control::set(paths, store_key, None, Some(false), Some(false));
                argv.push(exe.to_string_lossy().into_owned());
            }

            let out = runner.run(&argv);
            if !out.success {
                return Err(format!(
                    "failed to launch {game_name}: {}",
                    out.stderr.trim()
                ));
            }
            if let Ok(spawned_pid) = out.stdout.trim().parse::<u32>() {
                if spawned_pid > 0 {
                    let rec = RunRecord {
                        appid: 0,
                        pid: spawned_pid,
                        mode: if force_3d {
                            RunMode::ThreeD
                        } else {
                            RunMode::Flat
                        },
                    };
                    let ticks = proc_start_ticks(spawned_pid).unwrap_or(0);
                    let text = format!(
                        "{}store_key\t{store_key}\nstart_ticks\t{ticks}\n",
                        rec.to_text()
                    );
                    let rdir = runs_dir(&paths.state_dir.to_string_lossy());
                    let _ = fs::create_dir_all(rdir);
                    let rpath = PathBuf::from(run_record_path(
                        &paths.state_dir.to_string_lossy(),
                        spawned_pid,
                    ));
                    let _ = crate::fsx::write_atomic(&rpath, text.as_bytes());
                }
            }
            Ok(game_name)
        }
        StoreKey::Epic(_) => Err(
            "not-built: Epic SteamOS launcher direct launch is not built yet: #450 (WP-31)".into(),
        ),
    }
}

/// Gracefully stops the verified running unhooked game `pid` (waiting for its entire process tree
/// to exit) and relaunches `store_key` in Full-SBS 3D.
///
/// Validates recipe safety, store support, and Steam `localconfig.vdf` wrapper readiness *before*
/// signaling `pid` so a running game is never killed when relaunch would be refused (`SPEC.md` M40).
pub fn relaunch_in_3d(
    paths: &EnginePaths,
    runner: &mut dyn CommandRunner,
    store_key: &StoreKey,
    pid: u32,
    expected_start_ticks: u64,
    now_secs: u64,
) -> Result<String, String> {
    let recipes_map = load_all_recipes(&paths.recipe_dirs);
    let recipe = recipes_map.get(store_key);
    if let Some(rec) = recipe {
        if rec.safe != "yes" {
            return Err(format!(
                "refused: {} is marked stereo-safe: {}",
                rec.name, rec.safe
            ));
        }
    }
    let game_name = recipe
        .map(|r| r.name.clone())
        .or_else(|| lookup_installed_name(paths, Some(store_key)))
        .unwrap_or_else(|| store_key.to_string());
    match store_key {
        StoreKey::Steam(appid) => {
            preflight_steam_wrapper(paths, store_key, *appid, &game_name, true)?;
        }
        StoreKey::Native(slug) => {
            let installed = NATIVE_STORE
                .installed_games(paths)
                .map_err(|e| format!("{}: {}", e.code, e.message))?
                .into_iter()
                .find(|g| g.key == *store_key)
                .ok_or_else(|| format!("not-found: {game_name} is not installed"))?;
            if resolve_native_executable(&installed.install_dir, slug).is_none() {
                return Err(format!(
                    "not-found: native executable for {game_name} not found in {}",
                    installed.install_dir.display()
                ));
            }
        }
        StoreKey::Epic(_) => {
            return Err(
                "not-built: Epic SteamOS launcher direct launch is not built yet: #450 (WP-31)"
                    .into(),
            );
        }
    }

    let pid_matches = pid > 0
        && user_pid_alive(pid)
        && (expected_start_ticks == 0 || proc_start_ticks(pid) == Some(expected_start_ticks));
    if pid_matches {
        let tree = collect_process_tree_pids(pid);
        if !tree.is_empty() {
            let mut term_cmd = vec!["kill".to_string(), "-TERM".to_string()];
            term_cmd.extend(tree.iter().rev().map(u32::to_string));
            let _ = runner.run(&term_cmd);
            for _ in 0..40 {
                if tree.iter().all(|p| !user_pid_alive(*p)) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            let survivors: Vec<u32> = tree.into_iter().filter(|p| user_pid_alive(*p)).collect();
            if !survivors.is_empty() {
                let mut kill_cmd = vec!["kill".to_string(), "-KILL".to_string()];
                kill_cmd.extend(survivors.iter().rev().map(u32::to_string));
                let _ = runner.run(&kill_cmd);
                for _ in 0..15 {
                    if survivors.iter().all(|p| !user_pid_alive(*p)) {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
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
    let _guard = ROUTING_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
    let prefs = load_auto_prefs(paths);
    let switches = crate::switches::read_settings(&paths.settings()).unwrap_or_default();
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
            if run.can_hot_switch || (!run.unhooked && run.mode == RunMode::ThreeD) {
                if let Some(key) = &run.store_key {
                    let _ = crate::live_control::set(paths, key, None, Some(false), Some(false));
                    hot_switched = run.can_hot_switch;
                }
            }
            let output_name =
                route_window_to_display_locked(paths, runner, next, drm_connector, Some(&run))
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
                let switch_on = run.appid == 0 || switches.game_on(run.appid);
                let routed_out = if prefs.auto_route_display {
                    route_window_to_display_locked(paths, runner, next, drm_connector, Some(&run))
                        .ok()
                } else {
                    None
                };
                let output_name = routed_out.unwrap_or_else(|| {
                    drm_connector
                        .map(drm_connector_to_output_name)
                        .unwrap_or("Xreal")
                        .to_string()
                });
                if !switch_on {
                    return if prefs.auto_route_display {
                        TransitionOutcome::RoutedFlatOnXreal {
                            game_name,
                            output_name,
                            hot_switched: false,
                        }
                    } else {
                        TransitionOutcome::NoAction
                    };
                }
                if run.can_hot_switch || (!run.unhooked && run.mode == RunMode::ThreeD) {
                    if let Some(key) = &run.store_key {
                        let _ = crate::live_control::set(paths, key, None, Some(true), Some(true));
                        return TransitionOutcome::HotSwitchedToFullSbs {
                            store_key: key.to_string(),
                            game_name,
                            output_name,
                        };
                    }
                }
                let relaunch_key = run
                    .store_key
                    .as_ref()
                    .filter(|k| match k {
                        StoreKey::Steam(appid) => {
                            let had = steam_wrapper_already_in_localconfig(paths, *appid);
                            let _ = STEAM_STORE.add_wrapper(paths, k);
                            had || !steam_client_running()
                        }
                        StoreKey::Native(_) => true,
                        StoreKey::Epic(_) => false,
                    })
                    .map(ToString::to_string);
                return TransitionOutcome::NeedsRelaunchForFullSbs {
                    store_key: relaunch_key,
                    appid: run.appid,
                    pid: run.pid,
                    start_ticks: run.start_ticks,
                    game_name,
                };
            }

            if prefs.auto_launch_on_sbs {
                if let Some(raw_key) = prefs.armed_store_key.as_deref() {
                    if let Some(key) = parse_store_key(raw_key) {
                        let switch_on = match &key {
                            StoreKey::Steam(appid) => switches.game_on(*appid),
                            _ => true,
                        };
                        if switch_on {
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
            if run.can_hot_switch || (!run.unhooked && run.mode == RunMode::ThreeD) {
                if let Some(key) = &run.store_key {
                    let _ = crate::live_control::set(paths, key, None, Some(false), Some(false));
                    hot_switched = run.can_hot_switch;
                }
            }
            let output_name = route_window_to_display_locked(paths, runner, next, None, Some(&run))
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
    fn kwin_script_uses_rect_literal_and_has_no_unmatched_fullscreen_hijack() {
        let js = build_kwin_move_script("DP-1", 482400, &[1234]);
        assert!(
            js.contains("win.frameGeometry = { x: g.x, y: g.y, width: g.width, height: g.height }")
        );
        assert!(!js.contains("fallbackFs"));
    }

    #[test]
    fn force_3d_token_is_per_key_and_always_consumed_once() {
        let root = std::env::temp_dir().join(format!("flat3d-xreal-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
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
        let paths = EnginePaths::from_env(&env, 1000).unwrap();
        let key_a = StoreKey::Steam(482400);
        let key_b = StoreKey::Steam(1915380);

        write_force_3d_token(&paths, &key_a, 500).unwrap();
        write_force_launch_token(&paths, &key_b, false, 500).unwrap();
        assert_eq!(consume_force_launch_token(&paths, &key_b, 510), Some(false));
        assert!(consume_force_3d_token(&paths, &key_a, 510));
        assert!(!consume_force_3d_token(&paths, &key_a, 511));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn standby_never_prearms_in_3d_mode_or_when_app_is_closed_on_not_connected() {
        let root = std::env::temp_dir().join(format!("flat3d-standby-gate-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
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
        let paths = EnginePaths::from_env(&env, 1000).unwrap();
        save_auto_prefs(&paths, &XrealAutoPrefs::default()).unwrap();

        assert!(!standby_prearm_enabled(&paths, GlassesState::ThreeD));
        assert!(!standby_prearm_enabled(&paths, GlassesState::Normal));
        assert!(!standby_prearm_enabled(&paths, GlassesState::NotConnected));

        touch_app_heartbeat(&paths);
        assert!(standby_prearm_enabled(&paths, GlassesState::Normal));
        assert!(standby_prearm_enabled(&paths, GlassesState::NotConnected));
        assert!(!standby_prearm_enabled(&paths, GlassesState::ThreeD));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn steam_vdf_wrapper_detection_checks_target_app_only_and_handles_bare_flat3d_run() {
        let vdf = r#""UserLocalConfigStore"
{
	"Software"
	{
		"Valve"
		{
			"Steam"
			{
				"apps"
				{
					"482400"
					{
						"LaunchOptions"		"flat3d-run %command%"
					}
					"870780"
					{
						"LaunchOptions"		"/opt/flat3d/bin/flat3d-run %command%"
					}
					"2138710"
					{
						"LaunchOptions"		"\"/opt/flat3d/bin/flat3d-run\" %command%"
					}
					"1915380"
					{
						"LastPlayed"		"1700000000"
					}
				}
			}
		}
	}
}
"#;
        assert!(steam_wrapper_has_app_in_vdf(vdf, 482400));
        assert!(steam_wrapper_has_app_in_vdf(vdf, 870780));
        assert!(steam_wrapper_has_app_in_vdf(vdf, 2138710));
        assert!(!steam_wrapper_has_app_in_vdf(vdf, 1915380));
    }

    #[test]
    fn active_3d_non_standby_route_hot_switches_without_false_relaunch_prompt() {
        let root =
            std::env::temp_dir().join(format!("flat3d-active3d-route-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("recipes")).unwrap();
        fs::create_dir_all(root.join("home")).unwrap();
        fs::create_dir_all(root.join("run")).unwrap();
        fs::write(
            root.join("recipes/870780-control.recipe"),
            "name: Control\nstereo-status: works-now\nroute: geo11\nstereo-route: geo-11 sbs\nstereo-engine: northlight\nstereo-api: dx11\nstereo-mod: none\nstereo-free: yes\nstereo-safe: yes\nstereo-checked: 2026-12-12\ngeo11-fix: control-fix\ngeo11-exe: Control_DX11.exe\ngeo11-layout: sbs\n",
        )
        .unwrap();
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
        let self_pid = std::process::id();
        let rdir = paths.state_dir.join("runs");
        fs::create_dir_all(&rdir).unwrap();
        let rec = RunRecord {
            appid: 870780,
            pid: self_pid,
            mode: RunMode::ThreeD,
        };
        fs::write(rdir.join(format!("run-{self_pid}.txt")), rec.to_text()).unwrap();

        let mut runner = FakeRunner::new();
        let outcome = handle_glasses_transition(
            &paths,
            &mut runner,
            GlassesState::ThreeD,
            Some("card0-DP-1"),
            1000,
        );
        assert!(matches!(
            outcome,
            TransitionOutcome::HotSwitchedToFullSbs {
                ref store_key,
                ref game_name,
                ..
            } if store_key == "steam:870780" && game_name == "Control"
        ));
        assert_eq!(active_3d_store_key(&paths).as_deref(), Some("steam:870780"));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn idle_switch_to_3d_auto_launches_armed_game() {
        let root = std::env::temp_dir().join(format!("flat3d-autolaunch-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("recipes")).unwrap();
        fs::create_dir_all(root.join("home")).unwrap();
        fs::create_dir_all(root.join("run")).unwrap();
        fs::write(
            root.join("recipes/482400-system-shock.recipe"),
            "name: System Shock\nstereo-status: build\nroute: ue4-sbs\nstereo-route: ue4\nstereo-engine: unreal\nstereo-api: dx11\nstereo-mod: none\nstereo-free: yes\nstereo-safe: yes\nstereo-checked: 2026-12-27\n",
        )
        .unwrap();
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
