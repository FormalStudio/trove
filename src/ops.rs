//! The app's one `Ops`: operations go in through [`submit`], their events come back on the main
//! thread into [`Jobs`], which keeps what the status bar shows, opens the conflict sheet, reports
//! failures and hands each finished job's results to the tab that shows their folder.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;
use trove_i18n::{tr, tr_n};

use nd::core::WindowId;
use nd::prelude::*;
use trove_ops::convert::Format;
use trove_ops::{Config, JobId, Op, OpEvent, Ops, ResolutionChoice, TrashConfig};

use crate::pump::{live, pump};
use crate::tab::Tab;

/// How long a finished job stays in the status bar.
const LINGER: Duration = Duration::from_millis(1500);

struct Hub {
    ops: Rc<Ops>,
    jobs: Entity<Jobs>,
    clip: Entity<Clip>,
}

/// Starts the app's `Ops`, once. In the demo every trash is the fixture's own.
pub fn init(cx: &mut App) {
    if cx.has_global::<Hub>() {
        return;
    }
    let env = crate::env::get();
    let mut trash = TrashConfig::from_env();
    if env.demo {
        if let Some(share) = env.trash.parent().and_then(Path::parent) {
            trash.data_home = share.to_path_buf();
        }
        trash.mounts = Some(Vec::new());
        trash.native = false;
    }
    let (ops, rx) = Ops::with_config(Config { trash });
    let jobs = cx.new(|_| Jobs::new(rx.clone()));
    pump(rx, jobs.downgrade(), |jobs: &mut Jobs, batch, cx| {
        jobs.apply(batch, cx);
        true
    });
    let clip = cx.new(|_| Clip::default());
    cx.set_global(Hub { ops: Rc::new(ops), jobs, clip });
    warm_open_with();
    crate::templates::refresh(cx);
}

fn hub(cx: &App) -> &Hub {
    cx.global::<Hub>()
}

pub fn jobs(cx: &App) -> Entity<Jobs> {
    hub(cx).jobs.clone()
}

pub fn clip(cx: &App) -> Entity<Clip> {
    hub(cx).clip.clone()
}

/// Who asked: the window that shows the job's sheet and messages, and the tab that selects
/// what it made.
#[derive(Clone)]
pub struct Origin {
    pub window: WindowId,
    pub tab: Option<WeakEntity<Tab>>,
}

pub fn submit(cx: &mut App, origin: Origin, op: Op) -> JobId {
    let ops = hub(cx).ops.clone();
    let job = ops.submit(op.clone());
    hub(cx).jobs.clone().update(cx, |j, cx| {
        j.track(job, origin, Some(op));
        cx.notify();
    });
    job
}

/// Keeps the answer to a drop until its action is handled.
pub fn offer(cx: &mut App, answer: DropAnswer) -> u64 {
    hub(cx).jobs.clone().update(cx, |j, _| {
        j.next_offer += 1;
        j.offers.insert(j.next_offer, answer);
        j.next_offer
    })
}

pub fn take_offer(cx: &mut App, offer: u64) -> Option<DropAnswer> {
    hub(cx).jobs.clone().update(cx, |j, _| j.offers.remove(&offer))
}

/// Tells the app that dropped `job`'s files that they were taken, once `job` took every one.
pub fn answer_when_done(cx: &mut App, job: JobId, answer: Option<DropAnswer>) {
    hub(cx).jobs.clone().update(cx, |j, _| {
        if let Some(tracked) = j.tracked.get_mut(&job) {
            tracked.answer = answer;
        }
    });
}

/// Shows a message in `window`.
pub fn notify(cx: &mut App, window: WindowId, title: String) {
    hub(cx).jobs.clone().update(cx, |j, cx| {
        j.notify_window(window, title);
        cx.notify();
    });
}

/// Says in `window` how many things a drop left where they were.
pub fn notify_left_out(cx: &mut App, window: WindowId, count: usize) {
    if count > 0 {
        notify(
            cx,
            window,
            tr_n!(count, "{count} item was left out of the drop", "{count} items were left out of the drop"),
        );
    }
}

