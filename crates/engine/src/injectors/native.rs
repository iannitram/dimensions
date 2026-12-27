//! Built-in stereo route for standalone native Linux titles (`route: native`, `#481`, ruling 79).
//!
//! Native ports such as `ACNH-Universal` and `Wipeout-Universal` render true two-view Full-SBS
//! (`3840x1080`) directly without Wine/Proton proxy DLLs or external pin downloads. Staging
//! performs zero file mutations and returns the per-port launch environment needed to enable
//! native Full-SBS.

use crate::injectors::{ApplyContext, RouteEnv, RouteHandler};
use crate::recipes::{RouteSettings, StoreKey};
use crate::undo::Journal;

/// Singleton [`RouteHandler`] for native Linux titles with built-in Full-SBS stereo.
pub struct NativeRoute;

/// Registered instance in [`crate::injectors::ROUTES`].
pub const ROUTE: NativeRoute = NativeRoute;

impl RouteHandler for NativeRoute {
    fn id(&self) -> &'static str {
        "native"
    }

    fn allowed_keys(&self) -> &'static [&'static str] {
        &[]
    }

    fn check_settings(&self, _settings: &RouteSettings) -> Result<(), String> {
        Ok(())
    }

    fn pins_to_fetch(&self, _settings: &RouteSettings) -> Vec<String> {
        Vec::new()
    }

    fn apply(&self, ctx: &ApplyContext<'_>) -> Result<(Journal, RouteEnv), String> {
        let journal = Journal::new(ctx.game.key.clone());
        let env = match &ctx.game.key {
            StoreKey::Native(slug) if slug == "acnh-universal" => RouteEnv {
                env: vec![("NX_STEREO".to_string(), "sbs".to_string())],
                unset: Vec::new(),
                args: Vec::new(),
            },
            StoreKey::Native(slug) if slug == "wipeout-universal" => RouteEnv {
                env: vec![
                    ("GOW3_STEREO".to_string(), "1".to_string()),
                    ("GOW3_STEREO_OUTPUT".to_string(), "full_sbs".to_string()),
                    ("GOW3_STEREO_MODE".to_string(), "psvr".to_string()),
                ],
                unset: Vec::new(),
                args: Vec::new(),
            },
            StoreKey::Native(slug) if slug == "totk-universal" => RouteEnv {
                env: vec![
                    ("FLAT3D_STEREO".to_string(), "1".to_string()),
                    ("TOTK_STEREO".to_string(), "1".to_string()),
                    ("TOTK_OUTPUT_RES".to_string(), "1920x1080".to_string()),
                    ("TOTK_WINDOW_SIZE".to_string(), "3840x1080".to_string()),
                    ("TOTK_FULLSCREEN".to_string(), "1".to_string()),
                ],
                unset: Vec::new(),
                args: Vec::new(),
            },
            other => {
                return Err(format!("native route: unsupported store key {other}"));
            }
        };
        Ok((journal, env))
    }
}
