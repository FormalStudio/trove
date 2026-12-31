//! Archives shown as folders. A path below the archive's own, `/home/me/photos.zip/2024/a.jpg`,
//! names an entry of it.

mod read;
mod take;

use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, LazyLock, Mutex, MutexGuard, PoisonError, RwLock};
use std::time::{Duration, Instant, SystemTime};

use trove_fs::{Entry, EntryKind, ListError, ListEvent, Meta, Sink};

use read::{Alive, Format, Kind, Record};
pub use take::extract_file;
pub(crate) use take::{is_entry, take_out};

/// The first name goes out by itself, since a large file can be between it and the next one; later
/// ones in larger lots.
const FIRST: usize = 256;
const LOT: usize = 2048;
const FLUSH_AFTER: Duration = Duration::from_millis(50);
/// How long an archive nobody looks at any more is still read, so that a step from one of its
/// folders to another does not start it over.
const LINGER: Duration = Duration::from_secs(1);
/// The archives whose names stay in memory.
const KEPT: usize = 2;

/// Whether a file of this name opens as a folder.
pub fn opens(name: &OsStr) -> bool {
    Format::of(&name.to_string_lossy()).is_some()
}

/// The archives opened so far, so that a path tells what it is without a look at the disk.
static KNOWN: LazyLock<RwLock<HashSet<PathBuf>>> = LazyLock::new(Default::default);

/// Makes `archive`, a regular file, one whose path is known to be a folder's.
pub fn enter(archive: &Path) {
    KNOWN.write().unwrap_or_else(PoisonError::into_inner).insert(archive.to_path_buf());
}

fn leave(path: &Path) {
    KNOWN.write().unwrap_or_else(PoisonError::into_inner).remove(path);
}

/// The archive that `dir` is, or is a folder of.
pub fn archive_of(dir: &Path) -> Option<PathBuf> {
    let known = KNOWN.read().unwrap_or_else(PoisonError::into_inner);
    if known.is_empty() {
        return None;
    }
    dir.ancestors().find(|a| known.contains(*a)).map(Path::to_path_buf)
}

/// Whether `path` is an entry of an archive. The archive itself is a file like any other.
pub fn is_inside(path: &Path) -> bool {
    path.parent().is_some_and(|dir| archive_of(dir).is_some())
}

/// The archive on the way to `path` and what is left of the path, from a look at the disk.
fn resolve(path: &Path) -> Option<(PathBuf, PathBuf)> {
    let mut tops: Vec<&Path> = path.ancestors().filter(|a| a.file_name().is_some_and(opens)).collect();
    tops.reverse();
    for top in tops {
        let Ok(meta) = std::fs::metadata(top) else { return None };
        if meta.is_file() {
            enter(top);
            return Some((top.to_path_buf(), path.strip_prefix(top).ok()?.to_path_buf()));
        }
        leave(top);
    }
    None
}

/// A small archive can name folders without end, each under a long path.
const MOST_BYTES: usize = 1 << 30;
/// What an entry takes beside its name.
const PER_NAME: usize = 100;

struct Item {
    name: Arc<OsStr>,
    kind: EntryKind,
    size: u64,
    modified: Option<SystemTime>,
    mode: u32,
    /// Its number among the archive's records; none for a folder only its files' paths name.
    nth: Option<u32>,
}

#[derive(Default)]
struct Dir {
    items: Vec<Item>,
    at: HashMap<Arc<OsStr>, usize>,
}

#[derive(Default)]
struct Tree {
    dirs: HashMap<PathBuf, Dir>,
    /// About how many bytes the names take. Past `MOST_BYTES` nothing more is added.
    held: usize,
    done: Option<Result<(), String>>,
}