pub fn undo(cx: &mut App, origin: Origin) -> Option<JobId> {
    let job = hub(cx).ops.clone().undo()?;
    hub(cx).jobs.clone().update(cx, |j, cx| {
        j.track(job, origin, None);
        cx.notify();
    });
    Some(job)
}

pub fn redo(cx: &mut App, origin: Origin) -> Option<JobId> {
    let job = hub(cx).ops.clone().redo()?;
    hub(cx).jobs.clone().update(cx, |j, cx| {
        j.track(job, origin, None);
        cx.notify();
    });
    Some(job)
}

/// Cancels a running job, or removes a waiting one from the queue.
pub fn cancel(cx: &mut App, job: JobId) {
    if hub(cx).ops.cancel(job) {
        hub(cx).jobs.clone().update(cx, |j, cx| {
            j.rows.retain(|r| r.id != job);
            cx.notify();
        });
    }
}

pub fn resolve(cx: &App, job: JobId, choice: ResolutionChoice) {
    hub(cx).ops.resolve(job, choice);
}

/// One line of the status bar's jobs area.
#[derive(Clone, Debug, PartialEq)]
pub struct JobRow {
    pub id: JobId,
    pub title: String,
    pub done_bytes: u64,
    pub total_bytes: u64,
    pub done_files: u64,
    pub total_files: u64,
    pub finished: bool,
    /// Behind another job, not started yet.
    pub waiting: bool,
}

impl JobRow {
    fn new(id: JobId, title: String, waiting: bool) -> Self {
        Self { id, title, done_bytes: 0, total_bytes: 0, done_files: 0, total_files: 0, finished: false, waiting }
    }
}

/// A conflict waiting for the user.
#[derive(Clone, Debug, PartialEq)]
pub struct Ask {
    pub job: JobId,
    pub source: PathBuf,
    pub existing: PathBuf,
}

/// A message for one window's toast overlay.
#[derive(Clone, Debug, PartialEq)]
pub struct Notice {
    pub window: WindowId,
    pub id: SharedString,
    pub title: String,
}

struct Tracked {
    origin: Origin,
    op: Option<Op>,
    answer: Option<DropAnswer>,
}

pub struct Jobs {
    rx: flume::Receiver<OpEvent>,
    rows: Vec<JobRow>,
    tracked: HashMap<JobId, Tracked>,
    open: HashSet<JobId>,
    asks: VecDeque<Ask>,
    sheet: Option<(JobId, WindowId)>,
    notices: Vec<Notice>,
    next_notice: u64,
    offers: HashMap<u64, DropAnswer>,
    next_offer: u64,
    tabs: Vec<WeakEntity<Tab>>,
    /// Every event seen, for tests.
    seen: Vec<OpEvent>,
}

impl Jobs {
    fn new(rx: flume::Receiver<OpEvent>) -> Self {
        Self {
            rx,
            rows: Vec::new(),
            tracked: HashMap::new(),
            open: HashSet::new(),
            asks: VecDeque::new(),
            sheet: None,
            notices: Vec::new(),
            next_notice: 0,
            offers: HashMap::new(),
            next_offer: 0,
            tabs: Vec::new(),
            seen: Vec::new(),
        }
    }

    pub fn rows(&self) -> &[JobRow] {
        &self.rows
    }

    pub fn notices(&self) -> &[Notice] {
        &self.notices
    }

    pub fn asking(&self) -> Option<&Ask> {
        self.asks.front()
    }

    pub fn seen(&self) -> &[OpEvent] {
        &self.seen
    }

    pub fn is_idle(&self) -> bool {
        self.open.is_empty()
    }

    /// A tab that wants to hear what jobs made.
    pub fn register(&mut self, tab: WeakEntity<Tab>) {
        self.tabs.retain(|t| t.upgrade().is_some());
        self.tabs.push(tab);
    }

