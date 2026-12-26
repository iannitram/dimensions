//! Epic Games Store module: [`EpicStore`] adapter (`#437`) and Proton `user_settings.py`
//! marker-block hook with reference-counted shared origin backups.
//!
//! # Architectural Purpose
//! Consolidates all Epic Games Store integration into one module (`#437`):
//! - **[`EpicStore`]**: implements [`crate::store::Store`], returning roadmap-tagged
//!   [`crate::NotBuilt`] diagnostics for SteamOS Epic launcher discovery and wrapper attachment
//!   until `#450` (`WP-31`) lands.
//! - **Proton `user_settings.py` Hook**: splices a self-contained, marker-delimited Python snippet
//!   into `$HOME/.config/epic-proton/user_settings.py` for each enabled Epic title
//!   (`epic:<app_name>`). At Proton startup, the snippet checks whether the game's target `.exe`
//!   basename is present in `sys.argv` and populates Proton's `user_settings` dictionary with the
//!   3D launch environment (`STEAM_COMPAT_LAUNCHER_SERVICE`, etc.), merging `:`-delimited paths
//!   into `PRESSURE_VESSEL_FILESYSTEMS_RW` without clobbering paths set earlier.
//!
//! # Marked Block Format in `$HOME/.config/epic-proton/user_settings.py`
//! ```text
//! # >>> flat-to-3d epic:AlanWake2 >>>
//! import os as _f3d_os
//! import sys as _f3d_sys
//! if any(_f3d_os.path.basename(a.replace('\\', '/')).lower() == 'alanwake2.exe' for a in _f3d_sys.argv):
//!     user_settings['STEAM_COMPAT_LAUNCHER_SERVICE'] = 'proton'
//! # <<< flat-to-3d epic:AlanWake2 <<<
//! ```

use crate::api::{ApiError, UndoResult};
use crate::injectors::{self, RouteEnv, RouteHandler};
use crate::paths::EnginePaths;
use crate::recipes::{self, Recipe, RouteSettings, StoreKey};
use crate::store::{InstalledGame, Store};
use crate::undo::{Journal, JournalEntry};
use serde_json::Value;
use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::ops::Range;
use std::path::{Path, PathBuf};

/// Returns the path to Epic's native SteamOS launcher installation manifest
/// (`$HOME/.local/share/com.epicgames.eglv2/installations.jsonl`, `#450`).
pub fn installations_jsonl_path(home: &Path) -> PathBuf {
    home.join(".local/share/com.epicgames.eglv2/installations.jsonl")
}

/// Returns every `GE-Proton*/user_settings.py` file path under Epic's SteamOS launcher runtime
/// directory (`$HOME/.local/share/com.epicgames.eglv2/compat/runtime/`, sorted by runtime name).
pub fn runtime_user_settings_paths(home: &Path) -> Vec<PathBuf> {
    let runtime_root = home.join(".local/share/com.epicgames.eglv2/compat/runtime");
    let Ok(entries) = fs::read_dir(&runtime_root) else {
        return Vec::new();
    };
    let mut paths: Vec<(String, PathBuf)> = entries
        .filter_map(Result::ok)
        .filter_map(|e| {
            let path = e.path();
            let name = e.file_name().to_string_lossy().into_owned();
            (path.is_dir() && name.starts_with("GE-Proton"))
                .then(|| (name, path.join("user_settings.py")))
        })
        .collect();
    paths.sort_by(|a, b| a.0.cmp(&b.0));
    paths.into_iter().map(|(_, p)| p).collect()
}

