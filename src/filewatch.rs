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
/// How long a file has to be away to be gone: many editors save by putting another in its place.
pub const AWAY: Duration = Duration::from_secs(1);

/// Tells of changes until it is dropped.
#[derive(Debug)]
pub struct FileWatch {
    _watcher: RecommendedWatcher,
}

impl FileWatch {
    /// Calls `told` on a thread of its own when the file was written or replaced and rests, and
    /// with `false` once it is gone.
    pub fn new(path: &Path, told: impl Fn(bool) + Send + 'static) -> Option<Self> {
        let path = fs::canonicalize(path).ok()?;
        if trove_fs::is_network_path(&path, &crate::env::volumes()) {
            return None;
        }
        // The folder, for a file put in the place of this one.
        let folder = path.parent()?.to_path_buf();
        let mut was = contents(&path);
        let watched = path.clone();
        let (tx, rx) = flume::unbounded();
        let mut watcher = notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
            let Ok(event) = event else { return };
            if !event.need_rescan() && !event.paths.contains(&path) {
                return;
            }
            let now = contents(&path);
            if now != was {
                was = now;
                let _ = tx.send(());
            }
        })
        .ok()?;
        watcher.watch(&folder, RecursiveMode::NonRecursive).ok()?;
        std::thread::Builder::new().name("trove-file-watch".into()).spawn(move || rest(&rx, &watched, told)).ok()?;
        Some(Self { _watcher: watcher })
    }
}

/// Passes changes on once they rest, until the watch is dropped.
fn rest(changes: &flume::Receiver<()>, path: &Path, told: impl Fn(bool)) {
    let mut most = MOST;
    let mut is_away = false;
    loop {
        match if is_away { changes.recv_timeout(AWAY) } else { changes.recv().map_err(Into::into) } {
            Ok(()) => {}
            Err(flume::RecvTimeoutError::Timeout) => {
                is_away = false;
                if contents(path).is_none() {
                    told(false);
                }
                continue;
            }
            Err(flume::RecvTimeoutError::Disconnected) => return,
        }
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
        is_away = contents(path).is_none();
        if !is_away {
            told(true);
        }
    }
}

/// Tells one state of a file from another, and from another file in its place.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stamp {
    contents: Contents,
    /// When the file or what is said of it changed last, which no program can set back.
    changed: (i64, i64),
}

/// The time it was written, its length, and which file it is.
type Contents = (SystemTime, u64, (u64, u64));

impl Stamp {
    pub fn of(meta: &fs::Metadata) -> Option<Self> {
        // Windows tells neither of an open path.
        #[cfg(unix)]
        let (file, changed) = {
            use std::os::unix::fs::MetadataExt as _;
            ((meta.dev(), meta.ino()), (meta.ctime(), meta.ctime_nsec()))
        };
        #[cfg(not(unix))]
        let (file, changed) = ((0, 0), (0, 0));
        Some(Self { contents: (meta.modified().ok()?, meta.len(), file), changed })
    }
}

/// A new name or label for the file on screen leaves its contents, and a song goes on.
fn contents(path: &Path) -> Option<Contents> {
    Some(Stamp::of(&fs::metadata(path).ok()?)?.contents)
}