    fn track(&mut self, job: JobId, origin: Origin, op: Option<Op>) {
        if !self.open.is_empty() {
            let title = match &op {
                Some(op) => trove_ops::op_title(op),
                None => tr!("Undo or redo").to_owned(),
            };
            self.rows.push(JobRow::new(job, title, true));
        }
        self.open.insert(job);
        self.tracked.insert(job, Tracked { origin, op, answer: None });
    }

    pub fn dismiss_notice(&mut self, id: &str, cx: &mut Context<Self>) {
        self.notices.retain(|n| n.id.as_ref() != id);
        cx.notify();
    }

    fn notify_window(&mut self, window: WindowId, title: String) {
        self.next_notice += 1;
        self.notices.push(Notice { window, id: format!("notice-{}", self.next_notice).into(), title });
    }

    /// Applies everything sent until every job submitted so far has ended or one waits on a
    /// conflict, waiting up to `timeout`: the host's pump, for tier 1 tests.
    /// Returns whether anything was applied.
    pub fn drain(&mut self, timeout: Duration, cx: &mut Context<Self>) -> bool {
        // nd-allow(clock-in-ui): a test drain's deadline, run with no executor
        let deadline = std::time::Instant::now() + timeout;
        let mut moved = false;
        loop {
            let mut batch: Vec<OpEvent> = self.rx.try_iter().collect();
            if batch.is_empty() {
                if self.open.is_empty() || !self.asks.is_empty() {
                    return moved;
                }
                // nd-allow(clock-in-ui): as above
                let left = deadline.saturating_duration_since(std::time::Instant::now());
                match self.rx.recv_timeout(left) {
                    Ok(e) => batch.push(e),
                    Err(_) => return moved,
                }
            }
            moved = true;
            self.apply(batch, cx);
        }
    }

    fn apply(&mut self, batch: Vec<OpEvent>, cx: &mut Context<Self>) {
        for event in batch {
            self.seen.push(event.clone());
            match event {
                OpEvent::Started { job, title } => {
                    let at = self.rows.iter().position(|r| r.id == job);
                    match at {
                        _ if !self.shows(job) => self.rows.retain(|r| r.id != job),
                        Some(at) => self.rows[at] = JobRow::new(job, title, false),
                        None => self.rows.push(JobRow::new(job, title, false)),
                    }
                }
                OpEvent::Progress { job, done_bytes, total_bytes, done_files, total_files, .. } => {
                    if let Some(row) = self.rows.iter_mut().find(|r| r.id == job) {
                        row.done_bytes = done_bytes;
                        row.total_bytes = total_bytes;
                        row.done_files = done_files;
                        row.total_files = total_files;
                    }
                }
                OpEvent::Conflict { job, source, existing } => {
                    self.asks.push_back(Ask { job, source, existing });
                    self.ask_next(cx);
                }
                OpEvent::Finished { job, created } => {
                    self.end(job, cx);
                    // An undo or redo has no op here and may have put tags back.
                    if matches!(self.tracked.get(&job).map(|t| &t.op), Some(Some(Op::SetMarks { .. }) | None)) {
                        for tab in &self.tabs {
                            let _ = tab.update(cx, |t, cx| t.reread_marks(cx));
                        }
                    }
                    if let Some(row) = self.rows.iter_mut().find(|r| r.id == job) {
                        row.finished = true;
                        row.done_files = row.total_files;
                        row.done_bytes = row.total_bytes;
                        let me = cx.weak_entity();
                        pump(after(LINGER), me, move |this: &mut Jobs, _, cx| {
                            this.rows.retain(|r| r.id != job);
                            cx.notify();
                            false
                        });
                    }
                    self.deliver(job, &created, cx);
                    if let Some(Tracked { op: Some(op), answer: Some(answer), .. }) = self.tracked.remove(&job) {
                        // One left out over a conflict is not among those created, and one that was
                        // there already is as it was.
                        let whole = match &op {
                            Op::Move { sources, .. } => {
                                created.len() == sources.len() && !created.iter().any(|c| sources.contains(c))
                            }
                            _ => true,
                        };
                        if whole {
                            answer.taken();
                        }
                    }
                }
                OpEvent::Failed { job, error } => {
                    self.end(job, cx);
                    self.rows.retain(|r| r.id != job);
                    self.failed(job, error, cx);
                    self.tracked.remove(&job);
                }
                OpEvent::Cancelled { job } => {
                    self.end(job, cx);
                    self.rows.retain(|r| r.id != job);
                    if let Some(tab) = self.rename_tab(job) {
                        let _ = tab.update(cx, |t, cx| t.rename_ended(job, cx));
                    }
                    self.tracked.remove(&job);
                }
            }
        }
        cx.notify();
    }