impl Tree {
    fn add(&mut self, record: Record) {
        let Some(name) = record.path.file_name() else { return };
        self.held += name.len() + PER_NAME;
        let parent = record.path.parent().unwrap_or(Path::new(""));
        self.make_dir(parent);
        let kind = match &record.kind {
            Kind::Dir => EntryKind::Dir,
            Kind::Symlink => EntryKind::Symlink { to_dir: false, broken: false },
            Kind::File | Kind::Hardlink(_) => EntryKind::File,
        };
        if kind == EntryKind::Dir {
            self.make_dir(&record.path);
        }
        let size = match &record.kind {
            Kind::Hardlink(target) => self.item(target).map_or(0, |i| i.size),
            _ => record.size,
        };
        let mode = record.mode.map_or(if kind == EntryKind::Dir { 0o755 } else { 0o644 }, |m| m & 0o7777);
        let Some(dir) = self.dirs.get_mut(parent) else { return };
        let item = |name| Item { name, kind, size, modified: record.modified, mode, nth: Some(record.nth) };
        match dir.at.get(name) {
            // An archive added to holds a file twice, and the later one counts.
            Some(&i) => {
                let old = &mut dir.items[i];
                if old.kind != EntryKind::Dir || kind == EntryKind::Dir {
                    *old = item(old.name.clone());
                }
            }
            None => dir.push(item(Arc::from(name))),
        }
    }

    /// Makes the folder at `path` and those above it that no record named yet.
    fn make_dir(&mut self, path: &Path) {
        if self.dirs.contains_key(path) || self.is_full() {
            return;
        }
        self.held += path.as_os_str().len() + PER_NAME;
        self.dirs.insert(path.to_path_buf(), Dir::default());
        let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else { return };
        self.make_dir(parent);
        let Some(dir) = self.dirs.get_mut(parent) else { return };
        match dir.at.get(name) {
            Some(&i) => dir.items[i].kind = EntryKind::Dir,
            None => {
                let name = Arc::from(name);
                dir.push(Item { name, kind: EntryKind::Dir, size: 0, modified: None, mode: 0o755, nth: None });
            }
        }
    }

    fn is_full(&self) -> bool {
        self.held > MOST_BYTES
    }

    fn item(&self, path: &Path) -> Option<&Item> {
        let dir = self.dirs.get(path.parent()?)?;
        dir.items.get(*dir.at.get(path.file_name()?)?)
    }

    /// The bytes and files at and under `path`.
    fn total(&self, path: &Path) -> (u64, u64) {
        let Some(dir) = self.dirs.get(path) else { return (self.item(path).map_or(0, |i| i.size), 1) };
        dir.items.iter().map(|i| self.total(&path.join(&*i.name))).fold((0, 1), |a, b| (a.0 + b.0, a.1 + b.1))
    }
}

impl Dir {
    fn push(&mut self, item: Item) {
        self.at.insert(item.name.clone(), self.items.len());
        self.items.push(item);
    }
}

impl Item {
    fn meta(&self, child_count: Option<u32>) -> Meta {
        Meta {
            size: self.size,
            modified: self.modified,
            created: None,
            accessed: None,
            mode: self.mode,
            uid: 0,
            gid: 0,
            kind: self.kind,
            child_count,
        }
    }

    fn entry(&self) -> Entry {
        let mut entry = Entry::new(&*self.name, self.kind);
        entry.set_meta(self.meta(None));
        entry
    }
}

/// Which file an index was read from. Another one at the same path is read anew.
#[derive(Clone, PartialEq)]
struct Stamp(PathBuf, u64, Option<SystemTime>);

struct Index {
    stamp: Stamp,
    tree: Mutex<Tree>,
    grown: Condvar,
    lookers: AtomicUsize,
}

static OPEN: Mutex<VecDeque<Arc<Index>>> = Mutex::new(VecDeque::new());

/// Holds an index in use: one without a looker stops being read.
struct Looking(Arc<Index>);

impl Drop for Looking {
    fn drop(&mut self) {
        self.0.lookers.fetch_sub(1, Ordering::SeqCst);
    }
}

fn open_list() -> MutexGuard<'static, VecDeque<Arc<Index>>> {
    OPEN.lock().unwrap_or_else(PoisonError::into_inner)
}

