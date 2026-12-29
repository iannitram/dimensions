//! Unreal Engine 5.2 - 5.4 `-emulatestereo` LWC `dxgi.dll` stereo proxy and `flat3d-ue5-sbs.ini`
//! staging (`route: ue5-sbs`, rulings 52, 66, 67, 74, 75, 77, 78, 79).
//!
//! # Architectural Purpose
//! Shipping UE 5.2 - 5.4 titles compiled with `FFakeStereoRenderingDevice` intact render two real
//! `1920x1080` eye views per frame side by side when launched with `-emulatestereo -windowed
//! -ResX=3840 -ResY=1080`, while the `dxgi.dll` proxy built from `games/ue5-sbs/` supplies live
//! `FMinimalViewInfo.FOV`, `16:9` per-eye aspect (overriding UE 5.2's `640x480` `4:3` default),
//! parallel-camera LWC `double` IPD offsets, asymmetric frustum convergence, `16:9`
//! `bConstrainAspectRatio` unconstraining, and D3D12 / D3D11 per-eye HUD replay.

use crate::injectors::{ApplyContext, RouteEnv, RouteHandler};
use crate::recipes::{RouteSettings, StoreKey};
use crate::undo::{self, Journal};
use std::path::{Component, Path, PathBuf};

/// Exhaustive list of `.recipe` tuning keys accepted by `route: ue5-sbs`.
pub const UE5_SBS_KEYS: [&str; 8] = [
    "ue5-sbs-exe-dir",
    "ue5-sbs-rhi",
    "ue5-sbs-ipd-mm",
    "ue5-sbs-convergence-m",
    "ue5-sbs-fallback-fov-deg",
    "ue5-sbs-fov-from-game",
    "ue5-sbs-hud-sbs",
    "ue5-sbs-hud-16-9-shift",
];

/// Default interpupillary eye separation in millimetres (`64.0` mm, valid range `40.0..=85.0`).
pub const DEFAULT_IPD_MM: f32 = 64.0;
/// Minimum allowed `ue5-sbs-ipd-mm` setting in millimetres.
pub const MIN_IPD_MM: f32 = 40.0;
/// Maximum allowed `ue5-sbs-ipd-mm` setting in millimetres.
pub const MAX_IPD_MM: f32 = 85.0;

/// Default convergence distance in metres (`3.0` m; `0.0` = parallel eyes).
pub const DEFAULT_CONVERGENCE_M: f32 = 3.0;
/// Minimum non-zero `ue5-sbs-convergence-m` setting in metres.
pub const MIN_CONVERGENCE_M: f32 = 0.3;
/// Maximum `ue5-sbs-convergence-m` setting in metres.
pub const MAX_CONVERGENCE_M: f32 = 100.0;

/// Default fallback horizontal FOV in degrees (`85.0`, valid range `30.0..=150.0`).
pub const DEFAULT_FALLBACK_FOV_DEG: f32 = 85.0;
/// Minimum allowed `ue5-sbs-fallback-fov-deg` setting in degrees.
pub const MIN_FALLBACK_FOV_DEG: f32 = 30.0;
/// Maximum allowed `ue5-sbs-fallback-fov-deg` setting in degrees.
pub const MAX_FALLBACK_FOV_DEG: f32 = 150.0;

/// Relative path under `<paths.data>` where `tools/build-win.sh --ue5-sbs --install` installs the
/// cross-compiled Windows x64 `dxgi.dll` proxy.
pub const PLUGIN_REL_PATH: &str = "bin/ue5-sbs/dxgi.dll";

const PLUGIN_FILENAME: &str = "dxgi.dll";
const CONFIG_FILENAME: &str = "flat3d-ue5-sbs.ini";
const MARKER_FILENAME: &str = ".flat3d-ue5-sbs";
const BACKUP_SUFFIX: &str = ".flat3d-backup";

/// RHI launch flag preference for `route: ue5-sbs`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Ue5Rhi {
    /// Let the game choose its default RHI without appending `-dx11` or `-dx12`.
    #[default]
    Auto,
    /// Append `-dx11` on 3D launches (`DXVK` + D3D11 immediate-context HUD SBS replay).
    Dx11,
    /// Append `-dx12` on 3D launches (`vkd3d-proton` + D3D12 command-list HUD SBS replay).
    Dx12,
}