    /// Quick jobs (a rename, a new folder) never show in the status bar.
    fn shows(&self, job: JobId) -> bool {
        !matches!(
            self.tracked.get(&job).and_then(|t| t.op.as_ref()),
            Some(
                Op::Rename { .. }
                    | Op::RenameMany { .. }
                    | Op::SetPermissions { .. }
                    | Op::SetMarks { .. }
                    | Op::NewFolder { .. }
                    | Op::NewFile { .. }
                    | Op::NewFileWith { .. }
                    | Op::NewFromTemplate { .. }
            )
        )
    }

    fn end(&mut self, job: JobId, cx: &mut Context<Self>) {
        self.open.remove(&job);
        let before = self.asks.len();
        self.asks.retain(|a| a.job != job);
        if self.sheet.is_some_and(|(j, _)| j == job) {
            self.close_sheet(cx);
        }
        if self.asks.len() != before {
            self.ask_next(cx);
        }
    }

    fn rename_tab(&self, job: JobId) -> Option<WeakEntity<Tab>> {
        let t = self.tracked.get(&job)?;
        matches!(t.op, Some(Op::Rename { .. })).then(|| t.origin.tab.clone()).flatten()
    }

    /// Selects what `job` made in the tab that asked when it shows their folder, else in every
    /// tab that does. A new folder or file also starts its rename.
    fn deliver(&mut self, job: JobId, created: &[PathBuf], cx: &mut Context<Self>) {
        let tracked = self.tracked.get(&job);
        let origin_tab = tracked.and_then(|t| t.origin.tab.clone());
        let rename = matches!(
            tracked.and_then(|t| t.op.as_ref()),
            Some(Op::NewFolder { .. } | Op::NewFile { .. } | Op::NewFileWith { .. } | Op::NewFromTemplate { .. })
        );
        if let Some(tab) = self.rename_tab(job) {
            let _ = tab.update(cx, |t, cx| t.rename_ended(job, cx));
        }
        if created.is_empty() {
            return;
        }
        let Some(dir) = created[0].parent().map(Path::to_path_buf) else { return };
        let shows = |tab: &WeakEntity<Tab>, cx: &App| {
            tab.upgrade().is_some_and(|t| t.read(cx).location().dir() == Some(dir.as_path()))
        };
        let targets: Vec<WeakEntity<Tab>> = match origin_tab.filter(|t| shows(t, cx)) {
            Some(t) => vec![t],
            None => self.tabs.iter().filter(|t| shows(t, cx)).cloned().collect(),
        };
        let paths: Vec<PathBuf> = created.iter().filter(|p| p.parent() == Some(dir.as_path())).cloned().collect();
        for tab in targets {
            let paths = paths.clone();
            let _ = tab.update(cx, |t, cx| t.select_created(paths, rename, cx));
        }
    }

    fn failed(&mut self, job: JobId, error: String, cx: &mut Context<Self>) {
        let Some(tracked) = self.tracked.get(&job) else { return };
        let window = tracked.origin.window;
        if let Some(tab) = self.rename_tab(job) {
            let _ = tab.update(cx, |t, cx| t.rename_failed(job, error, cx));
            return;
        }
        if let Some(Op::Trash { paths }) = &tracked.op
            && error.starts_with(trove_ops::trash::NO_VOLUME_TRASH)
        {
            let (paths, origin) = (paths.clone(), tracked.origin.clone());
            offer_delete(cx, origin, paths);
            return;
        }
        let what = match &tracked.op {
            Some(op) => verb(op),
            None => tr!("Could not undo"),
        };
        let error = shown_error(error);
        self.notify_window(window, tr!("{what}: {error}", what = what, error = error));
    }

