//! Launching through desktop entries and `mimeapps.list`.

use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use trove_i18n::tr;

pub(super) use super::spawn::launch_app;
use super::spawn::{Launcher, spawn_detached};
use super::{AppInfo, Apps, Env, Registry, mime_of, refresh, registry};
use crate::desktop::{Launch, set_default_text, terminal_in};

/// Apps that can open `mime`, the default first.
pub fn apps_for(mime: &str) -> Apps {
    registry().apps_for(mime)
}

/// Every installed app, by name.
pub fn all_apps() -> Vec<AppInfo> {
    registry().all_apps()
}

/// Opens each file with its default app, one launch per app. Files with no default go to
/// `xdg-open`, then `gio open`.
pub fn open(paths: &[PathBuf]) -> Result<(), String> {
    open_in(&registry(), paths, &spawn_detached)
}

/// Opens `paths` with `app`, expanding the Exec line's field codes.
pub fn open_with(app: &AppInfo, paths: &[PathBuf]) -> Result<(), String> {
    launch_app(&registry().env, app, paths, &spawn_detached)
}

/// Opens the user's terminal in `dir`.
pub fn open_terminal(dir: &Path) -> Result<(), String> {
    spawn_detached(&terminal_in(&Env::from_env(), dir)?)
}

/// Makes `app` the default for `mime` in `~/.config/mimeapps.list`.
pub fn set_default(app: &AppInfo, mime: &str) -> io::Result<()> {
    let result = set_default_in(&Env::from_env(), app, mime);
    refresh();
    result
}

pub(crate) fn set_default_in(env: &Env, app: &AppInfo, mime: &str) -> io::Result<()> {
    let path = env.config_home.join("mimeapps.list");
    let old = match fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e),
    };
    let new = set_default_text(&old, mime, &app.id);
    fs::create_dir_all(&env.config_home)?;
    let tmp = path.with_extension("list.trove-tmp");
    fs::write(&tmp, new)?;
    fs::rename(&tmp, &path)
}

pub(crate) fn open_in(reg: &Registry, paths: &[PathBuf], launch: Launcher<'_>) -> Result<(), String> {
    let mut groups: Vec<(AppInfo, Vec<PathBuf>)> = Vec::new();
    let mut loose: Vec<PathBuf> = Vec::new();
    for path in paths {
        match reg.default_app(&mime_of(path)) {
            Some(app) => match groups.iter_mut().find(|(a, _)| a.id == app.id) {
                Some((_, files)) => files.push(path.clone()),
                None => groups.push((app.clone(), vec![path.clone()])),
            },
            None => loose.push(path.clone()),
        }
    }
    let mut errors: Vec<String> = Vec::new();
    for (app, files) in &groups {
        if let Err(e) = launch_app(&reg.env, app, files, launch) {
            // The app's own launch failed, so hand the files to the generic opener instead.
            match fallback_open(&reg.env, files, launch) {
                Ok(()) => {}
                Err(_) => errors.push(e),
            }
        }
    }
    if !loose.is_empty()
        && let Err(e) = fallback_open(&reg.env, &loose, launch)
    {
        errors.push(e);
    }
    if errors.is_empty() { Ok(()) } else { Err(errors.join("; ")) }
}

fn fallback_open(env: &Env, files: &[PathBuf], launch: Launcher<'_>) -> Result<(), String> {
    let base: Vec<&str> = if env.has_tool("xdg-open") {
        vec!["xdg-open"]
    } else if env.has_tool("gio") {
        vec!["gio", "open"]
    } else {
        let name =
            files.first().and_then(|f| f.file_name()).map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        return Err(tr!("No app found to open \"{name}\" and neither xdg-open nor gio is installed", name = name));
    };
    for file in files {
        let mut argv: Vec<OsString> = base.iter().map(OsString::from).collect();
        argv.push(file.into());
        launch(&Launch { argv, ..Launch::default() })?;
    }
    Ok(())
}
