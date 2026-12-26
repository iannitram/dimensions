//! Ruling-79 / SPEC M41 live stereo control file reader (`FLAT3D_LIVE_CONTROL` /
//! `FLAT3D_LIVE_DEPTH`) for the Alan Wake 2 Northlight proxy.
//!
//! Reads the `flat3d-live 1` key-value record written by `flat3d-inject` / Decky QAM / Desktop
//! Mode app:
//!
//! ```text
//! flat3d-live 1
//! depth = 50
//! stereo-3d = 1
//! sbs = 1
//! seq = 1
//! ```
//!
//! Alan Wake 2's recipe (`recipes/epic-alan-wake-2.recipe`) defines `depth-min: 0`,
//! `depth-max: 100`, `depth-default: 50` against `DEFAULT_IPD_MM = 64.0`. Scaling by
//! `depth / 50.0` maps:
//! - `depth = 0`   -> `0.0 mm` (single-pass 16:9 centre-view mirror in both eyes, ~2x FPS)
//! - `depth = 50`  -> `64.0 mm` (default IPD)
//! - `depth = 100` -> `128.0 mm` (2x depth)

use std::path::PathBuf;
use std::time::{Duration, Instant};

use crate::config::{DEFAULT_IPD_MM, MAX_IPD_MM};

/// Expected first-line format header written by `crates/engine/src/live_control.rs`.
pub const HEADER: &str = "flat3d-live 1";

/// Environment variable naming the live control file (`Z:\...` under Wine/Proton).
pub const CONTROL_ENV: &str = "FLAT3D_LIVE_CONTROL";

/// Environment variable supplying the initial depth slider value at process launch.
pub const DEPTH_ENV: &str = "FLAT3D_LIVE_DEPTH";

/// Default recipe depth slider position (`recipes/epic-alan-wake-2.recipe`: `depth-default: 50`).
pub const DEFAULT_DEPTH: u32 = 50;

/// Maximum recipe depth slider position (`recipes/epic-alan-wake-2.recipe`: `depth-max: 100`).
pub const MAX_DEPTH: u32 = 100;

/// Minimum interval between disk reads of `FLAT3D_LIVE_CONTROL` inside `Present` (`750 ms`).
pub const POLL_INTERVAL: Duration = Duration::from_millis(750);

/// Parsed live stereo control record (`SPEC M41`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LiveControl {
    /// Depth slider value in `[0, MAX_DEPTH]` (`50` = default `1.0x` IPD).
    pub depth: u32,
    /// Master 3D stereo enable (`false` renders single-pass 16:9 centre view in both eyes).
    pub stereo_3d: bool,
    /// Full-SBS output enable (`false` logs a one-time M40 restart note and renders flat centre view).
    pub sbs: bool,
    /// Monotonic update sequence number written by the UI/CLI.
    pub seq: u64,
}

impl Default for LiveControl {
    fn default() -> Self {
        Self {
            depth: DEFAULT_DEPTH,
            stereo_3d: true,
            sbs: true,
            seq: 0,
        }
    }
}

impl LiveControl {
    /// Creates an initial record seeded from an optional `FLAT3D_LIVE_DEPTH` string.
    #[must_use]
    pub fn from_initial_depth(raw_depth: Option<&str>) -> Self {
        let depth = raw_depth
            .and_then(|s| s.trim().parse::<u32>().ok())
            .map_or(DEFAULT_DEPTH, |d| d.min(MAX_DEPTH));
        Self {
            depth,
            stereo_3d: true,
            sbs: true,
            seq: 0,
        }
    }

    /// Parses a `flat3d-live 1` text payload, returning `None` if the header is absent or
    /// mismatched (leaving the previous state untouched on partial/corrupt reads).
    #[must_use]
    pub fn parse(text: &str, fallback_depth: u32) -> Option<Self> {
        let mut lines = text.lines();
        let header = lines.next()?.trim();
        if header != HEADER {
            return None;
        }
        let mut rec = Self {
            depth: fallback_depth.min(MAX_DEPTH),
            ..Self::default()
        };
        for raw_line in lines {
            let line = raw_line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let Some((raw_key, raw_val)) = line.split_once('=') else {
                continue;
            };
            let key = raw_key.trim();
            let val = raw_val.trim();
            match key {
                "depth" => {
                    if let Ok(d) = val.parse::<u32>() {
                        rec.depth = d.min(MAX_DEPTH);
                    }
                }
                "stereo-3d" => {
                    if let Some(b) = parse_flag(val) {
                        rec.stereo_3d = b;
                    }
                }
                "sbs" => {
                    if let Some(b) = parse_flag(val) {
                        rec.sbs = b;
                    }
                }
                "seq" => {
                    if let Ok(s) = val.parse::<u64>() {
                        rec.seq = s;
                    }
                }
                _ => {}
            }
        }
        Some(rec)
    }

    /// Returns the effective depth (`0` whenever `stereo_3d` or `sbs` is off).
    #[must_use]
    pub const fn effective_depth(self) -> u32 {
        if self.stereo_3d && self.sbs {
            self.depth
        } else {
            0
        }
    }

