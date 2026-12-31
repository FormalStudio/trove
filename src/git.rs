//! Git states of the folders a tab shows. One thread per folder waits for something to change
//! there, and outside a repository all it does is look for `.git`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use nd::prelude::*;
use notify::{RecommendedWatcher, RecursiveMode, Watcher as _};
use trove_fs::EntryId;
use trove_ops::git::{Report, Status, Stop};

use crate::pump::pump;
use crate::tab::Tab;

/// Changes that come this close together are read once.
const REST: Duration = Duration::from_millis(300);
/// The share of the time a repository that never rests may keep `git` running: one part in five.
const REST_PER_READ: u32 = 4;

/// With more rows changed than this, every row is redrawn: only the ones in view cost anything.
const REDRAWN_ONE_BY_ONE: usize = 1000;

/// Whether folders are read at all. The demo's own files are not, wherever its fixture is.
#[derive(Clone, Copy, Debug)]
pub struct Config {
    pub on: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self { on: !crate::env::get().demo }
    }
}

struct Answer {
    dir: Arc<Path>,
    report: Option<Arc<Report>>,
    /// The items it changes, or `None` for every row.
    changed: Option<Vec<PathBuf>>,
}

struct Followed {
    stop: Arc<Stop>,
    poke: flume::Sender<()>,
    answers: flume::Receiver<Answer>,
    report: Option<Arc<Report>>,
}

impl Drop for Followed {
    fn drop(&mut self) {
        self.stop.stop();
    }
}

/// The folders of one tab, by path.
#[derive(Default)]
pub struct Folders(HashMap<PathBuf, Followed>);

impl Folders {
    /// The state of the item at `path`, once its folder has been read.
    pub fn status(&self, path: &Path) -> Option<Status> {
        self.report(path.parent()?)?.of(path.file_name()?)
    }

    pub fn branch(&self, dir: &Path) -> Option<&str> {
        self.report(dir).map(|r| r.branch.as_str()).filter(|b| !b.is_empty())
    }

    fn report(&self, dir: &Path) -> Option<&Report> {
        self.0.get(dir)?.report.as_deref()
    }

    /// Stops reading the folders `keeps` does not name.
    pub fn retain(&mut self, keeps: impl Fn(&Path) -> bool) {
        self.0.retain(|dir, _| keeps(dir));
    }

    /// Something changed in `dir`.
    pub fn changed(&self, dir: &Path) {
        if let Some(followed) = self.0.get(dir) {
            // One waiting already covers this one.
            let _ = followed.poke.try_send(());
        }
    }

    /// Starts reading `dir`, whose names are listed.
    pub fn follow(&mut self, dir: &Path, cx: &mut Context<Tab>) {
        if self.0.contains_key(dir)
            || trove_ops::browse::archive_of(dir).is_some()
            || !cx.try_global::<Config>().copied().unwrap_or_default().on
        {
            return;
        }
        let (poke, poked) = flume::bounded(1);
        let (tx, answers) = flume::unbounded();
        let stop = Arc::new(Stop::default());
        let (flag, at, index) = (stop.clone(), Arc::<Path>::from(dir), poke.downgrade());
        let thread =
            std::thread::Builder::new().name("trove-git".into()).spawn(move || read(&at, &poked, &index, &flag, &tx));
        if thread.is_err() {
            return;
        }
        let left = stop.clone();
        pump(answers.clone(), cx.weak_entity(), move |tab, answers, cx| {
            // What it changes is counted from its own last answer, not from another reader's.
            if left.stopped() {
                return false;
            }
            for answer in answers {
                arrived(tab, answer, cx);
            }
            true
        });
        self.0.insert(dir.to_path_buf(), Followed { stop, poke, answers, report: None });
    }
}

/// Reads the folder, and again after each change, until its `poke` is dropped.
fn read(
    dir: &Arc<Path>,
    poked: &flume::Receiver<()>,
    poke: &flume::WeakSender<()>,
    stop: &Stop,
    tx: &flume::Sender<Answer>,
) {
    let mut last: Option<Arc<Report>> = None;
    let mut index: Option<(PathBuf, Option<RecommendedWatcher>)> = None;
    loop {
        // nd-allow(clock-in-ui): on the folder's own thread, which has no executor
        let began = Instant::now();
        let place = trove_ops::git::place(dir);
        let git_dir = place.as_ref().map(|p| p.git_dir.clone());
        if index.as_ref().map(|(at, _)| at) != git_dir.as_ref() {
            index = git_dir.map(|at| (at.clone(), watch_index(&at, poke.clone())));
        }
        let report = place.and_then(|p| trove_ops::git::status(&p, stop));
        if stop.stopped() {
            return;
        }
        // The old one is let go after the wait below, so that the UI thread is not the one to free it.
        let mut _old = None;
        if report.as_ref() != last.as_deref() {
            let report = report.map(Arc::new);
            let changed = changes(dir, last.as_deref(), report.as_deref());
            _old = std::mem::replace(&mut last, report.clone());
            if tx.send(Answer { dir: dir.clone(), report, changed }).is_err() {
                return;
            }
        }
        let rest = REST.max(began.elapsed() * REST_PER_READ);
        if poked.recv().is_err() {
            return;
        }
        // nd-allow(clock-in-ui): as above
        let end = Instant::now() + rest;
        loop {
            // nd-allow(clock-in-ui): as above
            match poked.recv_timeout(end.saturating_duration_since(Instant::now())) {
                Ok(()) => {}
                Err(flume::RecvTimeoutError::Timeout) => break,
                Err(flume::RecvTimeoutError::Disconnected) => return,
            }
        }
    }
}

