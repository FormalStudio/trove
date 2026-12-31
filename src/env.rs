//! The places the app starts from: the real home, its XDG folders, bookmarks and Recent, or
//! the demo fixture's, so tests and screenshots see the same window on every machine. Chosen
//! once at startup; everything here reads small config files only.

use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

use trove_fs::{Place, PlaceIcon, Usage, Volume, VolumeKind};

pub struct Env {
    pub home: PathBuf,
    /// The folder of trashed files themselves (`Trash/files`).
    pub trash: PathBuf,
    pub places: Vec<Place>,
    pub bookmarks: Vec<Place>,
    /// The templates folder; `None` when the user turned it off.
    pub templates: Option<PathBuf>,
    /// Where custom menu actions are declared.
    pub actions: Vec<PathBuf>,
    /// Recent's paths, fixed for the demo; `None` reads the system's list when asked.
    pub recent: Option<Vec<PathBuf>>,
    /// The demo's mounts and what each has free, inside the fixture; `None` reads the system's.
    pub volumes: Option<Vec<(Volume, Option<Usage>)>>,
    /// The demo fixture: nothing outside its root is written (no bookmarks file, no
    /// mimeapps.list, no volume trashes).
    pub demo: bool,
}

static ENV: OnceLock<Env> = OnceLock::new();

thread_local! {
    /// The UI thread's own demo. `cargo test` runs a UI thread per test, each on its fixture.
    static DEMO: Cell<Option<&'static Env>> = const { Cell::new(None) };
}

/// The environment of the UI thread that asks. Another thread takes it along from there.
pub fn get() -> &'static Env {
    DEMO.get().unwrap_or_else(|| ENV.get_or_init(system))
}

/// Uses the demo fixture rooted at `root` for the rest of this thread. Returns false when it
/// already runs on one.
pub fn use_demo(root: &Path) -> bool {
    if DEMO.get().is_some() {
        return false;
    }
    let at = |p: &str| root.join(p);
    let place = |label: &str, icon| Place { label: label.to_owned(), path: at(label), icon };
    let mut places = vec![Place { label: "Home".into(), path: root.to_path_buf(), icon: PlaceIcon::Home }];
    places.extend([
        place("Desktop", PlaceIcon::Desktop),
        place("Documents", PlaceIcon::Documents),
        place("Downloads", PlaceIcon::Downloads),
        place("Music", PlaceIcon::Music),
        place("Pictures", PlaceIcon::Pictures),
        place("Videos", PlaceIcon::Videos),
    ]);
    let env = Env {
        home: root.to_path_buf(),
        trash: at(".local/share/Trash/files"),
        places,
        bookmarks: vec![
            Place { label: "trove".into(), path: at("Projects/trove"), icon: PlaceIcon::Folder },
            Place { label: "Holiday".into(), path: at("Pictures/Holiday"), icon: PlaceIcon::Folder },
        ],
        templates: Some(at("Templates")),
        actions: vec![at(".local/share/trove/actions")],
        recent: Some(crate::demo::RECENT.iter().map(|p| at(p)).collect()),
        volumes: Some(crate::demo::volumes(root)),
        demo: true,
    };
    DEMO.set(Some(Box::leak(Box::new(env))));
    // Tests copy and paste on this thread, several at once; a running app does it on a worker.
    trove_ops::clipboard::use_backend(Box::new(trove_ops::clipboard::Unshared));
    true
}

fn system() -> Env {
    let home = std::env::home_dir().unwrap_or_else(|| PathBuf::from("/"));
    Env {
        trash: trove_fs::trash_files_dir(),
        places: trove_fs::user_dirs(),
        bookmarks: trove_fs::bookmarks(),
        templates: trove_fs::templates_dir(),
        actions: trove_ops::custom::dirs(),
        recent: None,
        volumes: None,
        demo: false,
        home,
    }
}

impl Env {
    /// Recent's paths, newest first. Reads `recently-used.xbel`, so call it off the main thread.
    pub fn recent(&self, limit: usize) -> Vec<PathBuf> {
        match &self.recent {
            Some(fixed) => fixed.iter().take(limit).cloned().collect(),
            None => trove_fs::recent(limit),
        }
    }
}

/// The mounted volumes: the demo's fixed set, else the system's from procfs.
pub fn volumes() -> Vec<Volume> {
    match &get().volumes {
        Some(fixed) => fixed.iter().map(|(v, _)| v.clone()).collect(),
        None => trove_fs::volumes(),
    }
}

/// Mount changes as they happen; the demo's set never changes.
pub fn watch_volumes() -> Option<flume::Receiver<Vec<Volume>>> {
    get().volumes.is_none().then(trove_fs::watch_volumes)
}

/// What the volume holding `path` has free: the demo answers from its fixed set at once (the
/// deepest volume holding the path, else the first), anything else asks statvfs off the main
/// thread.
pub fn usage(path: PathBuf, timeout: Duration) -> flume::Receiver<Option<Usage>> {
    let Some(fixed) = &get().volumes else { return trove_fs::usage(path, timeout) };
    let found = fixed
        .iter()
        .filter(|(v, _)| path.starts_with(&v.mount_point))
        .max_by_key(|(v, _)| v.mount_point.components().count())
        .or_else(|| fixed.first())
        .and_then(|(_, u)| *u);
    let (tx, rx) = flume::bounded(1);
    let _ = tx.send(found);
    rx
}

/// Whether `kind` is a disk of this computer or one plugged into it, rather than a share.
pub fn is_device(kind: VolumeKind) -> bool {
    matches!(kind, VolumeKind::Root | VolumeKind::Internal | VolumeKind::Removable | VolumeKind::Phone)
}
