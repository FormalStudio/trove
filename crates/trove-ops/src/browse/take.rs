//! Takes chosen entries out of an archive.

use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::SystemTime;
use trove_i18n::{tr, tr_mark};

use zip::ZipArchive;

use super::read::{self, Alive, Format, Kind, Record};
use super::{Index, resolve};
use crate::Resolution;
use crate::archive::through_symlink;
use crate::fsops::{CHUNK, move_entry};
use crate::job::{At, Ctx, R, Stop, fail, name_of};
use crate::names::{exists, keep_both};
use crate::sys::{self, ModeExt};

const TOO_LARGE: &str = tr_mark!("The file is too large to preview");

fn said(why: &str) -> String {
    trove_i18n::text(why).to_owned()
}

pub(crate) fn is_entry(path: &Path) -> bool {
    resolve(path).is_some_and(|(_, inner)| !inner.as_os_str().is_empty())
}

/// Copies `entries`, all of them inside archives, into `dest_dir`.
pub(crate) fn take_out(ctx: &mut Ctx, entries: &[PathBuf], dest_dir: &Path) -> R<()> {
    if !fs::metadata(dest_dir).at(dest_dir)?.is_dir() {
        return fail(tr!("{name} is not a folder", name = name_of(dest_dir)));
    }
    let mut archives: Vec<(PathBuf, Vec<PathBuf>)> = Vec::new();
    for entry in entries {
        let Some((archive, inner)) = resolve(entry) else {
            return fail(tr!("\"{name}\" is gone", name = name_of(entry)));
        };
        match archives.iter_mut().find(|(a, _)| *a == archive) {
            Some((_, inners)) => inners.push(inner),
            None => archives.push((archive, vec![inner])),
        }
    }
    for (archive, inners) in archives {
        let staging = crate::archive::staging(dest_dir, &name_of(&archive))?;
        let done = take_into(ctx, &archive, inners, &staging, dest_dir);
        let _ = fs::remove_dir_all(&staging);
        done?;
    }
    ctx.progress(true);
    Ok(())
}

fn take_into(ctx: &mut Ctx, archive: &Path, inners: Vec<PathBuf>, staging: &Path, dest_dir: &Path) -> R<()> {
    // Known from showing the archive; without that the job runs without a total.
    if let Some(index) = Index::read_already(archive) {
        let tree = index.0.tree();
        for inner in &inners {
            let (bytes, files) = tree.total(inner);
            ctx.total_bytes += bytes;
            ctx.total_files += files;
        }
    }
    let mut picks = HashMap::new();
    for (n, inner) in inners.into_iter().enumerate() {
        // Two of the same name can come from different folders.
        let Some(name) = inner.file_name() else { continue };
        let to = Path::new(&n.to_string()).join(name);
        picks.insert(inner, to);
    }
    let mut taken: Vec<PathBuf> = picks.values().cloned().collect();
    taken.sort_by_key(|to| to.parent().and_then(|n| n.to_str()?.parse::<usize>().ok()));
    unpack(ctx, archive, picks, staging, Until::End, u64::MAX)?;
    for rel in taken {
        ctx.check_cancel()?;
        let staged = staging.join(&rel);
        let Ok(meta) = fs::symlink_metadata(&staged) else {
            return fail(tr!("\"{name}\" is not in the archive", name = name_of(&staged)));
        };
        let mut dest = dest_dir.join(staged.file_name().unwrap_or_default());
        let mut replace = false;
        if exists(&dest) {
            match ctx.resolve_conflict(&staged, &dest)? {
                Resolution::Skip => continue,
                Resolution::KeepBoth => dest = dest_dir.join(keep_both(dest_dir, &name_of(&staged), meta.is_dir())),
                Resolution::Replace => {
                    replace = true;
                    ctx.tainted = true;
                }
                Resolution::Cancel => return Err(Stop::Cancelled),
            }
        }
        let done = ctx.done_files;
        move_entry(ctx, &staged, &dest, replace)?;
        // Counted as they were unpacked.
        ctx.done_files = done;
        ctx.made(dest);
    }
    Ok(())
}

