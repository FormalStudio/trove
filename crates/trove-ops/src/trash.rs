//! Moving to the trash, restoring and emptying. With an explicit `data_home` (tests, the demo)
//! Trove writes the freedesktop.org layout itself, on every OS; the configuration `from_env`
//! builds on macOS and Windows hands the work to the system trash instead.

mod freedesktop;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(windows)]
mod windows;

#[cfg(target_os = "macos")]
use macos as native;
#[cfg(windows)]
use windows as native;

use std::fs::{self, DirBuilder, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use trove_fs::trash_info_file;
use trove_i18n::tr_mark;

use crate::job::{At, Ctx, R, TrashInfoFile};
use crate::sys::ModeExt;

pub const NO_VOLUME_TRASH: &str = tr_mark!("Cannot move to Trash on this volume");

#[derive(Clone, Debug)]
pub struct TrashConfig {
    /// `$XDG_DATA_HOME`; the home trash is `Trash` inside it.
    pub data_home: PathBuf,
    pub uid: u32,
    /// Mount points to look for volume trashes in. `None` reads `/proc/self/mountinfo`.
    pub mounts: Option<Vec<PathBuf>>,
    /// Use the system trash (the macOS Trash, the Windows Recycle Bin) rather than the
    /// freedesktop.org layout under `data_home`. Only `from_env` on macOS and Windows sets it;
    /// Linux has no other trash.
    pub native: bool,
}

impl TrashConfig {
    pub fn from_env() -> Self {
        let data_home = std::env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .or_else(|| crate::sys::home().map(|h| PathBuf::from(h).join(".local/share")))
            .unwrap_or_else(|| PathBuf::from("/tmp"));
        let native = cfg!(any(target_os = "macos", windows));
        Self { data_home, uid: crate::sys::uid(), mounts: None, native }
    }

    pub fn home_trash(&self) -> PathBuf {
        #[cfg(any(target_os = "macos", windows))]
        if self.native {
            return native::home_trash();
        }
        self.data_home.join("Trash")
    }

    /// Where the `.trashinfo` of `item` is, if it is an item in a trash that keeps one.
    fn info_of(&self, item: &Path) -> Option<PathBuf> {
        trash_info_file(item, &self.data_home.join("Trash/files"))
    }

    /// Every trash directory that exists: the home one and each volume's.
    pub fn all_trashes(&self) -> Vec<PathBuf> {
        #[cfg(any(target_os = "macos", windows))]
        if self.native {
            return native::all_trashes(self);
        }
        freedesktop::all_trashes(self)
    }
}

pub(crate) fn trash_paths(ctx: &mut Ctx, paths: &[PathBuf]) -> R<()> {
    #[cfg(any(target_os = "macos", windows))]
    if ctx.trash.native {
        return native::trash_paths(ctx, paths);
    }
    freedesktop::trash_paths(ctx, paths)
}

pub(crate) fn restore_paths(ctx: &mut Ctx, trashed: &[PathBuf]) -> R<()> {
    #[cfg(any(target_os = "macos", windows))]
    if ctx.trash.native {
        return native::restore_paths(ctx, trashed);
    }
    freedesktop::restore_paths(ctx, trashed)
}

pub(crate) fn empty_trash(ctx: &mut Ctx) -> R<()> {
    #[cfg(any(target_os = "macos", windows))]
    if ctx.trash.native {
        return native::empty_trash(ctx);
    }
    freedesktop::empty_trash(ctx)
}

/// More than any record holds.
const INFO_MAX: u64 = 64 * 1024;

/// Whether the `info` folder that holds `record`, and its trash, are ours: see
/// [`freedesktop::private_dir`].
fn in_our_trash(ctx: &Ctx, record: &Path) -> bool {
    record.ancestors().skip(1).take(2).all(|dir| freedesktop::private_dir(dir, ctx.trash.uid))
}

/// Removes the record of `item` once it has left the trash, and keeps it for the undo.
pub(crate) fn forget(ctx: &mut Ctx, item: &Path) {
    let Some(path) = ctx.trash.info_of(item).filter(|_| !crate::names::exists(item)) else { return };
    let plain = fs::symlink_metadata(&path).is_ok_and(|m| m.file_type().is_file() && m.len() <= INFO_MAX);
    if !plain || !in_our_trash(ctx, &path) {
        return;
    }
    let Ok(text) = fs::read(&path) else { return };
    if fs::remove_file(&path).is_ok() {
        ctx.infos.push(TrashInfoFile { path, text });
    }
}

/// Writes the record of `item`, about to go back into the trash, and returns where it is.
pub(crate) fn record(ctx: &Ctx, item: &Path, infos: &[TrashInfoFile]) -> R<Option<PathBuf>> {
    let Some(path) = ctx.trash.info_of(item) else { return Ok(None) };
    let Some(info) = infos.iter().find(|i| i.path == path) else { return Ok(None) };
    if let Some(dir) = path.parent() {
        DirBuilder::new().recursive(true).unix_mode(0o700).create(dir).at(dir)?;
    }
    if !in_our_trash(ctx, &path) {
        return Ok(None);
    }
    // One left by an item that is gone; a new file never follows a link.
    let _ = fs::remove_file(&path);
    let mut file = OpenOptions::new().write(true).create_new(true).unix_mode(0o600).open(&path).at(&path)?;
    file.write_all(&info.text).at(&path)?;
    Ok(Some(path))
}
