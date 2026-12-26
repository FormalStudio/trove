//! Watches the one file or folder a preview shows, wherever it came from: a listing, a search or
//! Recent.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use notify::event::{AccessKind, AccessMode, EventKind};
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
    heard: flume::Sender<Heard>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Heard {
    File,
    /// A folder on the way to it.
    Folder,
    Stop,
}

impl FileWatch {
    /// Calls `told` on a thread of its own when the file was written or replaced and rests, and
    /// with `false` once it is gone, alone or with a folder it is in. It may be away as the watch
    /// begins. Of a folder it tells when that was renamed, replaced or removed.
    pub fn new(path: &Path, told: impl Fn(bool) + Send + 'static) -> Option<Self> {
        let (heard, hears) = flume::unbounded();
        let names = names(path);
        let watcher = watch(&names, heard.clone())?;
        // After the watch stands and before anybody reads the file.
        let was = Stamp::at(path);
        let watching = Watching { path: path.to_path_buf(), names, was, hears, heard: heard.clone(), watcher };
        std::thread::Builder::new().name("trove-file-watch".into()).spawn(move || watching.run(told)).ok()?;
        Some(Self { heard })
    }
}

impl Drop for FileWatch {
    fn drop(&mut self) {
        let _ = self.heard.send(Heard::Stop);
    }
}

/// The path as it was given, and where it leads.
fn names(path: &Path) -> [PathBuf; 2] {
    let of_folder = || Some(fs::canonicalize(path.parent()?).ok()?.join(path.file_name()?));
    [path.to_path_buf(), fs::canonicalize(path).ok().or_else(of_folder).unwrap_or_else(|| path.to_path_buf())]
}

/// Watches every folder on the way to the file by either name: a folder tells of another file in the
/// place of this one, and of a folder in it that goes or comes.
fn watch(names: &[PathBuf; 2], heard: flume::Sender<Heard>) -> Option<RecommendedWatcher> {
    let volumes = crate::env::volumes();
    if names.iter().any(|name| trove_fs::is_network_path(name, &volumes)) {
        return None;
    }
    // nd-allow(cfg-target-os): macOS tells of all that is under a folder too, and of the whole disk
    // with its root. The file's own folder has to do there, where the preview goes with a listing.
    let most = if cfg!(target_os = "macos") { 1 } else { usize::MAX };
    let mut folders: Vec<PathBuf> =
        names.iter().flat_map(|name| name.ancestors().skip(1).take(most)).map(Path::to_path_buf).collect();
    // From the root down, so that a folder made meanwhile is seen by the one it is in.
    folders.sort_by_key(|folder| folder.components().count());
    folders.dedup();
    let (files, on_the_way) = (names.clone(), folders.clone());
    let mut watcher = notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
        let Ok(event) = event else { return };
        if matches!(event.kind, EventKind::Access(kind) if kind != AccessKind::Close(AccessMode::Write)) {
            return;
        }
        if event.need_rescan() || event.paths.iter().any(|path| on_the_way.contains(path)) {
            let _ = heard.send(Heard::Folder);
        } else if event.paths.iter().any(|path| files.contains(path)) {
            let _ = heard.send(Heard::File);
        }
    })
    .ok()?;
    let stand = folders.iter().filter(|folder| watcher.watch(folder, RecursiveMode::NonRecursive).is_ok()).count();
    (stand > 0).then_some(watcher)
}

struct Watching {
    path: PathBuf,
    names: [PathBuf; 2],
    was: Option<Stamp>,
    hears: flume::Receiver<Heard>,
    /// For the watch that takes the place of this one.
    heard: flume::Sender<Heard>,
    watcher: RecommendedWatcher,
}

impl Watching {
    /// Waits for another state of the file, until `end` where there is one.
    fn change(&mut self, end: Option<Instant>) -> Result<(), flume::RecvTimeoutError> {
        loop {
            let first = match end {
                Some(end) => self.hears.recv_deadline(end)?,
                None => self.hears.recv()?,
            };
            let mut is_folder = false;
            for heard in std::iter::once(first).chain(self.hears.try_iter()) {
                match heard {
                    Heard::File => {}
                    Heard::Folder => is_folder = true,
                    Heard::Stop => return Err(flume::RecvTimeoutError::Disconnected),
                }
            }
            // What stood in the way can be another folder now, and a link can lead elsewhere.
            let names = names(&self.path);
            if (is_folder || names != self.names)
                && let Some(watcher) = watch(&names, self.heard.clone())
            {
                (self.names, self.watcher) = (names, watcher);
            }
            let now = Stamp::at(&self.path);
            if now != self.was {
                self.was = now;
                return Ok(());
            }
        }
    }

    /// Passes changes on once they rest, until the watch is dropped.
    fn run(mut self, told: impl Fn(bool)) {
        // nd-allow(clock-in-ui): on the watch's own thread, which has no executor
        let now = Instant::now;
        let mut most = MOST;
        loop {
            let is_away = self.was.is_none();
            match self.change(is_away.then(|| now() + AWAY)) {
                Ok(()) => {}
                Err(flume::RecvTimeoutError::Timeout) => {
                    told(false);
                    if self.change(None).is_err() {
                        return;
                    }
                }
                Err(flume::RecvTimeoutError::Disconnected) => return,
            }
            let end = now() + most;
            loop {
                let rest = now() + REST;
                match self.change(Some(rest.min(end))) {
                    Ok(()) if now() < end => {}
                    Err(flume::RecvTimeoutError::Disconnected) => return,
                    Err(flume::RecvTimeoutError::Timeout) if rest <= end => {
                        most = MOST;
                        break;
                    }
                    Ok(()) | Err(flume::RecvTimeoutError::Timeout) => {
                        most *= 2;
                        break;
                    }
                }
            }
            if self.was.is_some() {
                told(true);
            }
        }
    }
}

/// Tells one state of a file from another, and from another file in its place.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stamp {
    written: SystemTime,
    length: u64,
    /// Which file it is.
    file: (u64, u64),
    /// When the file or what is said of it changed last, which no program can set back.
    changed: (i64, i64),
}

impl Stamp {
    /// `None` where there is no file.
    pub fn at(path: &Path) -> Option<Self> {
        Self::of(&fs::metadata(path).ok()?)
    }

    pub fn of(meta: &fs::Metadata) -> Option<Self> {
        // Windows tells neither of an open path.
        #[cfg(unix)]
        let (file, changed) = {
            use std::os::unix::fs::MetadataExt as _;
            ((meta.dev(), meta.ino()), (meta.ctime(), meta.ctime_nsec()))
        };
        #[cfg(not(unix))]
        let (file, changed) = ((0, 0), (0, 0));
        Some(Self { written: meta.modified().ok()?, length: meta.len(), file, changed })
    }
}
