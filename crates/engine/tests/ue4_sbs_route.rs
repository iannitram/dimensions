//! Integration tests for the unified UE 4.26 / 4.27 `-emulatestereo` route (`route: ue4-sbs`).

use flat3d_inject::injectors::ue4_sbs::{self, Ue4Rhi, Ue4SbsSettings, PLUGIN_REL_PATH};
use flat3d_inject::injectors::{ensure_applied, find_route, RouteHandler};
use flat3d_inject::launch_decision::FlatReason;
use flat3d_inject::paths::EnginePaths;
use flat3d_inject::recipes::{
    check_route_settings, load_recipes_keyed, parse_recipe_keyed, route_settings, RouteSettings,
    StoreKey,
};
use flat3d_inject::store::InstalledGame;
use flat3d_inject::testing::FakeRunner;
use flat3d_inject::undo::undo_game;
use flat3d_inject::wrapper::{exec_spec_with, Plan};
use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

fn temp_dir(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("flat3d-ue4-sbs-{label}-{nanos}"));
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn ue4_sbs_recipes_load_cleanly_with_valid_route_settings() {
    let repo_recipes = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../recipes");
    let loaded = load_recipes_keyed(&repo_recipes).unwrap();

    for (appid, expected_name, expected_dir) in [
        (2138710, "Sifu", "Sifu/Binaries/Win64"),
        (
            1971650,
            "OCTOPATH TRAVELER II",
            "Octopath_Traveler2/Binaries/Win64",
        ),
        (482400, "System Shock", "SystemShock/Binaries/Win64"),
        (
            2149010,
            "Little Nightmares Enhanced Edition",
            "Atlas/Binaries/Win64",
        ),
        (
            695330,
            "SEASON: A letter to the future",
            "Sea/Binaries/Win64",
        ),
        (
            2272400,
            "Station to Station",
            "StationToStation/Binaries/Win64",
        ),
    ] {
        let rec = loaded
            .get(&StoreKey::Steam(appid))
            .unwrap_or_else(|| panic!("recipe for steam:{appid} must exist"));
        assert_eq!(rec.name, expected_name);
        assert_eq!(rec.route_id.as_deref(), Some("ue4-sbs"));
        assert_eq!(rec.engine, "unreal");
        assert_eq!(rec.safe, "yes");

        let (_, raw) = flat3d_inject::recipes::find_recipe(
            std::slice::from_ref(&repo_recipes),
            &StoreKey::Steam(appid),
        )
        .unwrap()
        .unwrap();
        let settings = route_settings(&raw);
        let parsed = Ue4SbsSettings::from_route(&settings).unwrap();
        assert_eq!(parsed.exe_dir, expected_dir);
    }
}

#[test]
fn ue4_sbs_route_validates_settings_and_rejects_bad_values() {
    assert_eq!(ue4_sbs::ROUTE.id(), "ue4-sbs");
    assert_eq!(find_route("ue4-sbs").map(|r| r.id()), Some("ue4-sbs"));

    // Missing required `ue4-sbs-exe-dir` fails validation.
    assert!(check_route_settings(Some("ue4-sbs"), &RouteSettings::new()).is_err());

    let valid: RouteSettings = BTreeMap::from([
        ("ue4-sbs-exe-dir".into(), "Sifu/Binaries/Win64".into()),
        ("ue4-sbs-rhi".into(), "dx11".into()),
        ("ue4-sbs-ipd-mm".into(), "64.0".into()),
        ("ue4-sbs-convergence-m".into(), "3.5".into()),
        ("ue4-sbs-fallback-fov-deg".into(), "80.0".into()),
        ("ue4-sbs-fov-from-game".into(), "yes".into()),
        ("ue4-sbs-hud-sbs".into(), "yes".into()),
    ]);
    assert_eq!(check_route_settings(Some("ue4-sbs"), &valid), Ok(()));

    for (k, v) in [
        ("ue4-sbs-exe-dir", "../escape"),
        ("ue4-sbs-rhi", "vulkan"),
        ("ue4-sbs-ipd-mm", "10.0"),
        ("ue4-sbs-convergence-m", "0.1"),
        ("ue4-sbs-fallback-fov-deg", "200.0"),
        ("ue4-sbs-fov-from-game", "maybe"),
        ("ue4-sbs-hud-sbs", "2"),
        ("unknown-key", "1"),
    ] {
        let mut bad = valid.clone();
        bad.insert(k.to_string(), v.to_string());
        assert!(
            check_route_settings(Some("ue4-sbs"), &bad).is_err(),
            "expected {k}={v} to fail validation"
        );
    }
}

