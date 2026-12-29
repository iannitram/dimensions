//! Pure state-machine core for the Desktop Mode `flat3d-app` GUI (`iced` 0.14).
//!
//! # Architectural Role & Elm-Style Purity
//!
//! `flat3d-app` is the SteamOS Desktop Mode (KDE Plasma) companion face for Flat to 3D (`SPEC.md`
//! M24, M40, M41). Every domain rule and user-facing sentence lives inside `crates/engine`
//! (`flat3d_inject`). This crate owns only pure UI state transitions and `iced` widget layout:
//!
//! - **Persistent Glasses Header & Tray Status**: Live glasses state (`Not connected`,
//!   `Connected (normal mode)`, `Connected (3D mode)`), optional M40 mid-game restart reminder,
//!   and an in-app tray status badge (no background daemon).
//! - **[`Tab::Setup`]**: Guided Quick Start onboarding checklist plus in-process `doctor` probes.
//! - **[`Tab::Glasses`]**: Connected display profile diagnostics, interactive SBS stereo
//!   calibration preview, and Xreal One Pro host controls (`#512`).
//! - **[`Tab::Games`]**: SteamOS-styled game cards with store badges, status pills, per-game 3D
//!   switches, M41 live depth/3D/SBS controls, stereo presets, and `Undo`.
//! - **[`Tab::Logs`]**: Live-polled `run.log` viewer with search, errors-only filter, clipboard
//!   copy, and diagnostics bundle export.
//! - **Ergonomics**: Keyboard + Linux gamepad navigation ([`gamepad`]) and an SBS-friendly 2D
//!   view mode (`sbs_view`) that mirrors the UI into left/right halves when wearing the glasses in
//!   3D mode.

pub mod engine;
pub mod gamepad;
pub mod games_page;
pub mod glasses_page;
pub mod logs_page;
pub mod setup_page;
pub mod theme;
pub mod view_games;
pub mod view_glasses_page;
pub mod view_logs;
pub mod view_setup;
pub mod view_xray;
pub mod xray_page;

use flat3d_inject::api::GlassesState;
use flat3d_inject::face::desktop::{self, DesktopNotification, TrayStatus};
use flat3d_inject::face::xray;
use flat3d_inject::glasses::GlassesReport;
use flat3d_inject::presets::{PresetStore, StereoPreset};
use flat3d_inject::xreal_host::{probe_host_state, XrealHostCommand};
use flat3d_inject::xreal_routing::{
    RelaunchTarget, TransitionOutcome, XrealAutoPrefs, POST_LAUNCH_ROUTE_WATCH_SECS,
    UNPLUG_DEBOUNCE_TICKS,
};
use iced::widget::{button, column, container, row, scrollable, text, toggler, Space};
use iced::{Alignment, Element, Length};

const SIDEBAR_WIDTH: f32 = 228.0;

/// Top-level navigation tab in the Desktop Mode window.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Tab {
    /// Guided onboarding and in-process `doctor` diagnostic runner.
    #[default]
    Setup,
    /// Connected display profile, SBS stereo calibration, and Xreal One Pro host controls.
    Glasses,
    /// Installed game catalog, status filter, per-game 3D switches, M41 controls, and presets.
    Games,
    /// Live-polled `run.log` viewer with search, error filter, copy, and diagnostics export.
    Logs,
}

impl Tab {
    /// Ordered navigation bar entries rendered in the left sidebar.
    pub const ALL: [Tab; 4] = [Tab::Setup, Tab::Glasses, Tab::Games, Tab::Logs];

    /// Engine-supplied button label for the navigation sidebar.
    pub fn title(self) -> &'static str {
        match self {
            Tab::Setup => desktop::TAB_SETUP,
            Tab::Glasses => desktop::TAB_GLASSES,
            Tab::Games => desktop::TAB_GAMES,
            Tab::Logs => desktop::TAB_LOGS,
        }
    }

    fn index(self) -> usize {
        Self::ALL.iter().position(|t| *t == self).unwrap_or(0)
    }

    fn prev(self) -> Self {
        let idx = self.index();
        Self::ALL[(idx + Self::ALL.len() - 1) % Self::ALL.len()]
    }

    fn next(self) -> Self {
        let idx = self.index();
        Self::ALL[(idx + 1) % Self::ALL.len()]
    }
}