/// Tells of `git add`, a commit and a switch of branch, which change no file in the folder.
fn watch_index(git_dir: &Path, poke: flume::WeakSender<()>) -> Option<RecommendedWatcher> {
    if trove_fs::is_network_path(git_dir, &crate::env::volumes()) {
        return None;
    }
    let mut watcher = notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
        // Reading the index counts as an access, and each status read does.
        let Some(event) = event.ok().filter(|e| !e.kind.is_access()) else { return };
        let ours = |p: &PathBuf| p.file_name().is_some_and(|n| n == "index" || n == "HEAD");
        if (event.need_rescan() || event.paths.iter().any(ours))
            && let Some(poke) = poke.upgrade()
        {
            let _ = poke.try_send(());
        }
    })
    .ok()?;
    watcher.watch(git_dir, RecursiveMode::NonRecursive).ok()?;
    Some(watcher)
}

/// The items in `dir` whose state differs, or `None` when that is every row or too many.
fn changes(dir: &Path, old: Option<&Report>, new: Option<&Report>) -> Option<Vec<PathBuf>> {
    let none = Report::default();
    let (old, new) = (old.unwrap_or(&none), new.unwrap_or(&none));
    if old.rest != new.rest {
        return None;
    }
    let added = new.names.keys().filter(|n| !old.names.contains_key(*n));
    let differ = old.names.keys().chain(added).filter(|n| old.of(n) != new.of(n));
    let paths: Vec<PathBuf> = differ.take(REDRAWN_ONE_BY_ONE + 1).map(|n| dir.join(n)).collect();
    (paths.len() <= REDRAWN_ONE_BY_ONE).then_some(paths)
}

/// Keeps what was read about a folder and redraws the rows it changes.
fn arrived(tab: &mut Tab, Answer { dir, report, changed }: Answer, cx: &mut Context<Tab>) {
    let Some(followed) = tab.extras.git.0.get_mut(&*dir) else { return };
    followed.report = report;
    match changed {
        Some(paths) => tab.redraw_paths(&paths, cx),
        None => tab.redraw_rows(cx),
    }
    // The branch in the status bar.
    cx.notify();
}

impl Tab {
    /// Starts on the folders whose names are listed and drops the ones no longer shown.
    pub(crate) fn follow_git(&mut self, cx: &mut Context<Self>) {
        let current = self.location().dir().map(Path::to_path_buf);
        let columns = &self.extras.columns;
        self.extras.git.retain(|dir| current.as_deref() == Some(dir) || columns.has(dir));
        let mut listed = self.extras.columns.listed();
        listed.extend(current.filter(|_| self.load_state().is_listed()));
        for dir in listed {
            self.extras.git.follow(&dir, cx);
        }
    }

    /// Redraws the rows of these items, in the tab's folder and in the columns beside it.
    pub(crate) fn redraw_paths(&mut self, paths: &[PathBuf], cx: &mut Context<Self>) {
        self.extras.columns.redraw_paths(paths, cx);
        let ids: Vec<EntryId> = paths.iter().filter_map(|p| self.id_of_path(p)).collect();
        if !ids.is_empty() {
            self.bump_ids(&ids, cx);
        }
    }

    /// Waits for what `git` says about each folder: the host's pump, for tests.
    pub fn drain_git(&mut self, timeout: Duration, cx: &mut Context<Self>) {
        let answers: Vec<_> = self.extras.git.0.values().map(|f| f.answers.clone()).collect();
        for rx in answers {
            if let Ok(answer) = rx.recv_timeout(timeout) {
                arrived(self, answer, cx);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reader_tells_which_rows_change_up_to_a_limit() {
        let report = |modified: usize, count: usize| Report {
            names: (0..count)
                .map(|n| (n.to_string().into(), if n < modified { Status::Modified } else { Status::Staged }))
                .collect(),
            ..Report::default()
        };
        let dir = Path::new("/work");
        let (old, one) = (report(0, 5000), report(1, 5000));
        assert_eq!(changes(dir, Some(&old), Some(&one)), Some(vec![dir.join("0")]));
        assert_eq!(changes(dir, None, Some(&report(0, 1))), Some(vec![dir.join("0")]));
        assert_eq!(changes(dir, Some(&report(0, 1)), None), Some(vec![dir.join("0")]));
        assert_eq!(changes(dir, Some(&old), Some(&report(REDRAWN_ONE_BY_ONE + 1, 5000))), None);
        let ignored = Report { rest: Some(Status::Ignored), ..old.clone() };
        assert_eq!(changes(dir, Some(&old), Some(&ignored)), None);
    }
}