    fn ask_next(&mut self, cx: &mut Context<Self>) {
        if self.sheet.is_some() {
            return;
        }
        let Some(ask) = self.asks.front().cloned() else { return };
        let Some(window) = self.tracked.get(&ask.job).map(|t| t.origin.window) else { return };
        let job = ask.job;
        let sheet = crate::conflict::open(cx, window, ask);
        self.sheet = Some((job, sheet.id()));
    }

    fn close_sheet(&mut self, cx: &mut Context<Self>) {
        if let Some((_, window)) = self.sheet.take() {
            cx.close_window(window);
        }
    }

    /// The sheet's answer: passes it on and shows the next conflict, if any.
    pub fn answer(&mut self, choice: ResolutionChoice, cx: &mut Context<Self>) {
        let Some(ask) = self.asks.pop_front() else { return };
        resolve(cx, ask.job, choice);
        if choice.apply_to_all || choice.resolution == trove_ops::Resolution::Cancel {
            self.asks.retain(|a| a.job != ask.job);
        }
        self.close_sheet(cx);
        self.ask_next(cx);
        cx.notify();
    }
}

/// A failed job's error as it is shown. The one about a missing Trash stays English in the event,
/// where it is matched.
pub fn shown_error(error: String) -> String {
    match error.strip_prefix(trove_ops::trash::NO_VOLUME_TRASH) {
        Some(rest) => format!("{}{rest}", trove_i18n::text(trove_ops::trash::NO_VOLUME_TRASH)),
        None => error,
    }
}

/// "Could not copy", for a failure message.
fn verb(op: &Op) -> &'static str {
    match op {
        Op::Copy { .. } | Op::Duplicate { .. } => tr!("Could not copy"),
        Op::MakeLink { .. } => tr!("Could not make a link"),
        Op::Move { .. } => tr!("Could not move"),
        Op::Trash { .. } => tr!("Could not move to Trash"),
        Op::Delete { .. } => tr!("Could not delete"),
        Op::Rename { .. } | Op::RenameMany { .. } => tr!("Could not rename"),
        Op::SetPermissions { .. } => tr!("Could not change permissions"),
        Op::SetMarks { .. } => tr!("Could not save the tags"),
        Op::NewFolder { .. } => tr!("Could not create the folder"),
        Op::NewFile { .. } | Op::NewFileWith { .. } | Op::NewFromTemplate { .. } => tr!("Could not create the file"),
        Op::Restore { .. } => tr!("Could not restore"),
        Op::EmptyTrash => tr!("Could not empty the Trash"),
        Op::Compress { .. } => tr!("Could not compress"),
        Op::Convert { .. } => tr!("Could not convert"),
        Op::Extract { .. } => tr!("Could not extract"),
        Op::ExtractAndTrash { .. } => tr!("Could not finish extracting and moving to Trash"),
    }
}

/// Asks before something is deleted or replaced and runs `then` once `action` is chosen. Return
/// presses Cancel.
pub fn confirm(
    cx: &mut App,
    window: WindowId,
    title: impl Into<SharedString>,
    message: Option<&'static str>,
    action: &'static str,
    then: impl FnOnce(&mut App) + 'static,
) {
    // nd's `Alert::confirm` writes its Cancel in English.
    let mut alert = Alert::new(title).style(AlertStyle::Warning).destructive(action).cancel(tr!("Cancel"));
    alert.message = message.map(Into::into);
    nd::chrome::alert(cx, window, alert, move |answer, cx| {
        if answer.button() == Some(0) {
            then(cx);
        }
    });
}