/// Maps an Epic Games Store `artifactId` from `installations.jsonl` to its canonical
/// [`StoreKey::Epic`] identifier and display title.
fn reconcile_epic_artifact(artifact_id: &str, dir: &Path, launch_exe: &str) -> (StoreKey, String) {
    if artifact_id == crate::injectors::aw2::EPIC_ARTIFACT_ID {
        return (
            StoreKey::Epic("AlanWake2".into()),
            "Alan Wake 2".to_string(),
        );
    }
    let display = dir
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|s| !s.is_empty())
        .or_else(|| Path::new(launch_exe).file_stem().and_then(|s| s.to_str()))
        .unwrap_or(artifact_id)
        .to_string();
    (StoreKey::Epic(artifact_id.to_string()), display)
}

/// Parses `com.epicgames.eglv2`'s `installations.jsonl` log (last-writer-wins per `artifactId`,
/// keeping only `"complete": true` entries with non-empty POSIX `dir`, `#450`).
pub fn parse_installations_jsonl(text: &str) -> Vec<InstalledGame> {
    let mut latest: BTreeMap<String, (bool, PathBuf, String)> = BTreeMap::new();
    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(val) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let Some(artifact_id) = val.get("artifactId").and_then(Value::as_str) else {
            continue;
        };
        let complete = val
            .get("complete")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let dir = val.get("dir").and_then(Value::as_str).unwrap_or("").trim();
        let launch_exe = val
            .get("launchExecutable")
            .and_then(Value::as_str)
            .unwrap_or("");
        latest.insert(
            artifact_id.to_string(),
            (complete, PathBuf::from(dir), launch_exe.to_string()),
        );
    }
    let mut games = Vec::new();
    for (artifact_id, (complete, dir, launch_exe)) in latest {
        if !complete || dir.as_os_str().is_empty() {
            continue;
        }
        let (key, name) = reconcile_epic_artifact(&artifact_id, &dir, &launch_exe);
        games.push(InstalledGame {
            key,
            name,
            install_dir: dir,
        });
    }
    games
}

/// [`Store`] adapter for Epic Games Store on SteamOS (`com.epicgames.eglv2`, `#450`).
#[derive(Debug, Clone, Copy, Default)]
pub struct EpicStore;

/// Static [`EpicStore`] singleton registered in [`crate::store::STORES`].
pub static EPIC_STORE: EpicStore = EpicStore;

impl Store for EpicStore {
    /// Returns `"epic"`, matching [`crate::recipes::STORES`] and `epic:<app_name>` store keys.
    fn id(&self) -> &'static str {
        "epic"
    }

    /// Scans `$HOME/.local/share/com.epicgames.eglv2/installations.jsonl` for completed Epic
    /// Games Store installs (`#450`). Returns an empty list cleanly when the launcher is absent.
    fn installed_games(&self, paths: &EnginePaths) -> Result<Vec<InstalledGame>, ApiError> {
        let manifest = installations_jsonl_path(&paths.home);
        let text = match fs::read_to_string(&manifest) {
            Ok(t) => t,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => {
                return Err(ApiError::new(
                    "io",
                    &format!("cannot read {}: {e}", manifest.display()),
                ))
            }
        };
        Ok(parse_installations_jsonl(&text))
    }

    /// Attaches Flat-to-3D's Proton `user_settings.py` hook (to both the master config and active
    /// `com.epicgames.eglv2` `GE-Proton*` runtime directories) for `key` (`#450`).
    fn add_wrapper(&self, paths: &EnginePaths, key: &StoreKey) -> Result<(), ApiError> {
        let StoreKey::Epic(app_name) = key else {
            return Err(ApiError::new(
                "refused",
                &format!("epic store cannot wrap non-Epic game {key}"),
            ));
        };
        let Some((path, raw)) =
            recipes::find_recipe(&paths.recipe_dirs, key).map_err(|e| ApiError::new("io", &e))?
        else {
            return Err(ApiError::new(
                "not-found",
                &format!("no recipe found for {key}"),
            ));
        };
        let recipe = recipes::parse_recipe_keyed(key.clone(), &raw)
            .map_err(|e| ApiError::new("bad-recipe", &format!("{}: {e}", path.display())))?;
        let settings = recipes::route_settings(&raw);
        ensure_applied_with_routes(injectors::ROUTES, app_name, &recipe, &settings, paths)
            .map_err(|msg| {
                if let Some((code, rest)) = msg.split_once(": ") {
                    ApiError::new(code, rest)
                } else {
                    ApiError::new("command-failed", &msg)
                }
            })?;
        Ok(())
    }

    /// Removes Flat-to-3D's Proton `user_settings.py` hook (and restores any staged route files)
    /// for `key` (`#450`).
    fn remove_wrapper(&self, paths: &EnginePaths, key: &StoreKey) -> Result<(), ApiError> {
        let StoreKey::Epic(app_name) = key else {
            return Err(ApiError::new(
                "refused",
                &format!("epic store cannot unwrap non-Epic game {key}"),
            ));
        };
        let _ = undo(paths, app_name)?;
        Ok(())
    }
}