impl Ue5Rhi {
    fn parse(value: &str) -> Result<Self, String> {
        match value {
            "auto" => Ok(Self::Auto),
            "dx11" => Ok(Self::Dx11),
            "dx12" => Ok(Self::Dx12),
            _ => Err(format!(
                "bad value for `ue5-sbs-rhi`: `{value}` (expected `auto`, `dx11`, or `dx12`)"
            )),
        }
    }

    fn cli_flag(self) -> Option<&'static str> {
        match self {
            Self::Auto => None,
            Self::Dx11 => Some("-dx11"),
            Self::Dx12 => Some("-dx12"),
        }
    }
}

/// Validated stereo tuning parameters resolved from a `route: ue5-sbs` recipe's [`RouteSettings`].
#[derive(Debug, Clone, PartialEq)]
pub struct Ue5SbsSettings {
    /// Required relative executable folder inside `<game_dir>` (e.g. `"Frostpunk2/Binaries/Win64"`).
    pub exe_dir: String,
    /// RHI flag selection (`auto`, `dx11`, or `dx12`).
    pub rhi: Ue5Rhi,
    /// Interpupillary distance in millimetres (`40.0..=85.0`, default `64.0`).
    pub ipd_mm: f32,
    /// Zero-parallax convergence distance in metres (`0.0` for parallel, or `0.3..=100.0`).
    pub convergence_m: f32,
    /// Fallback horizontal FOV in degrees (`30.0..=150.0`, default `85.0`).
    pub fallback_fov_deg: f32,
    /// Whether to feed the live game camera FOV into stereo projection (`true`).
    pub fov_from_game: bool,
    /// Whether to replay full-width backbuffer UI/HUD draws into both eye halves (`true`).
    pub hud_sbs: bool,
    /// Whether Slate/UMG centers a `16:9` `[960..2880]` UI canvas on `3840x1080` (`false` default).
    pub hud_16_9_shift: bool,
}

impl Ue5SbsSettings {
    /// Parses and validates [`RouteSettings`] into [`Ue5SbsSettings`].
    pub fn from_route(settings: &RouteSettings) -> Result<Self, String> {
        let mut exe_dir: Option<String> = None;
        let mut rhi = Ue5Rhi::Auto;
        let mut ipd_mm = DEFAULT_IPD_MM;
        let mut convergence_m = DEFAULT_CONVERGENCE_M;
        let mut fallback_fov_deg = DEFAULT_FALLBACK_FOV_DEG;
        let mut fov_from_game = true;
        let mut hud_sbs = true;
        let mut hud_16_9_shift = false;

        for (key, value) in settings {
            match key.as_str() {
                "ue5-sbs-exe-dir" => {
                    if !is_safe_relative_subdir(value) {
                        return Err(format!(
                            "bad value for `ue5-sbs-exe-dir`: `{value}` (expected relative subfolder without `..` or leading `/`)"
                        ));
                    }
                    exe_dir = Some(value.clone());
                }
                "ue5-sbs-rhi" => {
                    rhi = Ue5Rhi::parse(value)?;
                }
                "ue5-sbs-ipd-mm" => {
                    ipd_mm = value
                        .parse::<f32>()
                        .ok()
                        .filter(|n| n.is_finite() && (MIN_IPD_MM..=MAX_IPD_MM).contains(n))
                        .ok_or_else(|| {
                            format!(
                                "bad value for `ue5-sbs-ipd-mm`: `{value}` (expected {MIN_IPD_MM:.1}..={MAX_IPD_MM:.1})"
                            )
                        })?;
                }
                "ue5-sbs-convergence-m" => {
                    convergence_m = value
                        .parse::<f32>()
                        .ok()
                        .filter(|n| {
                            n.is_finite()
                                && (*n == 0.0
                                    || (MIN_CONVERGENCE_M..=MAX_CONVERGENCE_M).contains(n))
                        })
                        .ok_or_else(|| {
                            format!(
                                "bad value for `ue5-sbs-convergence-m`: `{value}` (expected 0 or {MIN_CONVERGENCE_M:.1}..={MAX_CONVERGENCE_M:.1})"
                            )
                        })?;
                }
                "ue5-sbs-fallback-fov-deg" => {
                    fallback_fov_deg = value
                        .parse::<f32>()
                        .ok()
                        .filter(|n| {
                            n.is_finite()
                                && (MIN_FALLBACK_FOV_DEG..=MAX_FALLBACK_FOV_DEG).contains(n)
                        })
                        .ok_or_else(|| {
                            format!(
                                "bad value for `ue5-sbs-fallback-fov-deg`: `{value}` (expected {MIN_FALLBACK_FOV_DEG:.1}..={MAX_FALLBACK_FOV_DEG:.1})"
                            )
                        })?;
                }
                "ue5-sbs-fov-from-game" => {
                    fov_from_game = parse_yes_no("ue5-sbs-fov-from-game", value)?;
                }
                "ue5-sbs-hud-sbs" => {
                    hud_sbs = parse_yes_no("ue5-sbs-hud-sbs", value)?;
                }
                "ue5-sbs-hud-16-9-shift" => {
                    hud_16_9_shift = parse_yes_no("ue5-sbs-hud-16-9-shift", value)?;
                }
                other => {
                    return Err(format!("key `{other}` is not allowed for this route"));
                }
            }
        }

        let Some(exe_dir) = exe_dir else {
            return Err("missing required key `ue5-sbs-exe-dir` for `ue5-sbs` route".into());
        };

        Ok(Self {
            exe_dir,
            rhi,
            ipd_mm,
            convergence_m,
            fallback_fov_deg,
            fov_from_game,
            hud_sbs,
            hud_16_9_shift,
        })
    }