/// A trash refused on a volume with no trash: asks before deleting what is still there.
fn offer_delete(cx: &mut App, origin: Origin, paths: Vec<PathBuf>) {
    let jobs = jobs(cx);
    background(
        jobs.downgrade(),
        move || paths.into_iter().filter(|p| p.symlink_metadata().is_ok()).collect::<Vec<_>>(),
        move |_: &mut Jobs, left: Vec<PathBuf>, cx| {
            if left.is_empty() {
                return;
            }
            let title = match left.as_slice() {
                [one] => tr!("\u{201c}{name}\u{201d} can\u{2019}t be moved to Trash", name = name_of(one)),
                many => tr_n!(
                    many.len(),
                    "{count} item can\u{2019}t be moved to Trash",
                    "{count} items can\u{2019}t be moved to Trash"
                ),
            };
            let message = tr!("This volume has no Trash. Delete permanently? This can\u{2019}t be undone.");
            confirm(cx, origin.window, title, Some(message), tr!("Delete permanently"), move |cx| {
                submit(cx, origin, Op::Delete { paths: left });
            });
        },
    );
}

/// "“name”" for one path, "3 items" for more.
pub fn describe(paths: &[PathBuf]) -> String {
    match paths {
        [one] => tr!("“{name}”", name = name_of(one)),
        many => crate::format::items(many.len()),
    }
}

pub fn name_of(path: &Path) -> String {
    path.file_name().map_or_else(|| path.display().to_string(), |n| n.to_string_lossy().into_owned())
}

/// The paths cut to the clipboard: drawn dimmed until they are pasted or something else is
/// copied.
#[derive(Default)]
pub struct Clip {
    cut: HashSet<PathBuf>,
}

impl Clip {
    pub fn is_cut(&self, path: &Path) -> bool {
        self.cut.contains(path)
    }

    pub fn cut(&self) -> &HashSet<PathBuf> {
        &self.cut
    }

    pub fn set_cut(&mut self, paths: impl IntoIterator<Item = PathBuf>, cx: &mut Context<Self>) {
        let cut: HashSet<PathBuf> = paths.into_iter().collect();
        if cut != self.cut {
            self.cut = cut;
            cx.notify();
        }
    }
}

/// Puts `paths` on the file clipboard, off the main thread (`wl-copy` can take a moment).
pub fn copy_to_clipboard(cx: &mut App, paths: Vec<PathBuf>, cut: bool) {
    let clip = clip(cx);
    clip.update(cx, |c, cx| c.set_cut(if cut { paths.clone() } else { Vec::new() }, cx));
    in_order(clip.downgrade(), move || trove_ops::copy_files(&paths, cut), |_: &mut Clip, (), _| {});
}

/// Reads the file clipboard off the main thread (`wl-paste`) and hands its paths to `then`,
/// which pastes them. Nothing is cut after a paste: a cut is spent once it moves, and a copy
/// on the clipboard means the cut was replaced.
pub fn read_clipboard(cx: &mut App, then: impl FnOnce(Option<(Vec<PathBuf>, bool)>, &mut App) + 'static) {
    let clip = clip(cx);
    in_order(clip.downgrade(), trove_ops::paste_files, move |c: &mut Clip, found, cx| {
        c.set_cut(Vec::new(), cx);
        if matches!(found, Some((_, true))) {
            in_order(cx.weak_entity(), trove_ops::clipboard::clear, |_: &mut Clip, (), _| {});
        }
        then(found, cx);
    });
}

/// Reads clipboard text or an image off the main thread, for a paste that found no files.
pub fn read_content(cx: &mut App, then: impl FnOnce(Option<trove_ops::clipboard::Content>, &mut App) + 'static) {
    let clip = clip(cx);
    in_order(clip.downgrade(), trove_ops::clipboard::paste_content, move |_: &mut Clip, found, cx| then(found, cx));
}

type Deferred = Box<dyn FnOnce(&mut App)>;

thread_local! {
    static DEFERRED: RefCell<Vec<Deferred>> = const { RefCell::new(Vec::new()) };
}