/// Unpacks the one file at `path`, inside an archive and of at most `most` bytes, into the folder
/// `into`, unless `cancel` is set meanwhile. Links are left alone: what one names is a file of this
/// computer.
pub fn extract_file(path: &Path, into: &Path, most: u64, cancel: &Arc<AtomicBool>) -> Result<PathBuf, String> {
    let gone = || tr!("\"{name}\" is not in the archive", name = name_of(path));
    let (archive, inner) = resolve(path).ok_or_else(gone)?;
    let mut until = Until::End;
    if let Some(index) = Index::read_already(&archive) {
        let tree = index.0.tree();
        let item = tree.item(&inner).ok_or_else(gone)?;
        if item.kind != trove_fs::EntryKind::File {
            return Err(tr!("\"{name}\" is not a file", name = name_of(path)));
        }
        if item.size > most {
            return Err(said(TOO_LARGE));
        }
        if let Some(nth) = item.nth {
            until = Until::Record(nth);
        }
    }
    let name = PathBuf::from(inner.file_name().ok_or_else(gone)?);
    let mut ctx = Ctx::alone(cancel.clone());
    match unpack(&mut ctx, &archive, HashMap::from([(inner, name.clone())]), into, until, most) {
        Ok(()) => {}
        Err(Stop::Cancelled) => return Err(tr!("Cancelled").to_owned()),
        Err(Stop::Failed(why) | Stop::Changed(why)) => return Err(said(&why)),
    }
    let out = into.join(name);
    if !fs::symlink_metadata(&out).is_ok_and(|m| m.is_file()) {
        return Err(gone());
    }
    // An app is about to get it, and the mark is what makes the system ask first.
    if sys::downloaded(&archive).is_some() && sys::downloaded(&out).is_none() {
        return Err(tr!("\"{name}\" could not be marked as downloaded", name = name_of(path)));
    }
    // Changes to it would go nowhere, and it is not there to be run.
    sys::set_mode(&out, 0o444).map_err(|e| e.to_string())?;
    Ok(out)
}

#[derive(Clone, Copy, PartialEq)]
enum Until {
    End,
    /// This one is the last of its name, so nothing after it matters.
    Record(u32),
}

/// The folder entries are unpacked into. Paths are relative to it.
struct Staging<'a> {
    dir: &'a Path,
    /// The most bytes one file may have.
    most: u64,
    /// The files that a later record of the same name takes the place of.
    ours: HashSet<PathBuf>,
    /// Hard links to a file that was not chosen: where each goes, and the file.
    owed: HashMap<PathBuf, PathBuf>,
    /// The archive's mark of a download, which its files get too.
    downloaded: Option<Vec<u8>>,
}

/// Writes the entries at and under each of `picks` to its place under `staging`.
fn unpack(
    ctx: &mut Ctx,
    archive: &Path,
    picks: HashMap<PathBuf, PathBuf>,
    staging: &Path,
    until: Until,
    most: u64,
) -> R<()> {
    let format = Format::of(&name_of(archive)).ok_or_else(|| Stop::Failed(said(read::BROKEN)))?;
    // Each pick has a folder to itself, so nothing but the pick lands there.
    let ours = picks.values().cloned().collect();
    let mut staging = Staging { dir: staging, most, ours, owed: HashMap::new(), downloaded: sys::downloaded(archive) };
    let mut picks: Picks = picks.into_iter().map(|(path, to)| (path, vec![to])).collect();
    if format == Format::Zip {
        return unpack_zip(ctx, archive, &picks, &mut staging);
    }
    let cancel = ctx.cancel.clone();
    let alive: Alive = Arc::new(move || !cancel.load(Ordering::Relaxed));
    // The second pass is for the files the links of the first one owe.
    for pass in 0..2 {
        let mut stopped = None;
        let read = read::stream(archive, format, &alive, &mut |record, contents| {
            // What a link names is one file, never a folder's worth.
            if pass == 1 && !(record.kind == Kind::File && picks.contains_key(&record.path)) {
                return Ok(true);
            }
            let last = until == Until::Record(record.nth);
            match staging.take(ctx, &picks, &record, contents) {
                Ok(()) => Ok(!last),
                Err(stop) => {
                    stopped = Some(stop);
                    Ok(false)
                }
            }
        });
        if let Some(stop) = stopped {
            return Err(stop);
        }
        ctx.check_cancel()?;
        read.map_err(|why| Stop::Failed(said(&why)))?;
        if staging.owed.is_empty() {
            return Ok(());
        }
        picks = Picks::new();
        for (to, target) in &staging.owed {
            picks.entry(target.clone()).or_default().push(to.clone());
        }
    }
    let link = staging.owed.keys().min().map(|to| name_of(to)).unwrap_or_default();
    fail(tr!("\"{link}\" is a link to a file that is not in the archive", link = link))
}

