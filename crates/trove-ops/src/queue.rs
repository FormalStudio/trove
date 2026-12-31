use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use trove_i18n::{tr, tr_n};

use crate::fsops::{self, Mode};
use crate::job::{Ctx, Job, R, Stop, name_of};
use crate::trash::{self, TrashConfig};
use crate::{JobId, Op, OpEvent, Resolution, ResolutionChoice, archive, browse, convert};

#[derive(Clone, Debug)]
pub struct Config {
    pub trash: TrashConfig,
}

impl Config {
    pub fn from_env() -> Self {
        Self { trash: TrashConfig::from_env() }
    }
}

/// Inverses of finished jobs. Undoing a job runs its inverse and pushes that run's own inverse
/// onto the other stack, so redo is just the same walk the other way.
#[derive(Default)]
struct Journal {
    undo: Vec<Job>,
    redo: Vec<Job>,
    /// Submitted fresh jobs that have not finished: their inverse is not on a stack yet.
    in_flight: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Origin {
    Fresh,
    Undo,
    Redo,
}

struct Queued {
    id: JobId,
    job: Option<Job>,
    origin: Origin,
}

/// A job that has not ended. Whether it started is settled under the map's lock, so removing a
/// waiting job and starting it never both happen.
#[derive(Default)]
struct Pending {
    cancel: Arc<AtomicBool>,
    started: bool,
}

struct Shared {
    next_id: AtomicU64,
    journal: Mutex<Journal>,
    pending: Mutex<HashMap<JobId, Pending>>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// One per app. Jobs run one at a time, in submission order, on a worker thread.
pub struct Ops {
    shared: Arc<Shared>,
    jobs: flume::Sender<Queued>,
    resolutions: flume::Sender<(JobId, ResolutionChoice)>,
}

impl Ops {
    pub fn new() -> (Ops, flume::Receiver<OpEvent>) {
        Self::with_config(Config::from_env())
    }

    pub fn with_config(config: Config) -> (Ops, flume::Receiver<OpEvent>) {
        let (job_tx, job_rx) = flume::unbounded();
        let (res_tx, res_rx) = flume::unbounded();
        let (ev_tx, ev_rx) = flume::unbounded();
        let shared = Arc::new(Shared {
            next_id: AtomicU64::new(1),
            journal: Mutex::new(Journal::default()),
            pending: Mutex::new(HashMap::new()),
        });
        let worker =
            Worker { shared: Arc::clone(&shared), events: ev_tx, resolutions: res_rx, trash: Arc::new(config.trash) };
        std::thread::Builder::new().name("trove-ops".into()).spawn(move || worker.run(job_rx)).ok();
        (Ops { shared, jobs: job_tx, resolutions: res_tx }, ev_rx)
    }

    pub fn submit(&self, op: Op) -> JobId {
        lock(&self.shared.journal).in_flight += 1;
        self.enqueue(Some(Job::Op(op)), Origin::Fresh)
    }

    fn enqueue(&self, job: Option<Job>, origin: Origin) -> JobId {
        let id = JobId(self.shared.next_id.fetch_add(1, Ordering::Relaxed));
        lock(&self.shared.pending).insert(id, Pending::default());
        let _ = self.jobs.send(Queued { id, job, origin });
        id
    }

    /// Whether `job` was still waiting, and so never starts. A running one stops where it can.
    pub fn cancel(&self, job: JobId) -> bool {
        let waiting = lock(&self.shared.pending).get(&job).is_some_and(|p| {
            p.cancel.store(true, Ordering::Relaxed);
            !p.started
        });
        let _ = self.resolutions.send((job, ResolutionChoice::once(Resolution::Cancel)));
        waiting
    }

    /// Answers an `OpEvent::Conflict`.
    pub fn resolve(&self, job: JobId, choice: ResolutionChoice) {
        let _ = self.resolutions.send((job, choice));
    }