/// Runs `work` off the main thread and `done` with its result on `entity`. With no host
/// running (tier 1) the work runs at once and `done` waits for [`run_deferred`], so it never
/// lands inside the update that asked for it.
pub fn background<V: 'static, T: Send + 'static>(
    entity: WeakEntity<V>,
    work: impl FnOnce() -> T + Send + 'static,
    done: impl FnOnce(&mut V, T, &mut Context<V>) + 'static,
) {
    run_off_main(entity, work, done, |job| {
        let _ = std::thread::Builder::new().name("trove-work".into()).spawn(job);
    });
}

type Job = Box<dyn FnOnce() + Send>;

/// [`background`] on one worker thread shared by every call, so the work runs in the order it
/// was asked for: a paste right after a copy reads what the copy put on the clipboard, though
/// `wl-copy` takes a moment to start. Each change to the bookmarks file starts from the last one.
pub(crate) fn in_order<V: 'static, T: Send + 'static>(
    entity: WeakEntity<V>,
    work: impl FnOnce() -> T + Send + 'static,
    done: impl FnOnce(&mut V, T, &mut Context<V>) + 'static,
) {
    static QUEUE: std::sync::OnceLock<flume::Sender<Job>> = std::sync::OnceLock::new();
    let queue = QUEUE.get_or_init(|| {
        let (tx, rx) = flume::unbounded::<Job>();
        let _ = std::thread::Builder::new().name("trove-in-order".into()).spawn(move || {
            for job in rx.iter() {
                job();
            }
        });
        tx
    });
    run_off_main(entity, work, done, |job| {
        let _ = queue.send(job);
    });
}

fn run_off_main<V: 'static, T: Send + 'static>(
    entity: WeakEntity<V>,
    work: impl FnOnce() -> T + Send + 'static,
    done: impl FnOnce(&mut V, T, &mut Context<V>) + 'static,
    spawn: impl FnOnce(Job),
) {
    if !live() {
        let value = work();
        DEFERRED.with(|d| {
            d.borrow_mut().push(Box::new(move |cx: &mut App| {
                let _ = entity.update(cx, |v, cx| done(v, value, cx));
            }))
        });
        return;
    }
    let (tx, rx) = flume::bounded(1);
    spawn(Box::new(move || {
        let _ = tx.send(work());
    }));
    let done = RefCell::new(Some(done));
    pump(rx, entity, move |v: &mut V, values, cx| {
        if let (Some(done), Some(value)) = (done.borrow_mut().take(), values.into_iter().next()) {
            done(v, value, cx);
        }
        false
    });
}

/// What [`background`] queued while no host runs. Returns whether anything ran.
pub fn run_deferred(cx: &mut App) -> bool {
    let mut ran = false;
    loop {
        let batch = DEFERRED.with(|d| std::mem::take(&mut *d.borrow_mut()));
        if batch.is_empty() {
            return ran;
        }
        ran = true;
        for f in batch {
            f(cx);
        }
    }
}

/// A message once `delay` has passed, from a thread of its own.
pub fn after(delay: Duration) -> flume::Receiver<()> {
    let (tx, rx) = flume::bounded(1);
    let _ = std::thread::Builder::new().name("trove-after".into()).spawn(move || {
        let (_hold, wait) = flume::bounded::<()>(1);
        let _ = wait.recv_timeout(delay);
        let _ = tx.send(());
    });
    rx
}

// Open with.

/// How long a right click waits for the apps of its file before the menu opens without them.
const LOOKUP_LIMIT: Duration = Duration::from_millis(500);

/// Apps per MIME type, filled off the main thread before a menu that lists them opens.
#[derive(Default)]
struct Apps {
    by_mime: HashMap<String, trove_ops::Apps>,
    mime_of: HashMap<PathBuf, String>,
}

thread_local! {
    static APPS: RefCell<Apps> = RefCell::new(Apps::default());
}

/// Loads the desktop entries on a thread at start, so the first menu finds them parsed.
fn warm_open_with() {
    let _ = std::thread::Builder::new().name("trove-apps".into()).spawn(|| {
        let _ = trove_ops::open_with::registry();
    });
}

/// The apps [`look_up_menu`] last found for `path`, default first; `None` when it found out nothing.
pub fn apps_for(path: &Path) -> Option<trove_ops::Apps> {
    APPS.with(|a| {
        let a = a.borrow();
        a.mime_of.get(path).and_then(|m| a.by_mime.get(m)).cloned()
    })
}