/// Opens the file already unpacked to `at` for a hard link to it, never through a symlink, which
/// can name any file of this computer.
fn open_staged(staging: &Path, at: &Path, link: &Record) -> R<File> {
    let from = staging.join(at);
    if through_symlink(staging, at) || !fs::symlink_metadata(&from).is_ok_and(|m| m.is_file()) {
        return fail(tr!("Unsafe path in archive: {path}", path = link.path.display()));
    }
    let mut open = OpenOptions::new();
    sys::no_follow(open.read(true)).open(&from).at(at)
}

/// Entries by path, and the places each goes to.
type Picks = HashMap<PathBuf, Vec<PathBuf>>;

/// Where the entry at `path` goes: under the places of the pick it is, or is in.
fn places(picks: &Picks, path: &Path) -> Vec<PathBuf> {
    let Some((top, to)) = path.ancestors().find_map(|a| picks.get_key_value(a)) else { return Vec::new() };
    let Ok(rest) = path.strip_prefix(top) else { return Vec::new() };
    to.iter().map(|to| if rest.as_os_str().is_empty() { to.clone() } else { to.join(rest) }).collect()
}

fn unpack_zip(ctx: &mut Ctx, archive: &Path, picks: &Picks, staging: &mut Staging<'_>) -> R<()> {
    let broken = |_| Stop::Failed(said(read::BROKEN));
    let mut zip = ZipArchive::new(File::open(archive).at(archive)?).map_err(broken)?;
    // The names are all in memory, so the entries nobody chose are passed over without a read.
    let mut chosen = Vec::new();
    for i in 0..zip.len() {
        let name = zip.name_for_index(i).and_then(Result::ok).map(|n| n.into_owned());
        if let Some(path) = zip_name(&mut zip, i, &name.unwrap_or_default())
            && !places(picks, &path).is_empty()
        {
            chosen.push((i, path));
        }
    }
    for (i, path) in chosen {
        ctx.check_cancel()?;
        let mut entry = zip.by_index(i).map_err(|e| match e {
            zip::result::ZipError::UnsupportedArchive(why) if why == zip::result::ZipError::PASSWORD_REQUIRED => {
                Stop::Failed(said(read::LOCKED))
            }
            zip::result::ZipError::UnsupportedArchive(why) => Stop::Failed(why.to_owned()),
            _ => Stop::Failed(said(read::BROKEN)),
        })?;
        let kind = if entry.is_dir() {
            Kind::Dir
        } else if entry.is_symlink() {
            Kind::Symlink
        } else {
            Kind::File
        };
        let modified = entry.last_modified().and_then(|t| {
            let (hour, minute, second) = (t.hour().into(), t.minute().into(), t.second().into());
            sys::from_local_time((t.year().into(), t.month().into(), t.day().into(), hour, minute, second))
        });
        let record = Record { path, kind, size: entry.size(), modified, mode: entry.unix_mode(), nth: 0 };
        staging.take(ctx, picks, &record, &mut entry)?;
    }
    Ok(())
}

/// The path the listing shows for a zip entry. Only a name that is not plain ASCII needs its raw
/// bytes, which cost a read of the entry's own header.
fn zip_name(zip: &mut ZipArchive<File>, i: usize, name: &str) -> Option<PathBuf> {
    if name.is_ascii() {
        return read::zip_path(name.as_bytes());
    }
    let entry = zip.by_index_raw(i).ok()?;
    read::zip_path(entry.name_raw())
}