/// Stage an [`StoreKey::Epic`] game (`epic:<app_name>`) through `routes` by validating `app_name`
/// and `exe:`, computing its 3D environment delta, and splicing a marked per-executable hook block
/// into `$HOME/.config/epic-proton/user_settings.py` (`#437`).
pub fn ensure_applied_with_routes(
    routes: &[&dyn RouteHandler],
    app_name: &str,
    recipe: &Recipe,
    settings: &RouteSettings,
    paths: &EnginePaths,
) -> Result<RouteEnv, String> {
    check_app_name(app_name).map_err(injectors::api_error_string)?;
    let exe = settings
        .get(recipes::EPIC_EXE_KEY)
        .ok_or_else(|| format!("bad-recipe: the recipe for epic:{app_name} has no `exe:` line"))?;
    check_exe(exe).map_err(injectors::api_error_string)?;
    let (route_id, mut injector) =
        injectors::epic_injector_env_with_routes(routes, recipe, settings)?;
    let key = StoreKey::Epic(app_name.to_string());
    let live_vars = crate::live_control::launch_env(paths, &key, &recipe.depth);
    for (k, v) in live_vars {
        if !injector.env.iter().any(|(ek, _)| ek == &k) {
            injector.env.push((k, v));
        }
    }
    let env = three_d_env(&route_id, &injector);
    apply(paths, app_name, exe, &env).map_err(injectors::api_error_string)?;
    Ok(injector)
}

/// Common prefix opening every `flat-to-3d` per-app block marker line in `user_settings.py`.
const BEGIN_PREFIX: &str = "# >>> flat-to-3d epic:";

/// Common suffix closing every `flat-to-3d` begin marker line after the `<app_name>` token.
const BEGIN_SUFFIX: &str = " >>>";

/// Minimal valid Python skeleton written when `user_settings.py` did not exist prior to enabling 3D.
pub const CREATED_TEXT: &str = "# Written by flat-to-3d.\nuser_settings = {}\n";

/// Environment variable whose `:`-separated container mount paths must be appended to existing
/// `user_settings` / `os.environ` values at launch time rather than overwriting them.
const FS_RW: &str = "PRESSURE_VESSEL_FILESYSTEMS_RW";

/// Return `$HOME/.config/epic-proton/user_settings.py` where the Epic launcher's Proton reads
/// user configuration overrides.
pub fn user_settings_path(home: &Path) -> PathBuf {
    home.join(".config/epic-proton/user_settings.py")
}

/// Return `<data_dir>/undo/user_settings.py.flat3d-epic.bak`, the single shared backup holding the
/// pre-3D bytes of `user_settings.py` referenced by every active Epic `user_settings.py` journal.
pub fn shared_backup_path(data: &Path) -> PathBuf {
    data.join("undo").join("user_settings.py.flat3d-epic.bak")
}

/// Format the opening comment delimiter `# >>> flat-to-3d epic:<app_name> >>>`.
pub fn begin_marker(app_name: &str) -> String {
    format!("{BEGIN_PREFIX}{app_name}{BEGIN_SUFFIX}")
}

