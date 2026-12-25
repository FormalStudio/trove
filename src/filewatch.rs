//! Watches the one file a preview shows, wherever it came from: a listing, a search or Recent.

use std::fs;
use std::path::Path;
use std::time::{Duration, Instant, SystemTime};

use notify::{RecommendedWatcher, RecursiveMode, Watcher as _};

/// A file is told of once it has not changed for this long.
const REST: Duration = Duration::from_millis(250);
/// One that never rests, a log for one, is told of after this long all the same. Each time in a
/// row takes twice as long, so a file slow to read is read to its end between two changes.
const MOST: Duration = Duration::from_secs(2);

/// Tells of changes until it is dropped.
#[derive(Debug)]
pub struct FileWatch {
    _watcher: RecommendedWatcher,
}

impl FileWatch {
    /// Calls `changed` on a thread of its own when the file has a new time or size and rests.
    /// A file that is gone says nothing: many editors save by putting another in its place.
    pub fn new(path: &Path, changed: impl Fn() + Send + 'static) -> Option<Self> {
        let path = fs::canonicalize(path).ok()?;
        if trove_fs::is_network_path(&path, &crate::env::volumes()) {
            return None;
        }
        // The folder, for a file put in the place of this one.
        let folder = path.parent()?.to_path_buf();
        let mut was = stamp(&path);
        let (tx, rx) = flume::unbounded();
        let mut watcher = notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
            let Ok(event) = event else { return };
            if !event.need_rescan() && !event.paths.contains(&path) {
                return;
            }
            let now = stamp(&path);
            if now.is_some() && now != was {
                was = now;
                let _ = tx.send(());
            }
        })
        .ok()?;
        watcher.watch(&folder, RecursiveMode::NonRecursive).ok()?;
        std::thread::Builder::new().name("trove-file-watch".into()).spawn(move || rest(&rx, changed)).ok()?;
        Some(Self { _watcher: watcher })
    }
}

/// Passes changes on once they rest, until the watch is dropped.
fn rest(changes: &flume::Receiver<()>, changed: impl Fn()) {
    let mut most = MOST;
    while changes.recv().is_ok() {
        // nd-allow(clock-in-ui): on the watch's own thread, which has no executor
        let end = Instant::now() + most;
        loop {
            // nd-allow(clock-in-ui): as above
            let left = end.saturating_duration_since(Instant::now());
            match changes.recv_timeout(REST.min(left)) {
                Ok(()) if !left.is_zero() => {}
                Ok(()) => {
                    most *= 2;
                    break;
                }
                Err(flume::RecvTimeoutError::Timeout) => {
                    most = if left < REST { most * 2 } else { MOST };
                    break;
                }
                Err(flume::RecvTimeoutError::Disconnected) => return,
            }
        }
        changed();
    }
}

fn stamp(path: &Path) -> Option<(SystemTime, u64)> {
    let meta = fs::metadata(path).ok()?;
    Some((meta.modified().ok()?, meta.len()))
}