impl Staging<'_> {
    /// Writes `record` to each of its places among `picks`.
    fn take(&mut self, ctx: &mut Ctx, picks: &Picks, record: &Record, contents: &mut dyn Read) -> R<()> {
        let rels = places(picks, &record.path);
        let Some(first) = rels.first() else { return Ok(()) };
        if let Kind::Hardlink(target) = &record.kind {
            let Some(at) = places(picks, target).into_iter().find(|at| exists(&self.dir.join(at))) else {
                self.owed.extend(rels.into_iter().map(|rel| (rel, target.clone())));
                return Ok(());
            };
            return rels.iter().try_for_each(|rel| {
                let mut file = open_staged(self.dir, &at, record)?;
                self.write(ctx, record, &mut file, rel)
            });
        }
        if record.kind == Kind::Symlink {
            let mut link = Vec::new();
            (&mut *contents).take(64 * 1024).read_to_end(&mut link).at(&record.path)?;
            return rels.iter().try_for_each(|rel| self.write(ctx, record, &mut link.as_slice(), rel));
        }
        self.write(ctx, record, contents, first)?;
        rels.iter().skip(1).try_for_each(|rel| {
            if record.kind == Kind::Dir {
                return self.write(ctx, record, &mut io::empty(), rel);
            }
            let mut file = open_staged(self.dir, first, record)?;
            self.write(ctx, record, &mut file, rel)
        })
    }

    fn write(&mut self, ctx: &mut Ctx, record: &Record, from: &mut dyn Read, rel: &Path) -> R<()> {
        let out = self.dir.join(rel);
        let parent = rel.parent().unwrap_or(Path::new(""));
        if through_symlink(self.dir, parent) {
            return fail(tr!("Unsafe path in archive: {path}", path = record.path.display()));
        }
        ctx.set_current(&record.path);
        self.owed.remove(rel);
        if record.kind == Kind::Dir {
            fs::create_dir_all(&out).at(&out)?;
            ctx.finish_item();
            return Ok(());
        }
        fs::create_dir_all(self.dir.join(parent)).at(&out)?;
        // An archive added to holds a file twice, and the later one counts.
        if fs::symlink_metadata(&out).is_ok_and(|m| !m.is_dir()) {
            // Where case does not count, two names can be one file.
            if !self.ours.contains(rel) {
                let name = name_of(&record.path);
                return fail(tr!(
                    "This disk sees no difference between \"{name}\" and another file in the archive",
                    name = name
                ));
            }
            fs::remove_file(&out).at(&out)?;
        }
        self.ours.insert(rel.to_path_buf());
        if record.kind == Kind::Symlink {
            let mut target = Vec::new();
            from.take(64 * 1024).read_to_end(&mut target).at(&out)?;
            let target = sys::os_name(&target);
            if sys::share(Path::new(&target)).is_some() {
                return fail(tr!("Unsafe path in archive: {path}", path = record.path.display()));
            }
            sys::symlink(Path::new(&target), &out).at(&out)?;
            ctx.finish_item();
            return Ok(());
        }
        let mut open = OpenOptions::new();
        open.write(true).create_new(true).unix_mode(if record.mode.is_some() { 0o600 } else { 0o666 });
        let mut file = sys::no_follow(&mut open).open(&out).at(&out)?;
        let mut buf = vec![0u8; CHUNK.min(256 * 1024)];
        let mut left = self.most;
        loop {
            ctx.check_cancel()?;
            let n = from.read(&mut buf).map_err(|_| Stop::Failed(said(read::BROKEN)))?;
            if n == 0 {
                break;
            }
            left = left.checked_sub(n as u64).ok_or_else(|| Stop::Failed(said(TOO_LARGE)))?;
            file.write_all(&buf[..n]).at(&out)?;
            ctx.add_bytes(n as u64);
        }
        if let Some(mark) = &self.downloaded {
            // Not every disk can hold one.
            let _: Result<(), _> = sys::mark_downloaded(&out, mark);
        }
        if let Some(mode) = record.mode {
            // Never the bits that run a program as its owner.
            sys::set_file_mode(&file, mode & 0o777).at(&out)?;
        }
        if let Some(time) = record.modified {
            let _: Result<(), _> = file.set_modified(SystemTime::min(time, SystemTime::now()));
        }
        ctx.finish_item();
        Ok(())
    }
}
