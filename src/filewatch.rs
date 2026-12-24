//! Watches the one file a preview shows, wherever it came from: a listing, a search or Recent.

use std::fs;
use std::path::Path;
use std::time::SystemTime;

use notify::{RecommendedWatcher, RecursiveMode, Watcher as _};

/// Tells of changes until it is dropped.
#[derive(Debug)]
pub struct FileWatch {
    _watcher: RecommendedWatcher,
}

impl FileWatch {
    /// Calls `changed` on a thread of its own each time the file has a new time or size. A file
    /// that is gone says nothing: many editors save by putting another in its place.
    pub fn new(path: &Path, changed: impl Fn() + Send + 'static) -> Option<Self> {
        let path = fs::canonicalize(path).ok()?;
        if trove_fs::is_network_path(&path, &crate::env::volumes()) {
            return None;
        }
        // The folder, for a file put in the place of this one.
        let folder = path.parent()?.to_path_buf();
        let mut was = stamp(&path);
        let mut watcher = notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
            let Ok(event) = event else { return };
            if !event.need_rescan() && !event.paths.contains(&path) {
                return;
            }
            let now = stamp(&path);
            if now.is_some() && now != was {
                was = now;
                changed();
            }
        })
        .ok()?;
        watcher.watch(&folder, RecursiveMode::NonRecursive).ok()?;
        Some(Self { _watcher: watcher })
    }
}

fn stamp(path: &Path) -> Option<(SystemTime, u64)> {
    let meta = fs::metadata(path).ok()?;
    Some((meta.modified().ok()?, meta.len()))
}