fn stamp(archive: &Path) -> Result<Stamp, String> {
    let meta = std::fs::metadata(archive).map_err(|e| read::io_text(&e))?;
    Ok(Stamp(archive.to_path_buf(), meta.len(), meta.modified().ok()))
}

impl Index {
    /// The index of `archive`, being read already or from now on by a thread of its own.
    fn open(archive: &Path) -> Result<Looking, String> {
        let stamp = stamp(archive)?;
        let format = Format::of(&archive.to_string_lossy()).ok_or(trove_i18n::text(read::BROKEN))?;
        let mut open = open_list();
        if let Some(i) = open.iter().position(|index| index.stamp == stamp)
            && let Some(index) = open.remove(i)
        {
            index.lookers.fetch_add(1, Ordering::SeqCst);
            open.push_back(index.clone());
            return Ok(Looking(index));
        }
        open.retain(|index| index.stamp.0 != stamp.0);
        while open.len() >= KEPT {
            open.pop_front();
        }
        let (tree, grown) = Default::default();
        let index = Arc::new(Self { stamp, tree, grown, lookers: AtomicUsize::new(1) });
        index.tree().make_dir(Path::new(""));
        let looking = Looking(index.clone());
        open.push_back(index.clone());
        drop(open);
        let reader = std::thread::Builder::new().name("trove-archive".into());
        reader.spawn(move || index.read(format)).map_err(|e| e.to_string())?;
        Ok(looking)
    }

    /// The index of `archive` if it is in memory and whole.
    fn read_already(archive: &Path) -> Option<Looking> {
        let stamp = stamp(archive).ok()?;
        let index = open_list().iter().find(|index| index.stamp == stamp).cloned()?;
        index.lookers.fetch_add(1, Ordering::SeqCst);
        let looking = Looking(index);
        let whole = matches!(looking.0.tree().done, Some(Ok(())));
        whole.then_some(looking)
    }

    fn tree(&self) -> MutexGuard<'_, Tree> {
        self.tree.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn read(self: Arc<Self>, format: Format) {
        let alive = self.clone().alive();
        let mut lot: Vec<Record> = Vec::with_capacity(FIRST);
        let (mut limit, mut next, mut began) = (1, FIRST, Instant::now());
        let result = read::records(&self.stamp.0, format, &alive, &mut |record| {
            lot.push(record);
            if lot.len() >= limit || began.elapsed() >= FLUSH_AFTER {
                self.grow(&mut lot);
                (limit, next, began) = (next, LOT, Instant::now());
            }
        });
        self.grow(&mut lot);
        if result.is_err() || self.tree().is_full() {
            // A failed or abandoned read is tried again the next time.
            open_list().retain(|index| !Arc::ptr_eq(index, &self));
        }
        let mut tree = self.tree();
        let result = result.map_err(|why| trove_i18n::text(&why).to_owned());
        tree.done = Some(if tree.is_full() { Err(trove_i18n::text(read::TOO_MANY).to_owned()) } else { result });
        drop(tree);
        self.grown.notify_all();
    }

    fn alive(self: Arc<Self>) -> Alive {
        let alone_since: Mutex<Option<Instant>> = Mutex::new(None);
        Arc::new(move || {
            let mut since = alone_since.lock().unwrap_or_else(PoisonError::into_inner);
            if self.lookers.load(Ordering::SeqCst) > 0 {
                *since = None;
                return true;
            }
            since.get_or_insert_with(Instant::now).elapsed() < LINGER
        })
    }

    fn grow(&self, lot: &mut Vec<Record>) {
        let mut tree = self.tree();
        let full = tree.is_full();
        lot.drain(..).filter(|_| !full).for_each(|record| tree.add(record));
        drop(tree);
        self.grown.notify_all();
    }
}

/// What an archive says of an entry.
pub struct Held {
    pub meta: Meta,
    /// The bytes of the file, or of everything in the folder.
    pub bytes: u64,
}