/// Format the closing comment delimiter `# <<< flat-to-3d epic:{app_name} <<<`.
pub fn end_marker(app_name: &str) -> String {
    format!("# <<< flat-to-3d epic:{app_name} <<<")
}

/// Outcome reported by [`apply`] after inspecting and updating `user_settings.py`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Applied {
    /// A new block was appended or an outdated block for `app_name` was replaced in place.
    Added,
    /// An identical block for `app_name` is already present in `user_settings.py` and backed by a
    /// valid change journal for `epic:<app_name>`.
    AlreadyThere,
}

/// Validate that `app_name` is non-empty and consists strictly of `[A-Za-z0-9_-]`.
pub fn check_app_name(app_name: &str) -> Result<(), ApiError> {
    let ok = !app_name.is_empty()
        && app_name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'));
    if ok {
        Ok(())
    } else {
        Err(ApiError::new(
            "refused",
            &format!("bad Epic app name: {app_name:?}"),
        ))
    }
}

/// Validate that `exe` is a plain executable filename (not starting with `.`, containing only ASCII
/// alphanumerics, `.`, `_`, `-`, or `' '`).
pub fn check_exe(exe: &str) -> Result<(), ApiError> {
    let plain = !exe.is_empty()
        && !exe.starts_with('.')
        && exe
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | ' '));
    if plain {
        Ok(())
    } else {
        Err(ApiError::new(
            "refused",
            &format!("bad Epic game exe name: {exe:?}"),
        ))
    }
}

/// Build the complete 3D [`RouteEnv`] for an Epic launch by delegating to
/// [`crate::wrapper::exec_spec_with`] with [`crate::wrapper::Plan::ThreeD`].
pub fn three_d_env(route_id: &str, injector: &RouteEnv) -> RouteEnv {
    let spec = crate::wrapper::exec_spec_with(
        &crate::wrapper::Plan::ThreeD {
            route: route_id.to_string(),
        },
        &[],
        injector,
    );
    RouteEnv {
        env: spec.env,
        unset: spec.unset,
        args: spec.argv,
    }
}

/// Quote `value` as a single-quoted Python string literal with `\` and `'` escaped.
fn py_str(value: &str) -> String {
    format!("'{}'", value.replace('\\', "\\\\").replace('\'', "\\'"))
}

/// Render the complete `# >>> ... >>>` / `# <<< ... <<<` marked Python block for `(app_name, exe, env)`.
pub fn block(app_name: &str, exe: &str, env: &RouteEnv) -> String {
    let mut text = format!("{}\n", begin_marker(app_name));
    text.push_str("import os as _f3d_os\nimport sys as _f3d_sys\n");
    text.push_str(&format!(
        "if any(_f3d_os.path.basename(a.replace('\\\\', '/')).lower() == {} for a in _f3d_sys.argv):\n",
        py_str(&exe.to_lowercase())
    ));
    for (key, value) in &env.env {
        if key == FS_RW {
            text.push_str(&format!(
                "    _f3d_rw = user_settings.get({k}) or _f3d_os.environ.get({k}, '')\n",
                k = py_str(key)
            ));
            text.push_str(&format!(
                "    for _f3d_dir in {}.split(':'):\n",
                py_str(value)
            ));
            text.push_str("        if _f3d_dir and _f3d_dir not in _f3d_rw.split(':'):\n");
            text.push_str(
                "            _f3d_rw = _f3d_rw + ':' + _f3d_dir if _f3d_rw else _f3d_dir\n",
            );
            text.push_str(&format!("    user_settings[{}] = _f3d_rw\n", py_str(key)));
        } else {
            text.push_str(&format!(
                "    user_settings[{}] = {}\n",
                py_str(key),
                py_str(value)
            ));
        }
    }
    if env.env.is_empty() {
        text.push_str("    pass\n");
    }
    text.push_str(&format!("{}\n", end_marker(app_name)));
    text
}