/// The MIME type a lookup found for `path`.
pub fn mime_of(path: &Path) -> Option<String> {
    APPS.with(|a| a.borrow().mime_of.get(path).cloned())
}

/// What a menu on files lists that only the disk can tell.
#[derive(Default)]
pub struct Extra {
    pub actions: Vec<trove_ops::AppInfo>,
    pub converts: Vec<Format>,
}

/// Looks up what a menu on `paths` lists besides its own commands, off the main thread: an
/// [`Extra`], and with `apps` the apps for the first path, which [`apps_for`] then answers. Runs
/// `done`, at the latest once [`LOOKUP_LIMIT`] has passed.
pub fn look_up_menu(paths: Vec<PathBuf>, apps: bool, done: impl FnOnce(Extra, &mut App) + 'static) {
    let first = paths.first().filter(|_| apps).cloned();
    let of = first.clone();
    let dirs = crate::env::get().actions.clone();
    let work = move || {
        let apps = of.map(|of| {
            let mime = trove_ops::mime_of(&of);
            let apps = trove_ops::apps_for(&mime);
            (mime, apps)
        });
        let actions = trove_ops::custom::matching(&dirs, &paths);
        (apps, Extra { actions, converts: trove_ops::convert::formats(&paths) })
    };
    type Found = (Option<(String, trove_ops::Apps)>, Extra);
    let finish = move |found: Option<Found>, cx: &mut App| {
        let (found, extra) = found.unwrap_or_default();
        if let (Some(path), Some((mime, apps))) = (first, found) {
            APPS.with(|a| {
                let mut a = a.borrow_mut();
                a.mime_of.insert(path, mime.clone());
                a.by_mime.insert(mime, apps);
            });
        }
        done(extra, cx);
    };
    if !live() {
        let found = Some(work());
        DEFERRED.with(|d| d.borrow_mut().push(Box::new(move |cx: &mut App| finish(found, cx))));
        return;
    }
    let found = within(LOOKUP_LIMIT, work);
    nd::system::spawn(async move { found.recv_async().await.ok().flatten() }, finish);
}

/// `work`'s result from a thread of its own, or `None` first when `limit` passes before it: a
/// read of a dead mount never returns, and a panic never reports.
fn within<T: Send + 'static>(limit: Duration, work: impl FnOnce() -> T + Send + 'static) -> flume::Receiver<Option<T>> {
    let (tx, rx) = flume::bounded(2);
    let late = tx.clone();
    let _ = std::thread::Builder::new().name("trove-work".into()).spawn(move || {
        let _ = tx.send(Some(work()));
    });
    let _ = std::thread::Builder::new().name("trove-limit".into()).spawn(move || {
        let _ = after(limit).recv();
        let _ = late.send(None);
    });
    rx
}

/// The app with desktop id `id` among those known for `path`.
pub fn app_by_id(path: &Path, id: &str) -> Option<trove_ops::AppInfo> {
    APPS.with(|a| {
        let a = a.borrow();
        let mime = a.mime_of.get(path)?;
        a.by_mime.get(mime)?.list.iter().find(|app| app.id == id).cloned()
    })
}

/// Forgets the cached apps for a type after its default changed.
pub fn forget_apps(mime: &str) {
    APPS.with(|a| {
        let mut a = a.borrow_mut();
        a.by_mime.remove(mime);
        a.mime_of.retain(|_, m| m != mime);
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn work_that_never_reports_ends_at_the_limit() {
        let limit = Duration::from_millis(20);
        let patience = Duration::from_secs(10);
        let (_open, never) = flume::bounded::<()>(1);
        let hung = within(limit, move || never.recv().is_ok());
        assert_eq!(hung.recv_timeout(patience), Ok(None), "a read that never returns");
        let done = within(patience, || 7);
        assert_eq!(done.recv_timeout(patience), Ok(Some(7)), "an answer does not wait for the limit");
    }
}