/// Complete, cloneable root model of the Desktop Mode application.
#[derive(Debug, Clone)]
pub struct App {
    /// Currently visible top-level tab.
    pub active: Tab,
    /// Most recent Unix epoch timestamp (seconds) received from the 1 Hz subscription tick.
    pub now: u64,
    /// Monotonic count of 1 Hz [`Message::Tick`] events processed since launch.
    pub ticks: u64,
    /// Latest detected stereoscopic glasses connection/mode state.
    pub glasses: Option<GlassesState>,
    /// Active DRM connector name reported by the last glasses scan (e.g. `card0-DP-1`).
    pub glasses_connector: Option<String>,
    /// Detailed connector/mode description or probe error.
    pub glasses_detail: String,
    /// `true` when `<state_dir>/runs/` or `/proc` records at least one live game process.
    pub game_running: bool,
    /// Active mid-game transition or mode-change notice banner.
    pub glasses_notice: Option<String>,
    /// Optional verified process identity eligible for a 1-click Relaunch in 3D from the banner.
    pub relaunch_target: Option<RelaunchTarget>,
    /// Consecutive `NotConnected` 1 Hz polls observed after `Normal` or `ThreeD` (`< 3` debounces Xreal mode-switch drop).
    pub pending_unplug_ticks: u8,
    /// Count of asynchronous `HandleGlassesTransition` / `RouteActiveWindow` workers currently running.
    pub routing_in_flight: usize,
    /// Deferred `(previous_glasses, was_running)` notification awaiting `TransitionDone` so only one accurate alert fires.
    pub pending_transition_notify: Option<(Option<GlassesState>, bool)>,
    /// Store key most recently launched from the app (`Launch` or `Relaunch in 3D`).
    pub last_launch_store_key: Option<String>,
    /// Unix timestamp until which 1 Hz ticks ensure a newly launched game window lands on Xreal.
    pub route_watch_until: u64,
    /// When `true`, renders the UI mirrored side-by-side for reading in 3840x1080 3D mode.
    pub sbs_view: bool,
    /// When `true`, emits best-effort desktop alerts on glasses state transitions.
    pub notifications_enabled: bool,
    /// Keyboard and gamepad navigation focus state.
    pub focus: gamepad::FocusState,
    /// Sub-state for [`Tab::Glasses`].
    pub glasses_page: glasses_page::GlassesPageState,
    /// Sub-state for the Stereo Comfort X-Ray card on [`Tab::Glasses`].
    pub xray: xray_page::XrayState,
    /// Sub-state for [`Tab::Games`].
    pub games: games_page::GamesState,
    /// Sub-state for [`Tab::Setup`].
    pub setup: setup_page::SetupState,
    /// Sub-state for [`Tab::Logs`].
    pub logs: logs_page::LogsState,
}

impl Default for App {
    fn default() -> Self {
        Self {
            active: Tab::default(),
            now: 0,
            ticks: 0,
            glasses: None,
            glasses_connector: None,
            glasses_detail: String::new(),
            game_running: false,
            glasses_notice: None,
            relaunch_target: None,
            pending_unplug_ticks: 0,
            routing_in_flight: 0,
            pending_transition_notify: None,
            last_launch_store_key: None,
            route_watch_until: 0,
            sbs_view: false,
            notifications_enabled: true,
            focus: gamepad::FocusState::default(),
            glasses_page: glasses_page::GlassesPageState::default(),
            xray: xray_page::XrayState::default(),
            games: games_page::GamesState::default(),
            setup: setup_page::SetupState::default(),
            logs: logs_page::LogsState::default(),
        }
    }
}

impl App {
    /// Formats the persistent top-of-window glasses status banner.
    pub fn glasses_banner(&self) -> String {
        desktop::format_glasses_banner(self.glasses, &self.glasses_detail)
    }

    /// Computes the engine-owned in-app tray/menu-bar status summary.
    pub fn tray_status(&self) -> TrayStatus {
        desktop::tray_status(self.glasses, self.game_running)
    }
}

/// Top-level Elm event union dispatched by widgets, timer/input subscriptions, and workers.
#[derive(Debug, Clone)]
pub enum Message {
    /// User clicked or navigated to a top-level tab.
    Select(Tab),
    /// Periodic 1 Hz heartbeat carrying the current Unix timestamp in seconds.
    Tick(u64),
    /// Completion callback from [`Effect::LoadGlasses`] carrying `(GlassesReport, game_running)`.
    GlassesLoaded(Result<(GlassesReport, bool), String>),
    /// User clicked `Dismiss` on the mid-game glasses mode-change reminder banner.
    DismissGlassesNotice,
    /// User toggled SBS-friendly 2D view mode.
    ToggleSbsView(bool),
    /// User toggled desktop transition notifications.
    ToggleNotifications(bool),
    /// Keyboard or gamepad navigation action.
    Nav(gamepad::NavAction),
    /// Event scoped to the Glasses tab ([`glasses_page::GlassesMessage`]).
    Glasses(glasses_page::GlassesMessage),
    /// Event scoped to the Stereo Comfort X-Ray card ([`xray_page::XrayMsg`]).
    Xray(xray_page::XrayMsg),
    /// Event scoped to the Games tab ([`games_page::Msg`]).
    Games(games_page::Msg),
    /// Event scoped to the Setup tab ([`setup_page::Msg`]).
    Setup(setup_page::Msg),
    /// Event scoped to the Logs tab ([`logs_page::Msg`]).
    Logs(logs_page::Msg),
    /// Completion callback from [`Effect::SetSwitch`].
    SwitchSaved(Result<(), String>),
    /// Completion callback from [`Effect::SetLiveControl`].
    LiveControlSaved(Result<(), String>),
    /// Completion callback from [`Effect::SavePresets`].
    PresetsSaved(Result<(), String>),
    /// Completion callback from loading persisted Xreal host preferences.
    HostPrefsLoaded(Result<flat3d_inject::xreal_host::XrealHostPrefs, String>),
    /// Completion callback from loading persisted Xreal display/auto-launch preferences.
    AutoPrefsLoaded(Result<XrealAutoPrefs, String>),
    /// Completion callback from saving Xreal display/auto-launch preferences.
    AutoPrefsSaved(Result<(), String>),
    /// Completion callback from handling a live Xreal connector/mode transition.
    TransitionDone(Result<TransitionOutcome, String>),
    /// Completion callback from launching or relaunching a game via the app.
    GameLaunched {
        /// Whether the launch targeted Full-SBS 3D (`true`) or flat (`false`).
        three_d: bool,
        /// Whether a flat launch pre-armed a 2D standby stereo hook (`true`) vs plain flat (`false`).
        standby: bool,
        /// Game title on success or formatted error string.
        result: Result<String, String>,
    },
    /// User clicked the 1-click `Relaunch in 3D` button in the notice banner.
    RelaunchIn3dPressed,
    /// Completion callback from [`Effect::RouteActiveWindow`].
    RouteWindowDone,
    /// Completion callback from [`Effect::SyncActive3d`] carrying any live hooked 3D store key.
    Active3dSynced(Option<String>),
    /// Completion callback from best-effort desktop notifications or host commands.
    Noop,
}