/// Construct an [`io::ErrorKind::InvalidData`] error prefixed with `path`.
fn invalid(path: &Path, message: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("{}: {message}", path.display()),
    )
}

/// Strip trailing `\n` and `\r` characters from a line slice for exact marker comparison across LF
/// and CRLF files.
fn line_text(line: &str) -> &str {
    line.trim_end_matches(['\n', '\r'])
}

/// Locate the exact byte range `start..end` of `app_name`'s marked block in `text`.
fn block_span(path: &Path, text: &str, app_name: &str) -> io::Result<Option<Range<usize>>> {
    let (begin, end) = (begin_marker(app_name), end_marker(app_name));
    let mut found = None;
    let mut start = None;
    let mut offset = 0;
    for line in text.split_inclusive('\n') {
        let here = offset;
        offset += line.len();
        let bare = line_text(line);
        match start {
            None if bare == begin => {
                if found.is_some() {
                    return Err(invalid(path, "our begin marker appears more than once"));
                }
                start = Some(here);
            }
            Some(_) if bare == begin => {
                return Err(invalid(path, "our begin marker appears more than once"));
            }
            Some(s) if bare == end => {
                found = Some(s..offset);
                start = None;
            }
            _ => {}
        }
    }
    if start.is_some() {
        return Err(invalid(path, "our begin marker has no end marker"));
    }
    Ok(found)
}

/// Extract the `app_name` of every `# >>> flat-to-3d epic:<app_name> >>>` marker in `text`, in
/// order of appearance.
pub fn block_names(text: &str) -> Vec<String> {
    text.split_inclusive('\n')
        .filter_map(|line| {
            line_text(line)
                .strip_prefix(BEGIN_PREFIX)?
                .strip_suffix(BEGIN_SUFFIX)
                .map(str::to_string)
        })
        .collect()
}

/// Replace `app_name`'s marked block in `original` in place with `new_block`, or append `new_block`
/// at EOF.
pub fn splice(path: &Path, original: &str, app_name: &str, new_block: &str) -> io::Result<String> {
    match block_span(path, original, app_name)? {
        Some(span) => Ok(format!(
            "{}{new_block}{}",
            &original[..span.start],
            &original[span.end..]
        )),
        None => {
            let mut text = original.to_string();
            if !text.is_empty() && !text.ends_with('\n') {
                text.push('\n');
            }
            text.push_str(new_block);
            Ok(text)
        }
    }
}

/// Return `text` with `app_name`'s marked block excised.
pub fn remove_block(path: &Path, text: &str, app_name: &str) -> io::Result<String> {
    Ok(match block_span(path, text, app_name)? {
        Some(span) => format!("{}{}", &text[..span.start], &text[span.end..]),
        None => text.to_string(),
    })
}

/// Convert an [`io::Error`] into a `"command-failed"` [`ApiError`].
fn io_error(error: io::Error) -> ApiError {
    ApiError::new("command-failed", &error.to_string())
}