    /// Computes effective interpupillary distance in millimeters (`0.0` for flat centre view,
    /// `base_ipd_mm` at `depth = 50`, clamped to `[0.0, MAX_IPD_MM]`).
    #[must_use]
    pub fn effective_ipd_mm(self, base_ipd_mm: f64) -> f64 {
        let eff = self.effective_depth();
        if eff == 0 {
            return 0.0;
        }
        let base = if base_ipd_mm.is_finite() && base_ipd_mm > 0.0 {
            base_ipd_mm
        } else {
            DEFAULT_IPD_MM
        };
        (base * (f64::from(eff) / f64::from(DEFAULT_DEPTH))).clamp(0.0, MAX_IPD_MM)
    }
}

fn parse_flag(raw: &str) -> Option<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

/// Throttled reader for `FLAT3D_LIVE_CONTROL` polled from `detour_device_present`.
pub struct LiveControlPoller {
    path: Option<PathBuf>,
    current: LiveControl,
    last_poll: Option<Instant>,
}

impl LiveControlPoller {
    /// Initializes the poller from process environment (`FLAT3D_LIVE_CONTROL`, `FLAT3D_LIVE_DEPTH`)
    /// and performs one immediate read if the control file already exists on disk.
    #[must_use]
    pub fn from_env() -> Self {
        let path = std::env::var_os(CONTROL_ENV)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from);
        let init_depth = std::env::var(DEPTH_ENV).ok();
        let mut current = LiveControl::from_initial_depth(init_depth.as_deref());
        if let Some(ref p) = path {
            if let Ok(text) = std::fs::read_to_string(p) {
                if let Some(parsed) = LiveControl::parse(&text, current.depth) {
                    current = parsed;
                }
            }
        }
        Self {
            path,
            current,
            last_poll: None,
        }
    }

    /// Returns the most recently observed [`LiveControl`] state.
    #[must_use]
    pub const fn current(&self) -> LiveControl {
        self.current
    }

    /// Returns the configured live-control file path, if `FLAT3D_LIVE_CONTROL` was set.
    #[must_use]
    pub fn path(&self) -> Option<&PathBuf> {
        self.path.as_ref()
    }

    /// Polls the control file at most once per [`POLL_INTERVAL`], returning `Some(new_state)`
    /// strictly when `depth`, `stereo_3d`, `sbs`, or `seq` changed.
    pub fn poll_if_due(&mut self) -> Option<LiveControl> {
        let path = self.path.as_ref()?;
        let now = Instant::now();
        if let Some(prev) = self.last_poll {
            if now.duration_since(prev) < POLL_INTERVAL {
                return None;
            }
        }
        self.last_poll = Some(now);
        let text = std::fs::read_to_string(path).ok()?;
        let parsed = LiveControl::parse(&text, self.current.depth)?;
        if parsed != self.current {
            self.current = parsed;
            Some(parsed)
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_live_control_record_and_scales_ipd_from_default_50() {
        let text = "\
flat3d-live 1
depth = 50
stereo-3d = 1
sbs = 1
seq = 7
";
        let rec = LiveControl::parse(text, DEFAULT_DEPTH).unwrap();
        assert_eq!(rec.depth, 50);
        assert!(rec.stereo_3d);
        assert!(rec.sbs);
        assert_eq!(rec.seq, 7);
        assert_eq!(rec.effective_depth(), 50);
        assert!((rec.effective_ipd_mm(64.0) - 64.0).abs() < 1e-9);

        let full =
            LiveControl::parse("flat3d-live 1\ndepth = 100\nstereo-3d = 1\nsbs = 1\n", 50).unwrap();
        assert!((full.effective_ipd_mm(64.0) - 128.0).abs() < 1e-9);

        let flat =
            LiveControl::parse("flat3d-live 1\ndepth = 0\nstereo-3d = 1\nsbs = 1\n", 50).unwrap();
        assert_eq!(flat.effective_depth(), 0);
        assert_eq!(flat.effective_ipd_mm(64.0), 0.0);

        let off =
            LiveControl::parse("flat3d-live 1\ndepth = 75\nstereo-3d = 0\nsbs = 1\n", 50).unwrap();
        assert_eq!(off.effective_depth(), 0);
        assert_eq!(off.effective_ipd_mm(64.0), 0.0);

        let no_sbs =
            LiveControl::parse("flat3d-live 1\ndepth = 75\nstereo-3d = 1\nsbs = 0\n", 50).unwrap();
        assert_eq!(no_sbs.effective_depth(), 0);
        assert!(!no_sbs.sbs);
    }

    #[test]
    fn rejects_wrong_header_and_clamps_depth() {
        assert_eq!(LiveControl::parse("wrong header\ndepth = 50\n", 50), None);
        let rec = LiveControl::parse("flat3d-live 1\ndepth = 250\n", 50).unwrap();
        assert_eq!(rec.depth, MAX_DEPTH);
    }
}
