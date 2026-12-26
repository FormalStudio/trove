//! Watches the one file or folder a preview shows, wherever it came from: a listing, a search or
//! Recent.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant};

use nd::preview::FileStamp;
use notify::event::{AccessKind, AccessMode, EventKind};
use notify::{RecommendedWatcher, RecursiveMode, Watcher as _};

/// A file is told of once it has not changed for this long.
const REST: Duration = Duration::from_millis(250);
/// One that never rests, a log for one, is told of after this long all the same. Each time in a
/// row takes twice as long, so that nobody reads it all the time.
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
    /// Something on the way to it.
    Way,
    /// Somebody found the file.
    Found,
    Stop,
}

impl FileWatch {
    /// Calls `told` on a thread of its own when the file was written or replaced and rests, and
    /// with `false` once it is gone, alone or with a folder it is in. It may be away as the watch
    /// begins. Of a folder it tells when that was renamed, replaced or removed.
    pub fn new(path: &Path, told: impl Fn(bool) + Send + 'static) -> Option<Self> {
        let (heard, hears) = flume::unbounded();
        let watched = watch(path, &heard)?;
        // After the watch stands and before anybody reads the file.
        let was = FileStamp::at(path);
        let watching = Watching { path: path.to_path_buf(), was, hears, heard: heard.clone(), watched };
        std::thread::Builder::new().name("trove-file-watch".into()).spawn(move || watching.run(told)).ok()?;
        Some(Self { heard })
    }

    /// The file was found just now: the watch makes sure that it is on the whole way to it.
    pub fn found(&self) {
        let _ = self.heard.send(Heard::Found);
    }
}

impl Drop for FileWatch {
    fn drop(&mut self) {
        let _ = self.heard.send(Heard::Stop);
    }
}

/// How many links the system follows to one file.
const LINKS: usize = 40;

/// Every name that is looked up on the way to a file, each in the real folder it is in, and whether
/// it is a name of the file: its own, that of a link to it or of a link to that one. The last is
/// where the file is. A link that leads to nothing is followed to where the file would be.
fn way(path: &Path) -> Vec<(PathBuf, bool)> {
    let mut rest = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let (mut at, mut way, mut links) = (PathBuf::new(), Vec::new(), 0);
    loop {
        let mut parts = rest.components();
        let Some(part) = parts.next() else { return way };
        let mut after = parts.as_path().to_path_buf();
        match part {
            Component::Normal(name) => {
                at.push(name);
                way.push((at.clone(), after.as_os_str().is_empty()));
                if links < LINKS
                    && let Ok(target) = fs::read_link(&at)
                {
                    links += 1;
                    at.pop();
                    after = target.join(after);
                }
            }
            Component::ParentDir => drop(at.pop()),
            Component::CurDir => {}
            Component::Prefix(_) | Component::RootDir => at.push(part),
        }
        rest = after;
    }
}

/// The folders that are watched, and the names in them.
struct Watched {
    way: Vec<(PathBuf, bool)>,
    is_whole: bool,
    _watcher: RecommendedWatcher,
}

/// Watches every folder that a name on the way to the file is looked up in: a folder tells of
/// another file in the place of this one, of a link that leads elsewhere, and of a folder in it that
/// goes or comes.
fn watch(path: &Path, heard: &flume::Sender<Heard>) -> Option<Watched> {
    let mut way = way(path);
    // A link can lead elsewhere before its folder is watched.
    for _ in 0..3 {
        let watched = watch_way(way, heard.clone())?;
        way = self::way(path);
        if way == watched.way {
            return Some(watched);
        }
    }
    watch_way(way, heard.clone())
}

fn watch_way(way: Vec<(PathBuf, bool)>, heard: flume::Sender<Heard>) -> Option<Watched> {
    let volumes = crate::env::volumes();
    if way.iter().any(|(name, _)| trove_fs::is_network_path(name, &volumes)) {
        return None;
    }
    // nd-allow(cfg-target-os): macOS tells of all that is under a folder too, and of the whole disk
    // with its root. The folders of the file and of the links to it have to do there, where the
    // preview goes with a listing.
    let is_all = !cfg!(target_os = "macos");
    let folders = way.iter().filter(|(_, is_file)| is_all || *is_file).filter_map(|(name, _)| name.parent());
    // From the root down, so that a folder made meanwhile is seen by the one it is in.
    let folders: BTreeSet<&Path> = folders.collect();
    let file = way.last().filter(|(_, is_file)| *is_file).map(|(name, _)| name.clone());
    let others: Vec<PathBuf> = way.iter().map(|(name, _)| name.clone()).filter(|n| Some(n) != file.as_ref()).collect();
    let mut watcher = notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
        let Ok(event) = event else { return };
        if matches!(event.kind, EventKind::Access(kind) if kind != AccessKind::Close(AccessMode::Write)) {
            return;
        }
        if event.need_rescan() || event.paths.iter().any(|path| others.contains(path)) {
            let _ = heard.send(Heard::Way);
        } else if event.paths.iter().any(|path| Some(path) == file.as_ref()) {
            let _ = heard.send(Heard::File);
        }
    })
    .ok()?;
    let stand = folders.iter().filter(|folder| watcher.watch(folder, RecursiveMode::NonRecursive).is_ok()).count();
    let is_whole = stand == folders.len();
    (stand > 0).then_some(Watched { way, is_whole, _watcher: watcher })
}

struct Watching {
    path: PathBuf,
    was: Option<FileStamp>,
    hears: flume::Receiver<Heard>,
    /// For the watch that takes the place of this one.
    heard: flume::Sender<Heard>,
    watched: Watched,
}

impl Watching {
    /// Waits for another state of the file, until `end` where there is one.
    fn change(&mut self, end: Option<Instant>) -> Result<(), flume::RecvTimeoutError> {
        loop {
            let first = match end {
                Some(end) => self.hears.recv_deadline(end)?,
                None => self.hears.recv()?,
            };
            let mut is_old = false;
            for heard in std::iter::once(first).chain(self.hears.try_iter()) {
                match heard {
                    Heard::File => {}
                    Heard::Way => is_old = true,
                    Heard::Found => is_old |= !self.watched.is_whole,
                    Heard::Stop => return Err(flume::RecvTimeoutError::Disconnected),
                }
            }
            // What stood in the way can be another folder now, and a link can lead elsewhere.
            if (is_old || way(&self.path) != self.watched.way)
                && let Some(watched) = watch(&self.path, &self.heard)
            {
                self.watched = watched;
            }
            let now = FileStamp::at(&self.path);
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