/// Read `file` as raw bytes and validated UTF-8 text, returning `Ok(None)` when `file` does not
/// exist.
fn read_file(file: &Path) -> Result<Option<(Vec<u8>, String)>, ApiError> {
    match fs::read(file) {
        Ok(bytes) => {
            let text = String::from_utf8(bytes.clone())
                .map_err(|_| io_error(invalid(file, "not UTF-8 text")))?;
            Ok(Some((bytes, text)))
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(io_error(e)),
    }
}

/// Check whether `journal` tracks `user_settings.py`.
fn is_ours(journal: &Journal, file: &Path) -> bool {
    journal.entries.iter().any(|entry| match entry {
        JournalEntry::ReplacedFile { path, .. } => path == file,
        JournalEntry::CreatedFile(path) => path == file,
        _ => false,
    })
}

/// Load every other Epic game's `epic-*.txt` change journal that also manages `user_settings.py`
/// (`file`), excluding `except`, sorted by `app_name`.
fn peer_records(
    paths: &EnginePaths,
    file: &Path,
    except: &str,
) -> Result<Vec<(String, Journal)>, ApiError> {
    let dir = paths.data.join("undo");
    let entries = match fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(io_error(e)),
    };
    let mut peers = Vec::new();
    for entry in entries {
        let path = entry.map_err(io_error)?.path();
        let Some(app) = path
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| name.strip_prefix("epic-"))
            .and_then(|name| name.strip_suffix(".txt"))
            .map(str::to_string)
        else {
            continue;
        };
        let key = StoreKey::Epic(app.clone());
        if app == except || crate::undo::record_path_keyed(&paths.data, &key) != path {
            continue;
        }
        let journal = crate::undo::read_journal_keyed(&paths.data, &key)?;
        if journal.key == key && is_ours(&journal, file) {
            peers.push((app, journal));
        }
    }
    peers.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(peers)
}

/// Write our marked 3D environment block for `epic:<app_name>` into `user_settings.py` and persist
/// its reference-counted change [`Journal`].
pub fn apply(
    paths: &EnginePaths,
    app_name: &str,
    exe: &str,
    env: &RouteEnv,
) -> Result<Applied, ApiError> {
    check_app_name(app_name)?;
    check_exe(exe)?;
    if !env.unset.is_empty() {
        return Err(ApiError::new(
            "not-built",
            "this route unsets variables, which user_settings.py cannot do (WP-31)",
        ));
    }
    let file = user_settings_path(&paths.home);
    let existing = read_file(&file)?;
    let base = match &existing {
        Some((_, text)) => text.clone(),
        None => CREATED_TEXT.to_string(),
    };
    let new_block = block(app_name, exe, env);
    let span = block_span(&file, &base, app_name).map_err(io_error)?;
    let key = StoreKey::Epic(app_name.to_string());
    let record_path = crate::undo::record_path_keyed(&paths.data, &key);

    if record_path.exists() {
        let own = crate::undo::read_journal_keyed(&paths.data, &key)?;
        if !is_ours(&own, &file) {
            return Err(ApiError::new(
                "refused",
                &format!(
                    "a change journal for epic:{app_name} already exists for another change; \
                     undo it first"
                ),
            ));
        }
        if existing.is_some() && span.as_ref().is_some_and(|s| base[s.clone()] == new_block) {
            sync_runtime_blocks(&paths.home, app_name, &new_block)?;
            return Ok(Applied::AlreadyThere);
        }
        let updated = splice(&file, &base, app_name, &new_block).map_err(io_error)?;
        crate::fsx::write_atomic(&file, updated.as_bytes()).map_err(io_error)?;
        sync_runtime_blocks(&paths.home, app_name, &new_block)?;
        return Ok(Applied::Added);
    }

    if span.is_some() {
        return Err(ApiError::new(
            "refused",
            &format!(
                "{} already holds a flat-to-3d block for epic:{app_name} with no change journal; \
                 delete the lines from `{}` to `{}`, then turn 3D on again",
                file.display(),
                begin_marker(app_name),
                end_marker(app_name)
            ),
        ));
    }
    let peers = peer_records(paths, &file, app_name)?;
    let others = block_names(&base);
    let mut journal = Journal::epic(app_name);
    let mut backup_made = None;
    if let Some((_, peer)) = peers.first() {
        if existing.is_none() {
            return Err(ApiError::new(
                "refused",
                &format!(
                    "{} is gone but change journals for it remain (epic:{}); undo those first",
                    file.display(),
                    peers
                        .iter()
                        .map(|(app, _)| app.as_str())
                        .collect::<Vec<_>>()
                        .join(", epic:")
                ),
            ));
        }
        journal.entries = peer
            .entries
            .iter()
            .filter(|entry| match entry {
                JournalEntry::ReplacedFile { path, .. } => path == &file,
                JournalEntry::CreatedFile(path) => path == &file,
                JournalEntry::CreatedDir(_) => true,
                _ => false,
            })
            .cloned()
            .collect();
    } else if !others.is_empty() {
        return Err(ApiError::new(
            "refused",
            &format!(
                "{} holds flat-to-3d blocks with no change journal (epic:{}); delete them first",
                file.display(),
                others.join(", epic:")
            ),
        ));
    } else {
        match &existing {
            Some((bytes, _)) => {
                let backup = shared_backup_path(&paths.data);
                crate::fsx::write_atomic(&backup, bytes).map_err(io_error)?;
                journal.record_replaced_file(file.clone(), backup.clone());
                backup_made = Some(backup);
            }
            None => {
                if let Some(parent) = file.parent() {
                    journal.create_dir_all(parent).map_err(io_error)?;
                }
                journal.record_created_file(file.clone());
            }
        }
    }
    let rollback = |journal: &Journal| {
        if let Some(backup) = &backup_made {
            let _ = fs::remove_file(backup);
        }
        if peers.is_empty() {
            crate::undo::remove_created_dirs(journal);
        }
    };
    if let Err(e) = crate::undo::save_record_keyed(&paths.data, &key, &journal) {
        rollback(&journal);
        return Err(e);
    }
    let updated = splice(&file, &base, app_name, &new_block).map_err(io_error)?;
    if let Err(e) = crate::fsx::write_atomic(&file, updated.as_bytes()) {
        let _ = fs::remove_file(&record_path);
        rollback(&journal);
        return Err(io_error(e));
    }
    sync_runtime_blocks(&paths.home, app_name, &new_block)?;
    Ok(Applied::Added)
}

