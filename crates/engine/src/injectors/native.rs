//! Built-in stereo route for standalone native Linux titles (`route: native`, `#481`, ruling 79).
//!
//! Native ports such as `ACNH-Universal` render two-view Full-SBS (`3840x1080`) directly without
//! Wine/Proton proxy DLLs or external pin downloads. Staging performs zero file mutations and
//! returns the launch environment needed to enable native Full-SBS (`NX_STEREO=sbs`).

use crate::injectors::{ApplyContext, RouteEnv, RouteHandler};
use crate::recipes::RouteSettings;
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
        let env = RouteEnv {
            env: vec![("NX_STEREO".to_string(), "sbs".to_string())],
            unset: Vec::new(),
            args: Vec::new(),
        };
        Ok((journal, env))
    }
}