    /// Renders deterministic `flat3d-ue5-sbs.ini` contents consumed at startup by
    /// `games/ue5-sbs` (`dxgi.dll`).
    pub fn to_ini_text(&self) -> String {
        format!(
            "; Generated by flat3d-inject (route: ue5-sbs)\n\
             [ue5-sbs]\n\
             ipd_mm={}\n\
             convergence_m={}\n\
             fallback_fov_deg={}\n\
             enabled=1\n\
             fov_from_game={}\n\
             swap_eyes=0\n\
             hud_sbs={}\n\
             hud_16_9_shift={}\n",
            format_decimal(self.ipd_mm),
            format_decimal(self.convergence_m),
            format_decimal(self.fallback_fov_deg),
            if self.fov_from_game { 1 } else { 0 },
            if self.hud_sbs { 1 } else { 0 },
            if self.hud_16_9_shift { 1 } else { 0 },
        )
    }
}

/// [`RouteHandler`] implementation for Unreal Engine 5.2 - 5.4 `-emulatestereo` games
/// (`route: ue5-sbs`).
pub struct Ue5SbsRoute;

/// Single static [`RouteHandler`] value exported by the `ue5-sbs` route module.
pub static ROUTE: Ue5SbsRoute = Ue5SbsRoute;

impl RouteHandler for Ue5SbsRoute {
    /// Returns `"ue5-sbs"`, matched against `route: ue5-sbs` in `.recipe` files.
    fn id(&self) -> &'static str {
        "ue5-sbs"
    }

    /// Returns [`UE5_SBS_KEYS`].
    fn allowed_keys(&self) -> &'static [&'static str] {
        &UE5_SBS_KEYS
    }

    /// Validates `ue5-sbs-*` settings via [`Ue5SbsSettings::from_route`].
    fn check_settings(&self, settings: &RouteSettings) -> Result<(), String> {
        Ue5SbsSettings::from_route(settings).map(|_| ())
    }

    /// Returns an empty pin list because `dxgi.dll` is cross-compiled locally via
    /// `tools/build-win.sh --ue5-sbs --install`.
    fn pins_to_fetch(&self, _settings: &RouteSettings) -> Vec<String> {
        Vec::new()
    }

    /// Stages `<paths.data>/bin/ue5-sbs/dxgi.dll`, `flat3d-ue5-sbs.ini`, and `.flat3d-ue5-sbs` into
    /// `<ctx.game.install_dir>/<ue5-sbs-exe-dir>` through the unified [`Journal`] and returns
    /// `WINEDLLOVERRIDES="dxgi=n,b"` plus `-emulatestereo -windowed -ResX=3840 -ResY=1080` (and
    /// `-dx11` / `-dx12` when configured).
    fn apply(&self, ctx: &ApplyContext<'_>) -> Result<(Journal, RouteEnv), String> {
        let parsed =
            Ue5SbsSettings::from_route(ctx.settings).map_err(|e| format!("bad-recipe: {e}"))?;
        let plugin_source = ctx.paths.data.join(PLUGIN_REL_PATH);
        let journal = apply_files(
            ctx.game.key.clone(),
            &ctx.game.install_dir,
            &plugin_source,
            &parsed,
        )?;
        Ok((journal, ue5_sbs_route_env(parsed.rhi)))
    }

    fn standby_env(&self, three_d_env: &RouteEnv) -> Option<RouteEnv> {
        Some(crate::injectors::standby_1080p_env(three_d_env))
    }
}