/// Mirror the marked `epic:<app_name>` block into every active `com.epicgames.eglv2` `GE-Proton*`
/// runtime `user_settings.py` so Proton loads our 3D environment directly (`#450`, `#387`).
fn sync_runtime_blocks(home: &Path, app_name: &str, new_block: &str) -> Result<(), ApiError> {
    let master_base = read_file(&user_settings_path(home))?
        .map(|(_, text)| remove_block(&user_settings_path(home), &text, app_name).unwrap_or(text))
        .unwrap_or_else(|| CREATED_TEXT.to_string());
    for rt_file in runtime_user_settings_paths(home) {
        let base = match read_file(&rt_file)? {
            Some((_, text)) => text,
            None => master_base.clone(),
        };
        let updated = splice(&rt_file, &base, app_name, new_block).map_err(io_error)?;
        if updated != base || !rt_file.exists() {
            crate::fsx::write_atomic(&rt_file, updated.as_bytes()).map_err(io_error)?;
        }
    }
    Ok(())
}

/// Remove the marked `epic:<app_name>` block from every active `com.epicgames.eglv2` `GE-Proton*`
/// runtime `user_settings.py` (`#450`).
fn unsync_runtime_blocks(home: &Path, app_name: &str) -> Result<Vec<String>, ApiError> {
    let mut restored = Vec::new();
    for rt_file in runtime_user_settings_paths(home) {
        let Some((_, text)) = read_file(&rt_file)? else {
            continue;
        };
        let left = remove_block(&rt_file, &text, app_name).map_err(io_error)?;
        if left != text {
            crate::fsx::write_atomic(&rt_file, left.as_bytes()).map_err(io_error)?;
            restored.push(format!(
                "removed the epic:{app_name} block from {}",
                rt_file.display()
            ));
        }
    }
    Ok(restored)
}