/// Declarative side-effect description returned by [`update`] and executed by `main.rs` via
/// [`crate::engine`].
#[derive(Debug, Clone, PartialEq)]
pub enum Effect {
    /// Probe live DRM glasses state and active run-record liveness via `flat3d_inject`.
    LoadGlasses,
    /// Fetch sorted, filtered [`flat3d_inject::face::rows::GameRow`] entries for `filter`.
    LoadRows {
        /// Status filter key.
        filter: String,
    },
    /// Load persisted per-game stereo presets from `~/.config/flat3d/presets.json`.
    LoadPresets,
    /// Persist per-game stereo presets atomically.
    SavePresets(PresetStore),
    /// Persist a per-game 3D switch change in `~/.config/flat3d/settings`.
    SetSwitch {
        /// Target Steam application ID.
        appid: u32,
        /// Desired switch value.
        on: bool,
    },
    /// Write a per-game live 3D control change (`SPEC.md` M41, ruling 79).
    SetLiveControl {
        /// Target Steam application ID (`0` for native/non-Steam titles).
        appid: u32,
        /// Canonical store key (`steam:<appid>`, `native:<slug>`, `epic:<name>`).
        store_key: String,
        /// New depth slider value.
        depth: Option<u32>,
        /// New in-game 3D switch state.
        stereo_3d: Option<bool>,
        /// New SBS switch state.
        sbs: Option<bool>,
    },
    /// Reverse all journaled route changes for a Steam application ID.
    Undo(u32),
    /// Run an in-process Setup diagnostic suite (`doctor`).
    RunSetup(setup_page::SetupKind),
    /// Load persisted Xreal One Pro host preferences (`keep_awake`, `brightness`).
    LoadHostPrefs,
    /// Apply and persist an Xreal One Pro host-control command (`#512`).
    ApplyHostCommand(XrealHostCommand),
    /// Read recent log lines from `~/.local/state/flat3d/run.log` and active run records.
    LoadLogs,
    /// Write `String` to the desktop system clipboard on the UI thread.
    Copy(String),
    /// Atomically export a diagnostics bundle to `<state_dir>/flat3d-diagnostics.txt`.
    ExportDiagnostics(String),
    /// Send a best-effort desktop notification via `flat3d_inject`.
    Notify(DesktopNotification),
    /// Analyze the latest Steam Full-SBS screenshot for stereo comfort and safe max depth.
    AnalyzeScreenshot {
        /// Optional Steam application ID to scope screenshot discovery.
        appid: Option<u32>,
        /// Far-plane divergence comfort ceiling in degrees.
        ceiling_deg: f32,
        /// Optional `(current, min, max)` M41 depth tuple for Auto-Depth recommendation.
        current_depth: Option<(u32, u32, u32)>,
    },
    /// Probe connected Xreal One Pro glasses for installed firmware and check the latest online.
    CheckFirmware,
    /// Open an external `https://` URL in the user's default browser.
    OpenUrl(String),
    /// Load persisted Xreal display auto-routing & Full-SBS auto-launch preferences.
    LoadAutoPrefs,
    /// Probe whether a hooked 3D game is already running on Full-SBS glasses at app startup.
    SyncActive3d,
    /// Persist Xreal display auto-routing & Full-SBS auto-launch preferences.
    SaveAutoPrefs(XrealAutoPrefs),
    /// Execute Ruling 80 window routing / live hot-switch / armed auto-launch on a glasses change.
    HandleGlassesTransition {
        /// Newly detected glasses state.
        next: GlassesState,
        /// DRM connector name when connected.
        connector: Option<String>,
        /// Current Unix epoch timestamp in seconds.
        now: u64,
    },
    /// Best-effort placement of the active game window onto the connected Xreal output.
    RouteActiveWindow {
        /// Active glasses state.
        glasses: GlassesState,
        /// DRM connector name when connected.
        connector: Option<String>,
    },
    /// Launch `store_key` from the app (`force_3d` when glasses are in 3D mode and switch is on).
    LaunchGame {
        /// Canonical store key (`steam:<id>`, `native:<slug>`, `epic:<name>`).
        store_key: String,
        /// Whether to force Full-SBS 3D mode on this launch.
        force_3d: bool,
        /// Current Unix epoch timestamp in seconds.
        now: u64,
    },
    /// Gracefully stop verified `target` and relaunch it in Full-SBS 3D.
    RelaunchIn3d {
        /// Verified running process identity (`store_key`, `pid`, `start_ticks`).
        target: RelaunchTarget,
        /// Current Unix epoch timestamp in seconds.
        now: u64,
    },
}

fn select_tab_effects(app: &mut App, tab: Tab) -> Vec<Effect> {
    app.active = tab;
    app.focus.reset();
    match tab {
        Tab::Games => vec![
            Effect::LoadGlasses,
            Effect::LoadRows {
                filter: app.games.filter.clone(),
            },
            Effect::LoadPresets,
        ],
        Tab::Logs => vec![Effect::LoadGlasses, Effect::LoadLogs],
        Tab::Glasses => {
            app.glasses_page.firmware_loading = true;
            vec![Effect::LoadGlasses, Effect::CheckFirmware]
        }
        Tab::Setup => vec![Effect::LoadGlasses],
    }
}