/// Constructs the launch-time [`RouteEnv`] for `route: ue5-sbs` under Proton.
pub fn ue5_sbs_route_env(rhi: Ue5Rhi) -> RouteEnv {
    let mut args = vec![
        "-emulatestereo".into(),
        "-windowed".into(),
        "-ResX=3840".into(),
        "-ResY=1080".into(),
    ];
    if let Some(flag) = rhi.cli_flag() {
        args.push(flag.into());
    }
    RouteEnv {
        env: vec![("WINEDLLOVERRIDES".into(), "dxgi=n,b".into())],
        unset: Vec::new(),
        args,
    }
}

/// Stages `plugin_source` (`dxgi.dll`), `flat3d-ue5-sbs.ini`, and `.flat3d-ue5-sbs` into
/// `<game_dir>/<settings.exe_dir>`, recording every created directory, created file, or replaced
/// file in a [`Journal`] and rolling back via [`undo::rollback`] on any error.
pub fn apply_files(
    key: StoreKey,
    game_dir: &Path,
    plugin_source: &Path,
    settings: &Ue5SbsSettings,
) -> Result<Journal, String> {
    if !plugin_source.is_file() {
        return Err(
            "not-found: UE5 SBS proxy DLL is not installed; run tools/build-win.sh --ue5-sbs --install"
                .into(),
        );
    }

    let target_dir = game_dir.join(&settings.exe_dir);
    let marker = target_dir.join(MARKER_FILENAME);
    if marker.exists() {
        return Ok(Journal::new(key));
    }

    let dll_dest = target_dir.join(PLUGIN_FILENAME);
    let ini_dest = target_dir.join(CONFIG_FILENAME);
    for target in [&dll_dest, &ini_dest] {
        let backup = backup_path(target);
        if backup.exists() {
            return Err(format!(
                "refused: UE5 SBS backup already exists without {MARKER_FILENAME}: {}",
                backup.display()
            ));
        }
    }

    let ini_bytes = settings.to_ini_text().into_bytes();
    let mut journal = Journal::new(key);
    let result = (|| {
        journal
            .create_dir_all(&target_dir)
            .map_err(|e| io_error("create directory", &target_dir, e))?;
        journal
            .copy_file(plugin_source, &dll_dest, &backup_path(&dll_dest))
            .map_err(|e| io_error("install", &dll_dest, e))?;
        journal
            .write_file(&ini_dest, &ini_bytes, &backup_path(&ini_dest))
            .map_err(|e| io_error("write", &ini_dest, e))?;
        crate::fsx::write_atomic(&marker, b"flat3d-ue5-sbs\n")
            .map_err(|e| io_error("write", &marker, e))?;
        journal.record_created_file(marker.clone());
        Ok::<(), String>(())
    })();

    if let Err(error) = result {
        undo::rollback(&journal);
        return Err(error);
    }
    Ok(journal)
}

fn parse_yes_no(key: &str, value: &str) -> Result<bool, String> {
    match value {
        "yes" => Ok(true),
        "no" => Ok(false),
        _ => Err(format!(
            "bad value for `{key}`: `{value}` (expected `yes` or `no`)"
        )),
    }
}

fn is_safe_relative_subdir(value: &str) -> bool {
    if value.is_empty()
        || value.starts_with('/')
        || value.ends_with('/')
        || value.contains('\\')
        || value.contains(':')
    {
        return false;
    }
    let path = Path::new(value);
    !path.is_absolute()
        && value
            .split('/')
            .all(|seg| !seg.is_empty() && seg != "." && seg != "..")
        && path
            .components()
            .all(|component| matches!(component, Component::Normal(_)))
}

fn format_decimal(value: f32) -> String {
    if value.fract() == 0.0 {
        format!("{value:.1}")
    } else {
        value.to_string()
    }
}

fn backup_path(path: &Path) -> PathBuf {
    PathBuf::from(format!("{}{BACKUP_SUFFIX}", path.to_string_lossy()))
}

fn io_error(action: &str, path: &Path, error: std::io::Error) -> String {
    format!("io: cannot {action} {}: {error}", path.display())
}