    /// Runs the inverse of the newest undoable job. `None` when there is nothing to undo.
    pub fn undo(&self) -> Option<JobId> {
        {
            let j = lock(&self.shared.journal);
            if j.undo.is_empty() && j.in_flight == 0 {
                return None;
            }
        }
        Some(self.enqueue(None, Origin::Undo))
    }

    pub fn redo(&self) -> Option<JobId> {
        {
            let j = lock(&self.shared.journal);
            if j.redo.is_empty() && j.in_flight == 0 {
                return None;
            }
        }
        Some(self.enqueue(None, Origin::Redo))
    }
}

struct Worker {
    shared: Arc<Shared>,
    events: flume::Sender<OpEvent>,
    resolutions: flume::Receiver<(JobId, ResolutionChoice)>,
    trash: Arc<TrashConfig>,
}

impl Worker {
    fn run(self, jobs: flume::Receiver<Queued>) {
        for queued in jobs {
            self.run_one(queued);
        }
    }

    /// Marks a waiting job as started, unless it was cancelled first.
    fn claim(&self, id: JobId) -> Option<Arc<AtomicBool>> {
        let mut pending = lock(&self.shared.pending);
        let job = pending.get_mut(&id).filter(|p| !p.cancel.load(Ordering::Relaxed))?;
        job.started = true;
        Some(Arc::clone(&job.cancel))
    }