/// Pure root reducer: applies one [`Message`] to [`App`] and returns any follow-up [`Effect`]s.
pub fn update(app: &mut App, message: Message) -> Vec<Effect> {
    use Effect as E;
    match message {
        Message::Select(tab) => select_tab_effects(app, tab),
        Message::Tick(now) => {
            app.now = now;
            app.ticks += 1;
            let mut effects = vec![E::LoadGlasses];
            if app.active == Tab::Logs && !app.logs.loading {
                app.logs.loading = true;
                effects.push(E::LoadLogs);
            }
            if app.routing_in_flight == 0
                && app.pending_unplug_ticks == 0
                && now > 0
                && now <= app.route_watch_until
                && app.glasses_page.auto_prefs.auto_route_display
            {
                if let Some(state) = app.glasses.filter(|s| *s != GlassesState::NotConnected) {
                    app.routing_in_flight = app.routing_in_flight.saturating_add(1);
                    effects.push(E::RouteActiveWindow {
                        glasses: state,
                        connector: app.glasses_connector.clone(),
                    });
                }
            }
            effects
        }
        Message::GlassesLoaded(Ok((report, running))) => {
            let previous = app.glasses;
            let was_running = app.game_running;
            app.game_running = running;

            let holding_unplug =
                matches!(previous, Some(GlassesState::Normal | GlassesState::ThreeD))
                    && report.state == GlassesState::NotConnected
                    && app.pending_unplug_ticks.saturating_add(1) < UNPLUG_DEBOUNCE_TICKS;
            if holding_unplug {
                app.pending_unplug_ticks = app.pending_unplug_ticks.saturating_add(1);
                if !running && app.route_watch_until <= app.now {
                    app.glasses_notice = None;
                    app.relaunch_target = None;
                    app.games.active_3d_store_key = None;
                }
                return vec![];
            }
            app.pending_unplug_ticks = 0;

            let changed = previous != Some(report.state);
            let transitioned = previous.is_some_and(|prev| prev != report.state);
            app.glasses = Some(report.state);
            app.glasses_connector = report.connector.clone();
            app.glasses_detail = report.detail.clone();

            let probed_host = probe_host_state(report.state, Some(&report.detail));
            app.glasses_page.host.available = probed_host.available;
            app.glasses_page.host.display_mode = probed_host.display_mode;
            if changed || app.glasses_page.host.detail.is_empty() {
                app.glasses_page.host.detail = probed_host.detail;
            }

            if report.state != GlassesState::ThreeD {
                app.games.active_3d_store_key = None;
            }
            if !running && app.route_watch_until <= app.now {
                app.glasses_notice = None;
                app.relaunch_target = None;
                app.games.active_3d_store_key = None;
            } else if running && transitioned && report.state != GlassesState::ThreeD {
                app.relaunch_target = None;
            }

            let mut effects = Vec::new();
            if transitioned {
                app.routing_in_flight = app.routing_in_flight.saturating_add(1);
                effects.push(E::HandleGlassesTransition {
                    next: report.state,
                    connector: report.connector.clone(),
                    now: app.now,
                });
            } else if app.routing_in_flight == 0
                && previous.is_some()
                && !was_running
                && running
                && report.state != GlassesState::NotConnected
                && app.glasses_page.auto_prefs.auto_route_display
            {
                app.routing_in_flight = app.routing_in_flight.saturating_add(1);
                app.route_watch_until = app.now.saturating_add(POST_LAUNCH_ROUTE_WATCH_SECS);
                effects.push(E::RouteActiveWindow {
                    glasses: report.state,
                    connector: report.connector.clone(),
                });
            }
            if changed && app.active == Tab::Games {
                effects.push(E::LoadRows {
                    filter: app.games.filter.clone(),
                });
            }
            if transitioned {
                let defer_notify = running
                    || (report.state == GlassesState::ThreeD
                        && app.glasses_page.auto_prefs.auto_launch_on_sbs
                        && app.glasses_page.auto_prefs.armed_store_key.is_some());
                if defer_notify {
                    app.pending_transition_notify = Some((previous, running));
                } else {
                    app.pending_transition_notify = None;
                    if app.notifications_enabled {
                        if let Some(notif) =
                            desktop::transition_notification(previous, report.state, running)
                        {
                            effects.push(E::Notify(notif));
                        }
                    }
                }
            }
            effects
        }
        Message::GlassesLoaded(Err(error)) => {
            app.glasses = None;
            app.glasses_page.host.available = false;
            app.glasses_detail = desktop::format_glasses_error(&error);
            vec![]
        }
        Message::DismissGlassesNotice => {
            app.glasses_notice = None;
            app.relaunch_target = None;
            vec![]
        }
        Message::ToggleSbsView(on) => {
            app.sbs_view = on;
            vec![]
        }
        Message::ToggleNotifications(on) => {
            app.notifications_enabled = on;
            vec![]
        }
        Message::Nav(action) => match action {
            gamepad::NavAction::PrevTab => select_tab_effects(app, app.active.prev()),
            gamepad::NavAction::NextTab => select_tab_effects(app, app.active.next()),
            gamepad::NavAction::ToggleSbs => {
                app.sbs_view = !app.sbs_view;
                vec![]
            }
            gamepad::NavAction::Up => {
                if app.active == Tab::Games {
                    app.focus.move_prev(app.games.rows.len());
                }
                vec![]
            }
            gamepad::NavAction::Down => {
                if app.active == Tab::Games {
                    app.focus.move_next(app.games.rows.len());
                }
                vec![]
            }
            gamepad::NavAction::Back => {
                if app.glasses_notice.is_some() {
                    app.glasses_notice = None;
                    app.relaunch_target = None;
                } else {
                    app.focus.reset();
                }
                vec![]
            }
            gamepad::NavAction::Confirm => match app.active {
                Tab::Setup => update(
                    app,
                    Message::Setup(setup_page::Msg::RunPressed(setup_page::SetupKind::Doctor)),
                ),
                Tab::Games => {
                    app.focus.clamp(app.games.rows.len());
                    if let Some(row) = app.games.rows.get(app.focus.item_index) {
                        let appid = row.appid;
                        let on = !row.switch_on;
                        update(app, Message::Games(games_page::Msg::Switch { appid, on }))
                    } else {
                        vec![]
                    }
                }
                Tab::Logs => update(app, Message::Logs(logs_page::Msg::Refresh)),
                Tab::Glasses => vec![E::LoadGlasses],
            },
            gamepad::NavAction::Left => match app.active {
                Tab::Games => {
                    app.focus.clamp(app.games.rows.len());
                    if let Some(row) = app.games.rows.get(app.focus.item_index) {
                        if desktop::shows_live_controls(row) {
                            let appid = row.appid;
                            let depth = row.depth.saturating_sub(5).max(row.depth_min);
                            return update(
                                app,
                                Message::Games(games_page::Msg::Depth { appid, depth }),
                            );
                        }
                    }
                    vec![]
                }
                Tab::Glasses => update(
                    app,
                    Message::Glasses(glasses_page::GlassesMessage::SetTestDepth(
                        app.glasses_page.test_depth - 0.05_f32,
                    )),
                ),
                _ => vec![],
            },
            gamepad::NavAction::Right => match app.active {
                Tab::Games => {
                    app.focus.clamp(app.games.rows.len());
                    if let Some(row) = app.games.rows.get(app.focus.item_index) {
                        if desktop::shows_live_controls(row) {
                            let appid = row.appid;
                            let depth = row.depth.saturating_add(5).min(row.depth_max);
                            return update(
                                app,
                                Message::Games(games_page::Msg::Depth { appid, depth }),
                            );
                        }
                    }
                    vec![]
                }
                Tab::Glasses => update(
                    app,
                    Message::Glasses(glasses_page::GlassesMessage::SetTestDepth(
                        app.glasses_page.test_depth + 0.05_f32,
                    )),
                ),
                _ => vec![],
            },
        },
        Message::Glasses(message) => glasses_page::update(&mut app.glasses_page, message)
            .into_iter()
            .map(|e| match e {
                glasses_page::GlassesEffect::ApplyHostCommand(cmd) => E::ApplyHostCommand(cmd),
                glasses_page::GlassesEffect::CheckFirmware => E::CheckFirmware,
                glasses_page::GlassesEffect::OpenUrl(url) => E::OpenUrl(url),
                glasses_page::GlassesEffect::SaveAutoPrefs(prefs) => E::SaveAutoPrefs(prefs),
            })
            .collect(),
        Message::Xray(message) => match xray_page::update(&mut app.xray, message) {
            Some(xray_page::XrayAction::AnalyzeLatest { appid, ceiling_deg }) => {
                let current_depth = appid.and_then(|id| {
                    app.games
                        .rows
                        .iter()
                        .find(|r| r.appid == id)
                        .map(|r| (r.depth, r.depth_min, r.depth_max))
                });
                vec![E::AnalyzeScreenshot {
                    appid,
                    ceiling_deg,
                    current_depth,
                }]
            }
            Some(xray_page::XrayAction::ApplyDepth { appid, depth }) => {
                let mut store_key = desktop::steam_preset_key(appid);
                if let Some(row) = app.games.rows.iter_mut().find(|r| r.appid == appid) {
                    row.depth = depth;
                    store_key = games_page::GamesState::row_store_key(row);
                }
                vec![E::SetLiveControl {
                    appid,
                    store_key,
                    depth: Some(depth),
                    stereo_3d: None,
                    sbs: None,
                }]
            }
            Some(xray_page::XrayAction::SaveSafePreset { appid, depth }) => {
                let (ratio, stereo_3d, sbs) = if let Some(row) =
                    app.games.rows.iter().find(|r| r.appid == appid)
                {
                    let span = row.depth_max.saturating_sub(row.depth_min);
                    let r = if span == 0 {
                        0.0
                    } else {
                        (depth.saturating_sub(row.depth_min) as f32 / span as f32).clamp(0.0, 1.0)
                    };
                    (r, row.stereo_3d, row.sbs)
                } else {
                    ((depth as f32 / 100.0).clamp(0.0, 1.0), true, true)
                };
                let preset = StereoPreset {
                    name: xray::PRESET_NAME_AUTO.into(),
                    depth: ratio,
                    stereo_3d,
                    sbs,
                };
                let key = desktop::steam_preset_key(appid);
                app.games.presets.upsert(&key, preset);
                vec![E::SavePresets(app.games.presets.clone())]
            }
            None => vec![],
        },
        Message::Games(message) => {
            let needs_clamp = matches!(
                message,
                games_page::Msg::Rows(Ok(_)) | games_page::Msg::Filter(_)
            );
            let out = match games_page::update(&mut app.games, message) {
                Some(games_page::Action::LoadRows { filter }) => vec![E::LoadRows { filter }],
                Some(games_page::Action::SetSwitch { appid, on }) => {
                    vec![E::SetSwitch { appid, on }]
                }
                Some(games_page::Action::SetLiveControl {
                    appid,
                    depth,
                    stereo_3d,
                    sbs,
                }) => {
                    let store_key = app
                        .games
                        .rows
                        .iter()
                        .find(|r| r.appid == appid)
                        .map(games_page::GamesState::row_store_key)
                        .unwrap_or_else(|| desktop::steam_preset_key(appid));
                    vec![E::SetLiveControl {
                        appid,
                        store_key,
                        depth,
                        stereo_3d,
                        sbs,
                    }]
                }
                Some(games_page::Action::Undo(id)) => vec![E::Undo(id)],
                Some(games_page::Action::SavePresets(store)) => vec![E::SavePresets(store)],
                Some(games_page::Action::AnalyzeGame(appid)) => {
                    let mut effects = select_tab_effects(app, Tab::Glasses);
                    effects.extend(update(
                        app,
                        Message::Xray(xray_page::XrayMsg::AnalyzePressed(Some(appid))),
                    ));
                    effects
                }
                Some(games_page::Action::SetArmedGame(armed)) => {
                    app.glasses_page.auto_prefs.armed_store_key = armed;
                    sync_armed_game_name(app);
                    vec![E::SaveAutoPrefs(app.glasses_page.auto_prefs.clone())]
                }
                Some(games_page::Action::LaunchGame(store_key)) => {
                    let switch_on = app
                        .games
                        .rows
                        .iter()
                        .find(|r| games_page::GamesState::row_store_key(r) == store_key)
                        .is_none_or(|r| r.switch_on);
                    let force_3d = app.glasses == Some(GlassesState::ThreeD) && switch_on;
                    app.last_launch_store_key = Some(store_key.clone());
                    app.route_watch_until = app.now.saturating_add(POST_LAUNCH_ROUTE_WATCH_SECS);
                    vec![E::LaunchGame {
                        store_key,
                        force_3d,
                        now: app.now,
                    }]
                }
                None => vec![],
            };
            if needs_clamp {
                app.focus.clamp(app.games.rows.len());
                sync_armed_game_name(app);
            }
            out
        }
        Message::Setup(message) => setup_page::update(&mut app.setup, message)
            .map(|a| match a {
                setup_page::Action::RunSetup(kind) => E::RunSetup(kind),
            })
            .into_iter()
            .collect(),
        Message::Logs(message) => logs_page::update(&mut app.logs, message)
            .map(|a| match a {
                logs_page::Action::Load => E::LoadLogs,
                logs_page::Action::Copy(text) => E::Copy(text),
                logs_page::Action::ExportBundle => {
                    let doctor_lines: Vec<String> = setup_page::steps(app.setup.report.as_ref())
                        .into_iter()
                        .map(|s| desktop::format_step_line(s.done, &s.title, &s.hint))
                        .collect();
                    let mut bundle = desktop::format_diagnostics_bundle(
                        app.glasses,
                        &app.glasses_detail,
                        &doctor_lines,
                        &app.logs.lines,
                    );
                    if let Some(report) = &app.xray.report {
                        bundle.push('\n');
                        bundle.push_str(&xray::format_diagnostics_section(report));
                    }
                    E::ExportDiagnostics(bundle)
                }
            })
            .into_iter()
            .collect(),
        Message::SwitchSaved(Ok(())) | Message::LiveControlSaved(Ok(())) => vec![E::LoadRows {
            filter: app.games.filter.clone(),
        }],
        Message::SwitchSaved(Err(error))
        | Message::LiveControlSaved(Err(error))
        | Message::PresetsSaved(Err(error)) => {
            app.games.error = Some(error);
            vec![]
        }
        Message::HostPrefsLoaded(Ok(prefs)) => {
            app.glasses_page.host.keep_awake = prefs.keep_awake;
            app.glasses_page.host.brightness = prefs.brightness;
            vec![]
        }
        Message::AutoPrefsLoaded(Ok(prefs)) => {
            app.games.armed_store_key = prefs.armed_store_key.clone();
            app.glasses_page.auto_prefs = prefs;
            sync_armed_game_name(app);
            vec![]
        }
        Message::AutoPrefsSaved(Err(error)) => {
            app.games.error = Some(error);
            vec![]
        }
        Message::TransitionDone(Ok(outcome)) => {
            app.routing_in_flight = app.routing_in_flight.saturating_sub(1);
            let deferred = app.pending_transition_notify.take();
            let mut effects = Vec::new();
            match &outcome {
                TransitionOutcome::NeedsRelaunchForFullSbs {
                    store_key: Some(key),
                    pid,
                    start_ticks,
                    ..
                } => {
                    app.games.active_3d_store_key = None;
                    app.relaunch_target = Some(RelaunchTarget {
                        store_key: key.clone(),
                        pid: *pid,
                        start_ticks: *start_ticks,
                    });
                }
                TransitionOutcome::AutoLaunchedFullSbs { store_key, .. } => {
                    app.relaunch_target = None;
                    app.games.active_3d_store_key = Some(store_key.clone());
                    app.route_watch_until = app.now.saturating_add(POST_LAUNCH_ROUTE_WATCH_SECS);
                }
                TransitionOutcome::HotSwitchedToFullSbs { store_key, .. } => {
                    app.relaunch_target = None;
                    app.games.active_3d_store_key = Some(store_key.clone());
                    app.route_watch_until = app.now.saturating_add(6);
                    if app.active == Tab::Games {
                        effects.push(E::LoadRows {
                            filter: app.games.filter.clone(),
                        });
                    }
                }
                TransitionOutcome::RoutedFlatOnXreal { .. } => {
                    app.relaunch_target = None;
                    app.games.active_3d_store_key = None;
                    app.route_watch_until = app.now.saturating_add(6);
                    if app.active == Tab::Games {
                        effects.push(E::LoadRows {
                            filter: app.games.filter.clone(),
                        });
                    }
                }
                TransitionOutcome::MovedToBuiltinFlat { .. } => {
                    app.relaunch_target = None;
                    app.games.active_3d_store_key = None;
                    if app.active == Tab::Games {
                        effects.push(E::LoadRows {
                            filter: app.games.filter.clone(),
                        });
                    }
                }
                TransitionOutcome::NeedsRelaunchForFullSbs {
                    store_key: None, ..
                } => {
                    app.relaunch_target = None;
                    app.games.active_3d_store_key = None;
                }
                TransitionOutcome::NoAction => {
                    app.relaunch_target = None;
                }
            }
            if let Some(notice) = desktop::format_transition_notice(&outcome).or_else(|| {
                let (_, was_run) = deferred?;
                if !was_run {
                    return None;
                }
                let next = app.glasses?;
                Some(desktop::mid_game_mode_change_notice(next).to_string())
            }) {
                app.glasses_notice = Some(notice);
            }
            if app.notifications_enabled {
                let notif = desktop::transition_outcome_notification(&outcome).or_else(|| {
                    let (prev, was_run) = deferred?;
                    let next = app.glasses?;
                    desktop::transition_notification(prev, next, was_run)
                });
                if let Some(n) = notif {
                    effects.push(E::Notify(n));
                }
            }
            effects
        }
        Message::TransitionDone(Err(_)) => {
            app.routing_in_flight = app.routing_in_flight.saturating_sub(1);
            if let Some((prev, was_run)) = app.pending_transition_notify.take() {
                if was_run {
                    if let Some(next) = app.glasses {
                        app.glasses_notice =
                            Some(desktop::mid_game_mode_change_notice(next).to_string());
                    }
                }
                if app.notifications_enabled {
                    if let Some(next) = app.glasses {
                        if let Some(n) = desktop::transition_notification(prev, next, was_run) {
                            return vec![E::Notify(n)];
                        }
                    }
                }
            }
            vec![]
        }
        Message::RouteWindowDone => {
            app.routing_in_flight = app.routing_in_flight.saturating_sub(1);
            vec![]
        }
        Message::Active3dSynced(active_key) => {
            if app.glasses == Some(GlassesState::ThreeD) || app.glasses.is_none() {
                app.games.active_3d_store_key = active_key;
            }
            vec![]
        }
        Message::GameLaunched {
            three_d,
            standby,
            result: Ok(game_name),
        } => {
            let msg = desktop::format_app_launch_started(&game_name, three_d, standby);
            app.games.note = Some(msg.clone());
            app.glasses_notice = Some(msg);
            app.relaunch_target = None;
            if three_d {
                app.games.active_3d_store_key = app.last_launch_store_key.clone();
            } else {
                app.games.active_3d_store_key = None;
            }
            app.route_watch_until = app.now.saturating_add(POST_LAUNCH_ROUTE_WATCH_SECS);
            vec![]
        }
        Message::GameLaunched {
            result: Err(error), ..
        } => {
            app.games.error = Some(error);
            vec![]
        }
        Message::RelaunchIn3dPressed => {
            if let Some(target) = app.relaunch_target.take() {
                app.last_launch_store_key = Some(target.store_key.clone());
                app.route_watch_until = app.now.saturating_add(POST_LAUNCH_ROUTE_WATCH_SECS);
                vec![E::RelaunchIn3d {
                    target,
                    now: app.now,
                }]
            } else {
                vec![]
            }
        }
        Message::HostPrefsLoaded(Err(_))
        | Message::AutoPrefsLoaded(Err(_))
        | Message::AutoPrefsSaved(Ok(()))
        | Message::PresetsSaved(Ok(()))
        | Message::Noop => vec![],
    }
}

