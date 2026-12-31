//! Archives shown as folders: what of the file commands works in one, and the files taken out of
//! one to be looked at or opened. Those go in a folder of this process's own, which goes when the
//! app quits.

use std::any::Any;
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, PoisonError};

use nd::core::WindowId;
use nd::prelude::*;
use tempfile::TempDir;
use trove_ops::browse;

use crate::actions::{Copy, CopyPath, CopyTo, CopyToOtherPane, GoTo, Open, OpenInNewTab};

/// The most a preview unpacks.
const PREVIEW_MOST: u64 = 256 * 1024 * 1024;
const PREFIX: &str = "trove-archive-";
const LOCK: &str = "lock";

/// Whether the file at `path` opens as a folder. An archive in an archive is a file there.
pub fn opens(path: &Path) -> bool {
    path.file_name().is_some_and(browse::opens) && !browse::is_inside(path)
}

/// Shows the archive at `path` in the window's active tab.
pub fn enter(path: &Path, window: WindowId, cx: &mut App) {
    browse::enter(path);
    cx.dispatch_action(window, &GoTo(path.to_path_buf()));
}

/// Whether a command does something with entries of an archive, which stays as it is.
pub fn takes(action: &dyn Any) -> bool {
    action.is::<Open>()
        || action.is::<OpenInNewTab>()
        || action.is::<Copy>()
        || action.is::<CopyTo>()
        || action.is::<CopyToOtherPane>()
        || action.is::<CopyPath>()
}

/// `dir`, or the folder of the archive it is in.
pub fn on_disk(dir: &Path) -> PathBuf {
    let archive = browse::archive_of(dir);
    archive.as_deref().and_then(Path::parent).unwrap_or(dir).to_path_buf()
}

/// A file taken out of an archive, removed when this goes.
#[derive(Debug)]
pub struct Taken {
    pub file: PathBuf,
    dir: TempDir,
}

/// Takes the file at `path` out of its archive to preview it. On a worker thread.
pub fn take(path: &Path, stop: &Arc<AtomicBool>) -> Result<Taken, String> {
    take_up_to(path, PREVIEW_MOST, stop)
}

fn take_up_to(path: &Path, most: u64, stop: &Arc<AtomicBool>) -> Result<Taken, String> {
    let dir = room().and_then(TempDir::new_in).map_err(|e| e.to_string())?;
    let file = browse::extract_file(path, dir.path(), most, stop)?;
    Ok(Taken { file, dir })
}

/// Opens the file at `path` in an archive in its default app, as a copy that cannot be written.
pub fn open(path: &Path, window: WindowId, cx: &mut App) {
    let path = path.to_path_buf();
    let clip = crate::ops::clip(cx);
    let of = path.clone();
    let work = move || {
        let Taken { file, dir } = take_up_to(&of, u64::MAX, &Arc::default())?;
        trove_ops::open(&[file])?;
        // The app reads it from here on.
        let _ = dir.keep();
        Ok(())
    };
    crate::ops::background(clip.downgrade(), work, move |_, opened: Result<(), String>, cx| {
        if let Err(why) = opened {
            crate::keys::could_not_open(&path, why, window, cx);
        }
    });
}

/// The folder of this process, and the lock that says it is in use.
static ROOM: Mutex<Option<(PathBuf, File)>> = Mutex::new(None);

pub fn room() -> io::Result<PathBuf> {
    let mut room = ROOM.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some((dir, _)) = room.as_ref().filter(|(dir, _)| dir.is_dir()) {
        return Ok(dir.clone());
    }
    let temp = std::env::temp_dir();
    sweep(&temp);
    let dir = tempfile::Builder::new().prefix(PREFIX).tempdir_in(&temp)?;
    // Under its name only once it is locked: a sweep by another Trove takes an unlocked one as left behind.
    let unnamed = dir.path().join("lock.new");
    let lock = File::create(&unnamed)?;
    lock.lock()?;
    fs::rename(&unnamed, dir.path().join(LOCK))?;
    let dir = dir.keep();
    *room = Some((dir.clone(), lock));
    Ok(dir)
}

/// Removes what processes that ended before they could clean up left in `temp`.
fn sweep(temp: &Path) {
    let Ok(found) = fs::read_dir(temp) else { return };
    for found in found.flatten() {
        let left = found.file_name().to_string_lossy().starts_with(PREFIX)
            && found.file_type().is_ok_and(|t| t.is_dir())
            && File::open(found.path().join(LOCK)).is_ok_and(|lock| lock.try_lock().is_ok());
        if left {
            let _ = fs::remove_dir_all(found.path());
        }
    }
}

/// Removes the files taken out, as the app quits.
pub fn clear() {
    if let Some((dir, lock)) = ROOM.lock().unwrap_or_else(PoisonError::into_inner).take() {
        drop(lock);
        let _ = fs::remove_dir_all(dir);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_dead_process_leaves_nothing_and_a_live_one_keeps_its_files() {
        let temp = tempfile::tempdir().unwrap();
        let make = |name: &str| {
            let dir = temp.path().join(format!("{PREFIX}{name}"));
            fs::create_dir(&dir).unwrap();
            fs::write(dir.join("file"), "x").unwrap();
            (File::create(dir.join(LOCK)).unwrap(), dir)
        };
        let ((live, kept), (_, left)) = (make("live"), make("dead"));
        live.lock().unwrap();
        let other = temp.path().join("other");
        fs::create_dir(&other).unwrap();
        sweep(temp.path());
        assert!(kept.join("file").exists() && other.exists());
        assert!(!left.exists());
    }
}