    fn run_one(&self, q: Queued) {
        let Queued { id, job, origin } = q;
        let Some(cancel) = self.claim(id) else {
            if origin == Origin::Fresh {
                let mut journal = lock(&self.shared.journal);
                journal.in_flight = journal.in_flight.saturating_sub(1);
            }
            lock(&self.shared.pending).remove(&id);
            let _ = self.events.send(OpEvent::Cancelled { job: id });
            return;
        };
        let job = match origin {
            Origin::Fresh => job,
            Origin::Undo => lock(&self.shared.journal).undo.pop(),
            Origin::Redo => lock(&self.shared.journal).redo.pop(),
        };
        let mut ctx = Ctx::new(id, self.events.clone(), self.resolutions.clone(), cancel, Arc::clone(&self.trash));
        let result = match &job {
            Some(job) => {
                ctx.emit(OpEvent::Started { job: id, title: title_of(job, origin) });
                ctx.check_cancel().and_then(|()| execute(&mut ctx, job))
            }
            None => {
                ctx.emit(OpEvent::Started { job: id, title: tr!("Nothing to undo").into() });
                Ok(())
            }
        };

        let inverse = job.as_ref().and_then(|j| inverse_of(j, &ctx));
        {
            let mut guard = lock(&self.shared.journal);
            let journal = &mut *guard;
            match origin {
                Origin::Fresh => {
                    journal.in_flight = journal.in_flight.saturating_sub(1);
                    if let Some(inv) = inverse {
                        journal.undo.push(inv);
                        journal.redo.clear();
                    }
                }
                Origin::Undo | Origin::Redo => {
                    let (this, other) = if origin == Origin::Undo {
                        (&mut journal.undo, &mut journal.redo)
                    } else {
                        (&mut journal.redo, &mut journal.undo)
                    };
                    match (inverse, &job) {
                        (Some(inv), _) => other.push(inv),
                        // Nothing happened (it failed first or was cancelled): keep the entry,
                        // unless its files changed. It would only block the ones below it.
                        (None, Some(j)) if matches!(result, Err(Stop::Failed(_) | Stop::Cancelled)) => {
                            this.push(j.clone());
                        }
                        _ => {}
                    }
                }
            }
        }
        lock(&self.shared.pending).remove(&id);
        match result {
            Ok(()) => {
                let created = std::mem::take(&mut ctx.created);
                ctx.emit(OpEvent::Finished { job: id, created });
            }
            Err(Stop::Cancelled) => ctx.emit(OpEvent::Cancelled { job: id }),
            Err(Stop::Failed(error) | Stop::Changed(error)) => ctx.emit(OpEvent::Failed { job: id, error }),
        }
    }
}

fn first_name(paths: &[PathBuf]) -> String {
    paths.first().map(|p| name_of(p)).unwrap_or_default()
}

fn title_of(job: &Job, origin: Origin) -> String {
    let body = match job {
        Job::Exchange { restore, .. } => tr!("Restoring {name}", name = name_of(restore)),
        Job::Remove { items } => {
            let one = items.first().map(|(p, _)| name_of(p)).unwrap_or_default();
            tr_n!(items.len(), "Moving \"{name}\" to Trash", "Moving {count} items to Trash", name = one)
        }
        Job::Pairs { pairs: p, .. } => {
            let one = p.first().map(|(f, _)| name_of(f)).unwrap_or_default();
            tr_n!(p.len(), "Moving \"{name}\"", "Moving {count} items", name = one)
        }
        Job::Op(op) => op_title(op),
    };
    match origin {
        Origin::Fresh => body,
        Origin::Undo => tr!("Undo: {action}", action = body),
        Origin::Redo => tr!("Redo: {action}", action = body),
    }
}

/// What a job for `op` is called while it waits and runs.
pub fn op_title(op: &Op) -> String {
    match op {
        Op::Copy { sources, .. } => {
            tr_n!(sources.len(), "Copying \"{name}\"", "Copying {count} items", name = first_name(sources))
        }
        Op::Move { sources, .. } => {
            tr_n!(sources.len(), "Moving \"{name}\"", "Moving {count} items", name = first_name(sources))
        }
        Op::Trash { paths } => {
            tr_n!(paths.len(), "Moving \"{name}\" to Trash", "Moving {count} items to Trash", name = first_name(paths))
        }
        Op::Delete { paths } => {
            tr_n!(paths.len(), "Deleting \"{name}\"", "Deleting {count} items", name = first_name(paths))
        }
        Op::Rename { path, .. } => tr!("Renaming \"{name}\"", name = name_of(path)),
        Op::NewFolder { name, .. } => tr!("Creating folder \"{name}\"", name = name),
        Op::NewFile { name, .. } | Op::NewFileWith { name, .. } => tr!("Creating \"{name}\"", name = name),
        Op::NewFromTemplate { template, .. } => tr!("Creating \"{name}\"", name = name_of(template)),
        Op::Restore { trashed } => {
            tr_n!(trashed.len(), "Restoring \"{name}\"", "Restoring {count} items", name = first_name(trashed))
        }
        Op::EmptyTrash => tr!("Emptying Trash").into(),
        Op::Duplicate { paths } => {
            tr_n!(paths.len(), "Duplicating \"{name}\"", "Duplicating {count} items", name = first_name(paths))
        }
        Op::MakeLink { paths } => {
            tr_n!(paths.len(), "Linking \"{name}\"", "Linking {count} items", name = first_name(paths))
        }
        Op::Compress { paths, .. } => {
            tr_n!(paths.len(), "Compressing \"{name}\"", "Compressing {count} items", name = first_name(paths))
        }
        Op::Extract { archive, .. } | Op::ExtractAndTrash { archive } => {
            tr!("Extracting \"{name}\"", name = name_of(archive))
        }
        Op::SetPermissions { modes } => {
            let paths: Vec<PathBuf> = modes.iter().map(|(p, _)| p.clone()).collect();
            tr_n!(
                paths.len(),
                "Changing permissions of \"{name}\"",
                "Changing permissions of {count} items",
                name = first_name(&paths)
            )
        }
        Op::Convert { paths, .. } => {
            tr_n!(paths.len(), "Converting \"{name}\"", "Converting {count} items", name = first_name(paths))
        }
        Op::SetMarks { marks } => {
            let paths: Vec<PathBuf> = marks.iter().map(|(p, _)| p.clone()).collect();
            tr_n!(paths.len(), "Tagging \"{name}\"", "Tagging {count} items", name = first_name(&paths))
        }
        Op::RenameMany { renames } => {
            let paths: Vec<PathBuf> = renames.iter().map(|(p, _)| p.clone()).collect();
            tr_n!(paths.len(), "Renaming \"{name}\"", "Renaming {count} items", name = first_name(&paths))
        }
    }
}

fn execute(ctx: &mut Ctx, job: &Job) -> R<()> {
    let pair_up = |sources: &[PathBuf], dest_dir: &PathBuf| -> Vec<(PathBuf, PathBuf)> {
        sources.iter().map(|s| (s.clone(), dest_dir.clone())).collect()
    };
    match job {
        Job::Pairs { pairs, infos } => fsops::move_exact(ctx, pairs, infos),
        Job::Remove { items } => {
            ctx.expected = items.iter().cloned().collect();
            let paths: Vec<PathBuf> = items.iter().map(|(p, _)| p.clone()).collect();
            for path in &paths {
                ctx.check_expected(path)?;
            }
            trash::trash_paths(ctx, &paths)
        }
        Job::Exchange { restore, trash, expected } => {
            let check = || {
                if archive::item_version(trash)? != *expected {
                    return Err(Stop::Changed(tr!("{name} changed and was left in place", name = name_of(trash))));
                }
                Ok(())
            };
            check()?;
            trash::restore_paths(ctx, std::slice::from_ref(restore))?;
            check()?;
            trash::trash_paths(ctx, std::slice::from_ref(trash))
        }
        Job::Op(op) => match op {
            Op::Copy { sources, dest_dir } => {
                let (entries, files): (Vec<_>, Vec<_>) = sources.iter().cloned().partition(|p| browse::is_entry(p));
                if !entries.is_empty() {
                    browse::take_out(ctx, &entries, dest_dir)?;
                }
                if files.is_empty() { Ok(()) } else { fsops::transfer(ctx, Mode::Copy, &pair_up(&files, dest_dir)) }
            }
            Op::Move { sources, dest_dir } => fsops::transfer(ctx, Mode::Move, &pair_up(sources, dest_dir)),
            Op::Duplicate { paths } => {
                let items: Vec<_> = paths
                    .iter()
                    .map(|p| (p.clone(), p.parent().map_or_else(|| PathBuf::from("/"), PathBuf::from)))
                    .collect();
                fsops::transfer(ctx, Mode::Copy, &items)
            }
            Op::MakeLink { paths } => fsops::make_links(ctx, paths),
            Op::Trash { paths } => trash::trash_paths(ctx, paths),
            Op::Delete { paths } => fsops::delete_paths(ctx, paths),
            Op::Rename { path, new_name } => fsops::rename(ctx, path, new_name),
            Op::NewFolder { parent, name } => fsops::create(ctx, parent, name, true, &[]),
            Op::NewFile { parent, name } => fsops::create(ctx, parent, name, false, &[]),
            Op::NewFileWith { parent, name, data } => fsops::create(ctx, parent, name, false, data),
            Op::NewFromTemplate { template, parent } => fsops::from_template(ctx, template, parent),
            Op::Restore { trashed } => trash::restore_paths(ctx, trashed),
            Op::EmptyTrash => trash::empty_trash(ctx),
            Op::Compress { paths, dest } => archive::compress(ctx, paths, dest),
            Op::Extract { archive, dest_dir } => archive::extract(ctx, archive, dest_dir),
            Op::ExtractAndTrash { archive } => archive::extract_and_trash(ctx, archive),
            Op::SetPermissions { modes } => fsops::set_modes(ctx, modes),
            Op::SetMarks { marks } => fsops::set_marks(ctx, marks),
            Op::Convert { paths, to } => convert::convert(ctx, paths, *to),
            Op::RenameMany { renames } => fsops::rename_many(ctx, renames),
        },
    }
}

/// What brings back the state before `job`, from what it got done. A job that overwrote
/// something has none.
fn inverse_of(job: &Job, ctx: &Ctx) -> Option<Job> {
    if ctx.tainted {
        return None;
    }
    let reverse = |pairs: &[(PathBuf, PathBuf)]| {
        (!pairs.is_empty()).then(|| Job::Pairs {
            pairs: pairs.iter().rev().map(|(a, b)| (b.clone(), a.clone())).collect(),
            infos: ctx.infos.clone(),
        })
    };
    let restore = || {
        let trashed: Vec<PathBuf> = ctx.trashed.iter().rev().map(|(_, t)| t.clone()).collect();
        (!trashed.is_empty()).then_some(Job::Op(Op::Restore { trashed }))
    };
    match job {
        Job::Pairs { .. } => reverse(&ctx.pairs),
        Job::Exchange { .. } => exchange(ctx),
        Job::Remove { .. } => restore(),
        Job::Op(op) => match op {
            Op::Move { .. } | Op::Rename { .. } | Op::RenameMany { .. } => reverse(&ctx.pairs),
            Op::ExtractAndTrash { .. } => exchange(ctx),
            Op::SetPermissions { .. } => (!ctx.modes.is_empty())
                .then(|| Job::Op(Op::SetPermissions { modes: ctx.modes.iter().rev().cloned().collect() })),
            Op::SetMarks { .. } => (!ctx.marks.is_empty())
                .then(|| Job::Op(Op::SetMarks { marks: ctx.marks.iter().rev().cloned().collect() })),
            Op::Copy { .. }
            | Op::Duplicate { .. }
            | Op::MakeLink { .. }
            | Op::NewFolder { .. }
            | Op::NewFile { .. }
            | Op::NewFileWith { .. }
            | Op::NewFromTemplate { .. }
            | Op::Compress { .. }
            | Op::Convert { .. }
            | Op::Extract { .. }
            | Op::Restore { .. } => {
                let items: Vec<_> = ctx.made.iter().rev().cloned().collect();
                (!items.is_empty()).then_some(Job::Remove { items })
            }
            Op::Trash { .. } => restore(),
            Op::Delete { .. } | Op::EmptyTrash => None,
        },
    }
}

// Recycling can succeed without a restore ID. Never offer an inverse that
// removes the remaining copy unless it can first restore its counterpart.
fn exchange(ctx: &Ctx) -> Option<Job> {
    let (_, restore) = ctx.trashed.first()?;
    let (trash, expected) = ctx.made.first()?.clone();
    Some(Job::Exchange { restore: restore.clone(), trash, expected })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_without_a_restore_id_does_not_offer_to_trash_the_result() {
        let dir = tempfile::tempdir().unwrap();
        let mut ctx = Ctx::new(
            JobId(1),
            flume::unbounded().0,
            flume::unbounded().1,
            Arc::new(AtomicBool::new(false)),
            Arc::new(TrashConfig::from_env()),
        );
        let out = dir.path().join("notes");
        std::fs::create_dir(&out).unwrap();
        ctx.made(out);
        assert!(exchange(&ctx).is_none());
    }

    #[test]
    fn an_item_replaced_while_the_ones_before_it_are_trashed_stays() {
        let dir = tempfile::tempdir().unwrap();
        let config =
            TrashConfig { data_home: dir.path().join("share"), uid: 0, mounts: Some(Vec::new()), native: false };
        // An event waits for its reader, so the job stops after the first item until `rx` is read.
        let (tx, rx) = flume::bounded(0);
        let mut ctx = Ctx::new(JobId(1), tx, flume::unbounded().1, Arc::new(AtomicBool::new(false)), Arc::new(config));
        let (a, b) = (dir.path().join("a.txt"), dir.path().join("b.txt"));
        for path in [&a, &b] {
            std::fs::write(path, "made").unwrap();
        }
        let items = [&a, &b].map(|p| (p.clone(), archive::item_version(p).unwrap())).to_vec();
        let job = std::thread::spawn(move || {
            let result = execute(&mut ctx, &Job::Remove { items });
            (result, ctx.trashed.len())
        });
        while a.exists() && !job.is_finished() {
            std::thread::yield_now();
        }
        std::fs::write(&b, "someone else's").unwrap();
        while rx.recv().is_ok() {}
        let (result, trashed) = job.join().unwrap();
        assert!(matches!(result, Err(Stop::Changed(m)) if m.contains("b.txt changed")));
        assert_eq!(trashed, 1);
        assert_eq!(std::fs::read_to_string(&b).unwrap(), "someone else's");
    }
}