fn sync_armed_game_name(app: &mut App) {
    app.glasses_page.armed_game_name = app
        .glasses_page
        .auto_prefs
        .armed_store_key
        .as_deref()
        .and_then(|wanted| {
            app.games
                .rows
                .iter()
                .find(|r| games_page::GamesState::row_store_key(r) == wanted)
                .map(|r| r.name.clone())
        });
}

/// Pure `iced` widget builder for the persistent top-of-window glasses banner and optional
/// `SPEC.md` M40 mid-game restart reminder.
pub fn view_glasses(app: &App) -> Element<'_, Message> {
    let badge_color = match app.glasses {
        Some(GlassesState::ThreeD) => theme::STATUS_READY,
        Some(GlassesState::Normal) => theme::ACCENT_BLUE,
        Some(GlassesState::NotConnected) | None => theme::TEXT_MUTED,
    };
    let tray = app.tray_status();
    let status_pill = container(text(tray.badge).size(12).color(badge_color))
        .padding([4, 10])
        .style(theme::pill_style(badge_color));

    let mut header_line = row![
        status_pill,
        text(app.glasses_banner())
            .size(14)
            .color(theme::TEXT_PRIMARY),
        Space::new().width(Length::Fill),
    ]
    .spacing(12)
    .align_y(Alignment::Center);

    if let Some(armed_name) = app.glasses_page.armed_game_name.as_deref().or(app
        .glasses_page
        .auto_prefs
        .armed_store_key
        .as_deref())
    {
        header_line = header_line.push(
            container(
                text(desktop::format_armed_pill(armed_name))
                    .size(12)
                    .color(theme::STATUS_READY),
            )
            .padding([4, 10])
            .style(theme::pill_style(theme::STATUS_READY)),
        );
    }

    let mut banner = column![container(header_line)
        .padding([10, 14])
        .width(Length::Fill)
        .style(theme::header_bar_style)]
    .spacing(8);

    if let Some(notice) = &app.glasses_notice {
        let mut notice_row = row![
            text(notice).size(13).color(theme::STATUS_WARN),
            Space::new().width(Length::Fill),
        ]
        .spacing(12)
        .align_y(Alignment::Center);
        if app.relaunch_target.is_some() {
            notice_row = notice_row.push(
                button(text(desktop::RELAUNCH_3D_BUTTON).size(12))
                    .style(theme::primary_button_style())
                    .on_press(Message::RelaunchIn3dPressed),
            );
        }
        notice_row = notice_row.push(
            button(text(desktop::DISMISS_NOTICE_BUTTON).size(12))
                .style(theme::secondary_button_style())
                .on_press(Message::DismissGlassesNotice),
        );
        banner = banner.push(
            container(notice_row)
                .padding([10, 14])
                .width(Length::Fill)
                .style(theme::notice_banner_style),
        );
    }
    banner.into()
}

