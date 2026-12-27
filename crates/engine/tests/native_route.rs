//! Integration tests for generalized `NativeStore` discovery and `NativeRoute` env dispatch
//! (`native:acnh-universal` and `native:wipeout-universal`).

use flat3d_inject::injectors::{native, ApplyContext, RouteHandler};
use flat3d_inject::live_control;
use flat3d_inject::paths::EnginePaths;
use flat3d_inject::recipes::{self, RouteSettings, StoreKey};
use flat3d_inject::store::{InstalledGame, Store, NATIVE_STORE};
use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

struct TestRoot {
    root: PathBuf,
}

impl TestRoot {
    fn new(tag: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "flat3d-native-route-{tag}-{}-{n}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).expect("create test root");
        Self { root }
    }

    fn paths(&self) -> EnginePaths {
        let mut env = BTreeMap::new();
        env.insert("HOME".to_string(), self.root.display().to_string());
        env.insert(
            "XDG_CONFIG_HOME".to_string(),
            self.root.join("xdg_config").display().to_string(),
        );
        env.insert(
            "XDG_CACHE_HOME".to_string(),
            self.root.join("xdg_cache").display().to_string(),
        );
        env.insert(
            "XDG_DATA_HOME".to_string(),
            self.root.join("xdg_data").display().to_string(),
        );
        env.insert(
            "XDG_RUNTIME_DIR".to_string(),
            self.root.join("xdg_runtime").display().to_string(),
        );
        EnginePaths::from_env(&env, 1000).expect("EnginePaths::from_env")
    }
}

impl Drop for TestRoot {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

#[test]
fn native_store_discovers_acnh_and_wipeout_appimage() {
    let tmp = TestRoot::new("discover");
    let paths = tmp.paths();

    let acnh_dir = paths.home.join("Applications").join("ACNH-Universal");
    fs::create_dir_all(&acnh_dir).expect("acnh dir");
    fs::write(acnh_dir.join("acnh"), b"stub").expect("acnh binary");

    let wipeout_appimage = paths
        .home
        .join("Applications")
        .join("Wipeout-Universal.AppImage");
    fs::write(&wipeout_appimage, b"stub").expect("wipeout appimage");

    let totk_builds = paths
        .home
        .join(".local")
        .join("share")
        .join("totk-native")
        .join("builds");
    fs::create_dir_all(&totk_builds).expect("totk builds dir");
    fs::write(totk_builds.join("totk"), b"stub").expect("totk binary");

    let games = NATIVE_STORE
        .installed_games(&paths)
        .expect("native installed_games");
    assert_eq!(games.len(), 3);
    assert_eq!(games[0].key, StoreKey::Native("acnh-universal".into()));
    assert_eq!(games[1].key, StoreKey::Native("wipeout-universal".into()));
    assert_eq!(games[1].name, "WipEout Omega Collection");
    assert_eq!(games[1].install_dir, paths.home.join("Applications"));
    assert_eq!(games[2].key, StoreKey::Native("totk-universal".into()));
    assert_eq!(games[2].name, "The Legend of Zelda: Tears of the Kingdom");
    assert_eq!(games[2].install_dir, totk_builds);
}

#[test]
fn native_route_dispatches_per_port_full_sbs_env() {
    let tmp = TestRoot::new("apply");
    let paths = tmp.paths();
    let settings = RouteSettings::default();
    let pins = BTreeMap::new();

    let acnh_game = InstalledGame {
        key: StoreKey::Native("acnh-universal".into()),
        name: "Animal Crossing: New Horizons".into(),
        install_dir: PathBuf::from("/tmp/acnh"),
    };
    let (_, acnh_env) = native::ROUTE
        .apply(&ApplyContext {
            game: &acnh_game,
            settings: &settings,
            paths: &paths,
            pins: &pins,
        })
        .expect("acnh apply");
    assert_eq!(acnh_env.env, vec![("NX_STEREO".into(), "sbs".into())]);

    let wipeout_game = InstalledGame {
        key: StoreKey::Native("wipeout-universal".into()),
        name: "WipEout Omega Collection".into(),
        install_dir: PathBuf::from("/tmp/wipeout"),
    };
    let (_, wipeout_env) = native::ROUTE
        .apply(&ApplyContext {
            game: &wipeout_game,
            settings: &settings,
            paths: &paths,
            pins: &pins,
        })
        .expect("wipeout apply");
    assert_eq!(
        wipeout_env.env,
        vec![
            ("GOW3_STEREO".into(), "1".into()),
            ("GOW3_STEREO_OUTPUT".into(), "full_sbs".into()),
            ("GOW3_STEREO_MODE".into(), "psvr".into()),
        ]
    );

    let totk_game = InstalledGame {
        key: StoreKey::Native("totk-universal".into()),
        name: "The Legend of Zelda: Tears of the Kingdom".into(),
        install_dir: PathBuf::from("/tmp/totk"),
    };
    let (_, totk_env) = native::ROUTE
        .apply(&ApplyContext {
            game: &totk_game,
            settings: &settings,
            paths: &paths,
            pins: &pins,
        })
        .expect("totk apply");
    assert_eq!(
        totk_env.env,
        vec![
            ("FLAT3D_STEREO".into(), "1".into()),
            ("TOTK_STEREO".into(), "1".into()),
            ("TOTK_OUTPUT_RES".into(), "1920x1080".into()),
            ("TOTK_WINDOW_SIZE".into(), "3840x1080".into()),
            ("TOTK_FULLSCREEN".into(), "1".into()),
        ]
    );

    let unknown = InstalledGame {
        key: StoreKey::Native("unknown-port".into()),
        name: "Unknown".into(),
        install_dir: PathBuf::from("/tmp/unknown"),
    };
    assert!(native::ROUTE
        .apply(&ApplyContext {
            game: &unknown,
            settings: &settings,
            paths: &paths,
            pins: &pins,
        })
        .is_err());
}

#[test]
fn wipeout_recipe_parses_and_exposes_m41_live_control_env() {
    let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..");
    let loaded =
        recipes::load_recipes_keyed(&repo_root.join("recipes")).expect("load_recipes_keyed");
    let key = StoreKey::Native("wipeout-universal".into());
    let recipe = loaded.get(&key).expect("wipeout recipe loaded");
    assert_eq!(recipe.appid, 0);
    assert_eq!(recipe.name, "WipEout Omega Collection");
    assert_eq!(recipe.route_id.as_deref(), Some("native"));
    assert_eq!(recipe.status, "build");
    assert_eq!(recipe.depth.min, 0);
    assert_eq!(recipe.depth.max, 100);
    assert_eq!(recipe.depth.default, 64);
    recipes::check_recipe(recipe).expect("check wipeout recipe");

    let tmp = TestRoot::new("live");
    let paths = tmp.paths();
    let env = live_control::launch_env(&paths, &key, &recipe.depth);
    let control = env
        .iter()
        .find(|(k, _)| k == "FLAT3D_LIVE_CONTROL")
        .map(|(_, v)| v.as_str())
        .expect("FLAT3D_LIVE_CONTROL");
    assert!(control.ends_with("native-wipeout-universal.txt"));
    let depth = env
        .iter()
        .find(|(k, _)| k == "FLAT3D_LIVE_DEPTH")
        .map(|(_, v)| v.as_str())
        .expect("FLAT3D_LIVE_DEPTH");
    assert_eq!(depth, "64");
}