/// Undo an Epic game's change from its change [`Journal`].
pub fn undo(paths: &EnginePaths, app_name: &str) -> Result<UndoResult, ApiError> {
    check_app_name(app_name)?;
    let key = StoreKey::Epic(app_name.to_string());
    let journal = crate::undo::read_journal_keyed(&paths.data, &key)?;
    let file = user_settings_path(&paths.home);
    if !is_ours(&journal, &file) {
        return crate::undo::undo_game_keyed(&paths.data, &key);
    }
    let peers = peer_records(paths, &file, app_name)?;
    let mut restored = Vec::new();
    let mut last = true;
    match read_file(&file)? {
        None => restored.push(format!("already gone {}", file.display())),
        Some((_, text)) => {
            let left = remove_block(&file, &text, app_name).map_err(io_error)?;
            if left == text {
                restored.push(format!(
                    "already gone: the epic:{app_name} block in {}",
                    file.display()
                ));
            }
            if block_names(&left).is_empty() {
                restored.extend(put_back_original(&file, &journal, &left)?);
            } else {
                last = false;
                if left != text {
                    crate::fsx::write_atomic(&file, left.as_bytes()).map_err(io_error)?;
                    restored.push(format!(
                        "removed the epic:{app_name} block from {}",
                        file.display()
                    ));
                }
            }
        }
    }
    restored.extend(unsync_runtime_blocks(&paths.home, app_name)?);
    if last && peers.is_empty() {
        if !file.exists() {
            restored.extend(crate::undo::remove_created_dirs_reported(&journal).map_err(io_error)?);
        }
        for entry in &journal.entries {
            if let JournalEntry::ReplacedFile { path, backup } = entry {
                if path == &file {
                    match fs::remove_file(backup) {
                        Ok(()) => {}
                        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                        Err(e) => return Err(io_error(e)),
                    }
                }
            }
        }
    }
    let record_path = crate::undo::record_path_keyed(&paths.data, &key);
    fs::remove_file(&record_path).map_err(io_error)?;
    if let Some(undo_dir) = record_path.parent() {
        let _ = fs::remove_dir(undo_dir);
    }
    let changes = restored
        .iter()
        .filter(|l| !l.starts_with("kept ") && !l.starts_with("already "))
        .count();
    Ok(UndoResult {
        appid: 0,
        restored,
        summary: format!("{changes} change(s) put back for epic:{app_name}"),
    })
}

/// Finalize `user_settings.py` once the last `flat-to-3d` block has been stripped (`left`).
fn put_back_original(file: &Path, journal: &Journal, left: &str) -> Result<Vec<String>, ApiError> {
    let mut restored = Vec::new();
    let backup = journal.entries.iter().find_map(|entry| match entry {
        JournalEntry::ReplacedFile { path, backup } if path == file => Some(backup),
        _ => None,
    });
    if let Some(backup) = backup {
        let original = match fs::read(backup) {
            Ok(bytes) => Some(bytes),
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => return Err(io_error(e)),
        };
        let unedited = original.as_ref().filter(|original| {
            let mut joined = original.to_vec();
            joined.push(b'\n');
            left.as_bytes() == original.as_slice()
                || (!original.is_empty()
                    && !original.ends_with(b"\n")
                    && left.as_bytes() == joined.as_slice())
        });
        match unedited {
            Some(original) => {
                crate::fsx::write_atomic(file, original).map_err(io_error)?;
                restored.push(format!(
                    "restored {} from {}",
                    file.display(),
                    backup.display()
                ));
            }
            None => {
                crate::fsx::write_atomic(file, left.as_bytes()).map_err(io_error)?;
                restored.push(format!(
                    "removed our last block from {}; kept the rest (edited since 3D was turned on)",
                    file.display()
                ));
            }
        }
    } else if left == CREATED_TEXT {
        match fs::remove_file(file) {
            Ok(()) => restored.push(format!("removed {}", file.display())),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                restored.push(format!("already gone {}", file.display()))
            }
            Err(e) => return Err(io_error(e)),
        }
    } else {
        crate::fsx::write_atomic(file, left.as_bytes()).map_err(io_error)?;
        restored.push(format!(
            "removed our last block from {}; kept the rest (edited since 3D was turned on)",
            file.display()
        ));
    }
    Ok(restored)
}