#[test]
fn ue4_sbs_route_stages_appends_emulatestereo_and_rhi_args_and_undoes() {
    let root = temp_dir("apply-undo");
    let home = root.join("home");
    let runtime = root.join("runtime");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&runtime).unwrap();
    let env_map = BTreeMap::from([
        ("HOME".to_string(), home.to_string_lossy().into_owned()),
        (
            "XDG_RUNTIME_DIR".to_string(),
            runtime.to_string_lossy().into_owned(),
        ),
    ]);
    let paths = EnginePaths::from_env(&env_map, 1000).unwrap();

    let game_dir = root.join("game");
    let exe_dir = game_dir.join("SystemShock/Binaries/Win64");
    fs::create_dir_all(&exe_dir).unwrap();

    let dll_src = paths.data.join(PLUGIN_REL_PATH);
    fs::create_dir_all(dll_src.parent().unwrap()).unwrap();
    fs::write(&dll_src, b"MZ-fake-ue4-sbs-dxgi").unwrap();

    let raw = "\
name: System Shock
stereo-status: works-now
route: ue4-sbs
stereo-route: works-now: dxgi proxy for UE4 stereo emulation + per-eye HUD, full sbs 3840x1080
stereo-engine: unreal
stereo-api: dx11
stereo-mod: none
stereo-free: yes
stereo-safe: yes
stereo-checked: 2026-12-27
ue4-sbs-exe-dir: SystemShock/Binaries/Win64
ue4-sbs-rhi: dx11
ue4-sbs-ipd-mm: 64.0
ue4-sbs-convergence-m: 2.0
ue4-sbs-fallback-fov-deg: 90.0
";
    let recipe = parse_recipe_keyed(StoreKey::Steam(482400), raw).unwrap();
    let settings = route_settings(raw);
    let game = InstalledGame::steam(482400, "System Shock", game_dir.clone());
    let mut runner = FakeRunner::default();

    let env1 = ensure_applied(game.clone(), &recipe, &settings, &paths, &mut runner).unwrap();
    assert_eq!(
        env1.env,
        vec![("WINEDLLOVERRIDES".to_string(), "dxgi=n,b".to_string())]
    );
    assert_eq!(
        env1.args,
        vec![
            "-emulatestereo".to_string(),
            "-windowed".to_string(),
            "-ResX=3840".to_string(),
            "-ResY=1080".to_string(),
            "-dx11".to_string(),
        ]
    );
    assert_eq!(
        fs::read(exe_dir.join("dxgi.dll")).unwrap(),
        b"MZ-fake-ue4-sbs-dxgi"
    );
    let ini = fs::read_to_string(exe_dir.join("flat3d-ue4-sbs.ini")).unwrap();
    assert!(ini.contains("[ue4-sbs]\n"));
    assert!(ini.contains("convergence_m=2.0\n"));
    assert!(ini.contains("fallback_fov_deg=90.0\n"));
    assert!(ini.contains("hud_sbs=1\n"));
    assert!(exe_dir.join(".flat3d-ue4-sbs").is_file());

    // Idempotent second apply preserves args through journal roundtrip.
    let env2 = ensure_applied(game, &recipe, &settings, &paths, &mut runner).unwrap();
    assert_eq!(env2, env1);

    // exec_spec_with appends -emulatestereo args on 3D launches, not on flat launches.
    let base_argv = vec!["proton".to_string(), "SystemReShock.exe".to_string()];
    let spec_3d = exec_spec_with(
        &Plan::ThreeD {
            route: "ue4-sbs".into(),
        },
        &base_argv,
        &env2,
    );
    assert!(spec_3d.argv.contains(&"-emulatestereo".to_string()));
    assert!(spec_3d.argv.contains(&"-dx11".to_string()));

    let spec_flat = exec_spec_with(
        &Plan::Flat {
            reason: FlatReason::GlassesNormalMode,
        },
        &base_argv,
        &env2,
    );
    assert_eq!(spec_flat.argv, base_argv);

    let undone = undo_game(&paths.data, 482400).unwrap();
    assert!(!undone.restored.is_empty());
    assert!(!exe_dir.join("dxgi.dll").exists());
    assert!(!exe_dir.join("flat3d-ue4-sbs.ini").exists());
    assert!(!exe_dir.join(".flat3d-ue4-sbs").exists());

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn ue4_sbs_rhi_flags_format_cleanly() {
    assert_eq!(ue4_sbs::ue4_sbs_route_env(Ue4Rhi::Auto).args.len(), 4);
    assert_eq!(
        ue4_sbs::ue4_sbs_route_env(Ue4Rhi::Dx12)
            .args
            .last()
            .map(String::as_str),
        Some("-dx12")
    );
}