/// What the archive that holds `path` says of it, once it has been read whole.
pub fn held(path: &Path) -> Option<Held> {
    let (archive, inner) = resolve(path)?;
    let looking = Index::read_already(&archive)?;
    let tree = looking.0.tree();
    let item = tree.item(&inner)?;
    let count = tree.dirs.get(&inner).and_then(|d| u32::try_from(d.items.len()).ok());
    Some(Held { meta: item.meta(count), bytes: tree.total(&inner).0 })
}

/// The names of the folders in `dir`, itself an archive or a folder in one that has been read.
pub fn folders(dir: &Path) -> Option<Vec<String>> {
    let (archive, inner) = resolve(dir)?;
    let looking = Index::read_already(&archive)?;
    let tree = looking.0.tree();
    let folders = tree.dirs.get(&inner)?.items.iter().filter(|i| i.kind == EntryKind::Dir);
    Some(folders.map(|i| i.name.to_string_lossy().into_owned()).collect())
}

/// Lists `dir` into `sink` when it is an archive or a folder in one, and says whether it was.
pub fn list(dir: &Path, sink: &Sink) -> bool {
    let Some((archive, inner)) = resolve(dir) else { return false };
    if let Err(e) = list_entries(&archive, &inner, sink) {
        sink.send(ListEvent::Error(e));
    }
    true
}

fn list_entries(archive: &Path, inner: &Path, sink: &Sink) -> Result<(), ListError> {
    let looking = Index::open(archive).map_err(ListError::Archive)?;
    let index = &*looking.0;
    let mut sent = 0;
    loop {
        let mut tree = index.tree();
        while tree.done.is_none() && tree.dirs.get(inner).is_none_or(|d| d.items.len() == sent) {
            // The wait ends now and then for a tab that has moved on.
            tree = index.grown.wait_timeout(tree, Duration::from_millis(100)).unwrap_or_else(PoisonError::into_inner).0;
            if sink.cancelled() {
                return Ok(());
            }
        }
        let fresh = tree.dirs.get(inner).map(|d| &d.items[sent..]).unwrap_or_default();
        let lot: Vec<Entry> = fresh.iter().take(LOT).map(Item::entry).collect();
        if lot.is_empty() {
            break;
        }
        drop(tree);
        sent += lot.len();
        if !sink.send(ListEvent::Entries(lot)) {
            return Ok(());
        }
    }
    let tree = index.tree();
    if let Some(Err(why)) = &tree.done {
        return Err(ListError::Archive(why.clone()));
    }
    let Some(dir) = tree.dirs.get(inner) else {
        return Err(if tree.item(inner).is_some() { ListError::NotADirectory } else { ListError::NotFound });
    };
    // What a later record changed about an earlier one, and how much each folder holds.
    let metas: Vec<_> = dir
        .items
        .iter()
        .map(|item| {
            let held = (item.kind == EntryKind::Dir).then(|| tree.dirs.get(&inner.join(&*item.name))).flatten();
            let count = held.and_then(|d| u32::try_from(d.items.len()).ok());
            (trove_fs::EntryId::of(&item.name), item.meta(count))
        })
        .collect();
    drop(tree);
    if sink.send(ListEvent::Listed { total: sent }) {
        for lot in metas.chunks(LOT) {
            sink.send(ListEvent::Meta(lot.to_vec()));
        }
        sink.send(ListEvent::Complete);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_full_tree_takes_no_more_folders() {
        let file =
            |path: &str| Record { path: path.into(), kind: Kind::File, size: 1, modified: None, mode: None, nth: 0 };
        let mut tree = Tree::default();
        tree.add(file("a/b/one"));
        assert_eq!((tree.dirs.len(), tree.total(Path::new("a"))), (3, (1, 3)));
        tree.held = MOST_BYTES;
        tree.add(file("c/d/two"));
        assert!(tree.is_full());
        assert_eq!(tree.dirs.len(), 3);
    }
}