/// Renders one complete copy of the SteamOS-native dark desktop UI shell.
fn view_workspace(app: &App) -> Element<'_, Message> {
    let mut nav = column![
        text(desktop::WINDOW_TITLE)
            .size(20)
            .color(theme::TEXT_PRIMARY),
        text(desktop::SIDEBAR_SUBTITLE)
            .size(12)
            .color(theme::TEXT_MUTED),
        Space::new().height(12),
    ]
    .spacing(6)
    .width(Length::Fill);

    for tab in Tab::ALL {
        let active = app.active == tab;
        nav = nav.push(
            button(text(tab.title()).size(14))
                .width(Length::Fill)
                .padding([10, 12])
                .style(theme::nav_button_style(active, false))
                .on_press(Message::Select(tab)),
        );
    }

    let tray = app.tray_status();
    let tray_badge_color = if app.game_running {
        theme::STATUS_WARN
    } else if app.glasses == Some(GlassesState::ThreeD) {
        theme::STATUS_READY
    } else {
        theme::ACCENT_BLUE
    };

    nav = nav
        .push(Space::new().height(Length::Fill))
        .push(
            toggler(app.sbs_view)
                .label(desktop::SBS_VIEW_LABEL)
                .on_toggle(Message::ToggleSbsView),
        )
        .push(
            toggler(app.notifications_enabled)
                .label(desktop::NOTIFICATIONS_LABEL)
                .on_toggle(Message::ToggleNotifications),
        )
        .push(
            container(
                column![
                    text(desktop::TRAY_STATUS_PREFIX)
                        .size(11)
                        .color(theme::TEXT_MUTED),
                    text(tray.tooltip).size(12).color(tray_badge_color),
                ]
                .spacing(2),
            )
            .padding(10)
            .width(Length::Fill)
            .style(theme::card_style(false)),
        )
        .push(
            text(desktop::GAMEPAD_HINT)
                .size(11)
                .color(theme::TEXT_MUTED),
        );

    let sidebar = container(nav)
        .width(SIDEBAR_WIDTH)
        .height(Length::Fill)
        .padding(14)
        .style(theme::sidebar_style);

    let ready_games = app.games.rows.iter().filter(|r| r.plays_3d).count();
    let page: Element<'_, Message> = match app.active {
        Tab::Setup => {
            view_setup::view_with_context(&app.setup, app.glasses, ready_games).map(Message::Setup)
        }
        Tab::Glasses => scrollable(
            column![
                view_glasses_page::view_cards(&app.glasses_page, app.glasses, &app.glasses_detail,)
                    .map(Message::Glasses),
                view_xray::view(&app.xray).map(Message::Xray),
            ]
            .spacing(16)
            .width(Length::Fill),
        )
        .width(Length::Fill)
        .into(),
        Tab::Games => {
            view_games::view_with_focus(&app.games, Some(app.focus.item_index)).map(Message::Games)
        }
        Tab::Logs => view_logs::view(&app.logs).map(Message::Logs),
    };

    let main_pane = column![view_glasses(app), page]
        .spacing(14)
        .padding(16)
        .width(Length::Fill)
        .height(Length::Fill);

    if app.sbs_view {
        let mut compact_bar = row![].spacing(6).align_y(Alignment::Center);
        for tab in Tab::ALL {
            compact_bar = compact_bar.push(
                button(text(tab.title()).size(12))
                    .padding([6, 10])
                    .style(theme::nav_button_style(app.active == tab, false))
                    .on_press(Message::Select(tab)),
            );
        }
        compact_bar = compact_bar.push(Space::new().width(Length::Fill)).push(
            toggler(app.sbs_view)
                .label(desktop::SBS_BADGE)
                .on_toggle(Message::ToggleSbsView),
        );
        let top_bar = container(compact_bar)
            .padding([8, 10])
            .width(Length::Fill)
            .style(theme::sidebar_style);
        container(
            column![top_bar, main_pane]
                .width(Length::Fill)
                .height(Length::Fill),
        )
        .width(Length::Fill)
        .height(Length::Fill)
        .style(theme::shell_bg)
        .into()
    } else {
        container(
            row![sidebar, main_pane]
                .height(Length::Fill)
                .width(Length::Fill),
        )
        .width(Length::Fill)
        .height(Length::Fill)
        .style(theme::shell_bg)
        .into()
    }
}

/// Top-level `iced` view entry point supporting normal 2D and mirrored SBS-friendly 2D mode.
pub fn view_shell(app: &App) -> Element<'_, Message> {
    if app.sbs_view {
        row![
            container(view_workspace(app))
                .width(Length::FillPortion(1))
                .height(Length::Fill),
            container(view_workspace(app))
                .width(Length::FillPortion(1))
                .height(Length::Fill),
        ]
        .width(Length::Fill)
        .height(Length::Fill)
        .into()
    } else {
        view_workspace(app)
    }
}
