use std::fs::{self, File, FileTimes, Metadata, OpenOptions};
use std::io::{self, Read, Write};
#[cfg(target_os = "linux")]
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use trove_i18n::{tr, tr_n};

use crate::Resolution;
use crate::archive::{item_version, metadata_version};
use crate::job::{At, Copied, Ctx, R, Stop, TrashInfoFile, fail, name_of};
use crate::marks;
use crate::names::{copy_name, exists, free_name, keep_both, link_name};
use crate::sys::{self, ModeExt};
use crate::trash;

pub(crate) const CHUNK: usize = 1 << 20;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mode {
    Copy,
    Move,
}

fn meta(path: &Path) -> R<Metadata> {
    fs::symlink_metadata(path).at(path)
}

fn same_file(a: &Path, b: &Path) -> bool {
    match (fs::symlink_metadata(a), fs::symlink_metadata(b)) {
        (Ok(x), Ok(y)) => sys::same_file(&x, a, &y, b),
        _ => false,
    }
}

fn is_real_dir(m: &Metadata) -> bool {
    m.file_type().is_dir()
}

/// Counts items and bytes under `paths` (symlinks are not followed), reporting as it goes so a
/// huge tree does not look stuck.
pub(crate) fn count(ctx: &mut Ctx, paths: &[PathBuf]) -> R<()> {
    let mut stack: Vec<PathBuf> = paths.iter().rev().cloned().collect();
    while let Some(path) = stack.pop() {
        ctx.check_cancel()?;
        let m = meta(&path)?;
        ctx.total_files += 1;
        if is_real_dir(&m) {
            ctx.set_current(&path);
            let entries = fs::read_dir(&path).at(&path)?;
            for entry in entries {
                stack.push(entry.at(&path)?.path());
            }
        } else if m.file_type().is_file() {
            ctx.total_bytes += m.len();
        }
        ctx.progress(false);
    }
    ctx.progress(true);
    Ok(())
}

fn ensure_dir(path: &Path) -> io::Result<()> {
    fs::create_dir_all(path)
}

/// Copy or move `items` (source, destination folder) into place.
pub(crate) fn transfer(ctx: &mut Ctx, mode: Mode, items: &[(PathBuf, PathBuf)]) -> R<()> {
    for (src, dest_dir) in items {
        let m = meta(src)?;
        if !fs::metadata(dest_dir).at(dest_dir)?.is_dir() {
            return fail(tr!("{name} is not a folder", name = name_of(dest_dir)));
        }
        if is_real_dir(&m) {
            let real_dest = fs::canonicalize(dest_dir).at(dest_dir)?;
            let real_src = match (src.parent(), src.file_name()) {
                (Some(p), Some(n)) => fs::canonicalize(p).at(p)?.join(n),
                _ => src.clone(),
            };
            if real_dest.starts_with(&real_src) {
                let name = name_of(src);
                return fail(if mode == Mode::Move {
                    tr!("Cannot move \"{name}\" into itself", name = name)
                } else {
                    tr!("Cannot copy \"{name}\" into itself", name = name)
                });
            }
        }
    }
    let cross_device = items.iter().any(|(src, dest)| {
        let a = fs::symlink_metadata(src).ok().and_then(|m| sys::dev(&m, src));
        let b = fs::metadata(dest).ok().and_then(|m| sys::dev(&m, dest));
        a != b
    });
    if mode == Mode::Copy || cross_device {
        let sources: Vec<PathBuf> = items.iter().map(|(s, _)| s.clone()).collect();
        count(ctx, &sources)?;
    } else {
        ctx.total_files += items.len() as u64;
    }

    for (src, dest_dir) in items {
        ctx.check_cancel()?;
        ctx.set_current(src);
        let name = name_of(src);
        let src_is_dir = is_real_dir(&meta(src)?);
        // The raw name: two that are not UTF-8 can read the same once made into text.
        let mut dest = dest_dir.join(src.file_name().unwrap_or(src.as_os_str()));
        let mut replace = false;
        if exists(&dest) {
            if same_file(src, &dest) {
                if mode == Mode::Copy {
                    dest = dest_dir.join(copy_name(dest_dir, &name, src_is_dir));
                } else {
                    ctx.created.push(src.clone());
                    ctx.finish_item();
                    continue;
                }
            } else {
                match ctx.resolve_conflict(src, &dest)? {
                    Resolution::Skip => {
                        ctx.finish_item();
                        continue;
                    }
                    Resolution::KeepBoth => dest = dest_dir.join(keep_both(dest_dir, &name, src_is_dir)),
                    Resolution::Replace => {
                        replace = true;
                        ctx.tainted = true;
                    }
                    Resolution::Cancel => return Err(Stop::Cancelled),
                }
            }
        }
        match mode {
            Mode::Copy => {
                copy_entry(ctx, src, &dest, replace)?;
                ctx.made(dest);
            }
            Mode::Move => {
                let left = ctx.skipped + ctx.kept;
                move_entry(ctx, src, &dest, replace)?;
                trash::forget(ctx, src);
                if ctx.skipped + ctx.kept == left {
                    ctx.pairs.push((src.clone(), dest.clone()));
                }
                ctx.created.push(dest);
            }
        }
    }
    ctx.progress(true);
    if mode == Mode::Move { left_in_place(ctx) } else { Ok(()) }
}

/// Fails a move across file systems that kept sources back: the copy skipped special files, or
/// they or their copies changed after it.
pub(crate) fn left_in_place(ctx: &Ctx) -> R<()> {
    match ctx.skipped {
        0 if ctx.kept > 0 => Err(Stop::Changed(tr!("Copied, but kept the originals of what changed meanwhile").into())),
        0 => Ok(()),
        n => fail(tr_n!(
            n,
            "Copied, but kept the originals: they hold a pipe, socket or device that cannot be moved",
            "Copied, but kept the originals: they hold {count} pipes, sockets or devices that cannot be moved"
        )),
    }
}

/// Moves each source to exactly its destination, which must not exist. One that goes back into a
/// trash gets its record among `infos` again.
pub(crate) fn move_exact(ctx: &mut Ctx, pairs: &[(PathBuf, PathBuf)], infos: &[TrashInfoFile]) -> R<()> {
    ctx.total_files += pairs.len() as u64;
    for (from, to) in pairs {
        ctx.check_cancel()?;
        ctx.set_current(from);
        meta(from)?;
        if exists(to) {
            return fail(tr!("\"{name}\" already exists", name = name_of(to)));
        }
        if let Some(parent) = to.parent() {
            ensure_dir(parent).at(parent)?;
        }
        let left = ctx.skipped + ctx.kept;
        let info = trash::record(ctx, to, infos)?;
        if let Err(e) = move_entry(ctx, from, to, false) {
            if let Some(info) = info {
                let _ = fs::remove_file(info);
            }
            return Err(e);
        }
        trash::forget(ctx, from);
        if ctx.skipped + ctx.kept == left {
            ctx.pairs.push((from.clone(), to.clone()));
        }
        ctx.created.push(to.clone());
    }
    ctx.progress(true);
    left_in_place(ctx)
}

/// `rename(2)` when it works; across file systems a full copy, then the source goes only once
/// every byte landed (and stays when the copy skipped a special file, or where it or its copy
/// changed since). With `replace`, an existing folder is merged into, and an existing file
/// overwritten; without it an existing `dest` fails the move.
pub(crate) fn move_entry(ctx: &mut Ctx, src: &Path, dest: &Path, replace: bool) -> R<()> {
    ctx.check_cancel()?;
    let sm = meta(src)?;
    if replace && let Ok(dm) = fs::symlink_metadata(dest) {
        match (is_real_dir(&sm), is_real_dir(&dm)) {
            (true, true) => {
                for entry in fs::read_dir(src).at(src)? {
                    let entry = entry.at(src)?;
                    move_entry(ctx, &entry.path(), &dest.join(entry.file_name()), true)?;
                }
                let _ = fs::remove_dir(src);
                ctx.finish_item();
                return Ok(());
            }
            (false, true) => {
                return fail(tr!("Cannot replace folder \"{name}\" with a file", name = name_of(dest)));
            }
            (true, false) => fs::remove_file(dest).at(dest)?,
            (false, false) => {}
        }
    }
    #[cfg(test)]
    let forced = ctx.force_exdev;
    #[cfg(not(test))]
    let forced = false;
    let renamed = if forced {
        Err(io::Error::from_raw_os_error(sys::CROSS_DEVICE))
    } else if replace {
        fs::rename(src, dest)
    } else {
        rename_noreplace(src, dest)
    };
    match renamed {
        Ok(()) => {
            ctx.finish_item();
            Ok(())
        }
        Err(e) if e.raw_os_error() == Some(sys::CROSS_DEVICE) => {
            let skipped = ctx.skipped;
            ctx.copied = Some(Vec::new());
            let done = copy_entry(ctx, src, dest, replace);
            let copied = ctx.copied.take().unwrap_or_default();
            done?;
            if ctx.skipped == skipped { remove_copied(ctx, &copied) } else { Ok(()) }
        }
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            fail(tr!("\"{name}\" already exists", name = name_of(dest)))
        }
        Err(e) => Err(e).at(src),
    }
}

/// `rename(2)` that fails with `AlreadyExists` rather than replace `to`. A file system without
/// `RENAME_NOREPLACE` (`RENAME_EXCL` on macOS) gets a check, then a plain rename.
pub(crate) fn rename_noreplace(from: &Path, to: &Path) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::ffi::OsStrExt;
        let a = std::ffi::CString::new(from.as_os_str().as_bytes())?;
        let b = std::ffi::CString::new(to.as_os_str().as_bytes())?;
        // SAFETY: both paths are NUL-terminated and live across the call.
        let rc =
            unsafe { libc::renameat2(libc::AT_FDCWD, a.as_ptr(), libc::AT_FDCWD, b.as_ptr(), libc::RENAME_NOREPLACE) };
        if rc == 0 {
            return Ok(());
        }
        let e = io::Error::last_os_error();
        if !matches!(e.raw_os_error(), Some(libc::EINVAL | libc::ENOSYS)) {
            return Err(e);
        }
    }
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::ffi::OsStrExt;
        let a = std::ffi::CString::new(from.as_os_str().as_bytes())?;
        let b = std::ffi::CString::new(to.as_os_str().as_bytes())?;
        // SAFETY: both paths are NUL-terminated and live across the call.
        if unsafe { libc::renamex_np(a.as_ptr(), b.as_ptr(), libc::RENAME_EXCL) } == 0 {
            return Ok(());
        }
        let e = io::Error::last_os_error();
        if e.raw_os_error() != Some(libc::ENOTSUP) {
            return Err(e);
        }
    }
    if exists(to) {
        return Err(io::Error::from(io::ErrorKind::AlreadyExists));
    }
    fs::rename(from, to)
}

/// Removes the sources of a finished copy, leaving what was added or changed since it was read
/// and what has lost its copy.
fn remove_copied(ctx: &mut Ctx, copied: &[Copied]) -> R<()> {
    for Copied { src: path, dest, src_version, dest_version } in copied {
        let m = match fs::symlink_metadata(path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            m => m.at(path)?,
        };
        let landed = dest_version.as_ref().is_some_and(|v| {
            item_version(dest)
                .is_ok_and(|now| v.holds(&now) && (v.still(&now) || m.is_dir() || same_contents(path, dest)))
        });
        if !landed {
            ctx.kept += 1;
            continue;
        }
        let removed = match src_version {
            Some(version) if metadata_version(path, &m)? != *version => {
                ctx.kept += 1;
                continue;
            }
            // On Windows a link to a folder goes the way a folder does.
            Some(_) => fs::remove_file(path).or_else(|e| if m.is_symlink() { fs::remove_dir(path) } else { Err(e) }),
            None => fs::remove_dir(path),
        };
        match removed {
            Err(e) if e.kind() == io::ErrorKind::DirectoryNotEmpty => ctx.kept += 1,
            r => r.at(path)?,
        }
    }
    Ok(())
}

/// Copies one entry, recursing into folders. With `replace`, an existing folder is merged into
/// and an existing file overwritten (through a temporary name, so the old file survives a
/// failure).
pub(crate) fn copy_entry(ctx: &mut Ctx, src: &Path, dest: &Path, replace: bool) -> R<()> {
    ctx.check_cancel()?;
    ctx.set_current(src);
    let m = meta(src)?;
    let ft = m.file_type();
    let dest_meta = fs::symlink_metadata(dest).ok();
    if replace && let Some(dm) = &dest_meta {
        match (ft.is_dir(), is_real_dir(dm)) {
            (false, true) => return fail(tr!("Cannot replace folder \"{name}\" with a file", name = name_of(dest))),
            (true, false) => fs::remove_file(dest).at(dest)?,
            _ => {}
        }
    }
    let mut written = None;
    if ft.is_dir() {
        let existing = replace && fs::symlink_metadata(dest).is_ok_and(|d| is_real_dir(&d));
        if !existing {
            fs::DirBuilder::new().unix_mode((sys::mode(&m) & 0o7777) | 0o700).create(dest).at(dest)?;
        }
        for entry in fs::read_dir(src).at(src)? {
            let entry = entry.at(src)?;
            copy_entry(ctx, &entry.path(), &dest.join(entry.file_name()), replace)?;
        }
        if !existing {
            marks::keep(src, dest);
            sys::set_mode(dest, sys::mode(&m) & 0o7777).at(dest)?;
            apply_times(dest, &m);
        }
        ctx.finish_item();
    } else if ft.is_symlink() {
        let target = fs::read_link(src).at(src)?;
        if replace && fs::symlink_metadata(dest).is_ok() {
            fs::remove_file(dest).at(dest)?;
        }
        sys::copy_symlink(&ft, &target, dest).at(dest)?;
        ctx.finish_item();
    } else if ft.is_file() {
        written = copy_file(ctx, src, dest, replace, &m)?;
        ctx.finish_item();
    } else {
        ctx.skipped += 1;
        ctx.finish_item();
        return Ok(());
    }
    if let Some(copied) = &mut ctx.copied {
        let src_version = if ft.is_dir() { None } else { Some(metadata_version(src, &m)?) };
        let dest_version = item_version(dest).ok().filter(|now| {
            !ft.is_file() || written.is_some_and(|(id, size)| now.is_file(id, size)) || same_contents(src, dest)
        });
        copied.push(Copied { src: src.to_path_buf(), dest: dest.to_path_buf(), src_version, dest_version });
    }
    Ok(())
}

fn apply_times(path: &Path, m: &Metadata) {
    let mut times = FileTimes::new();
    if let Ok(t) = m.accessed() {
        times = times.set_accessed(t);
    }
    if let Ok(t) = m.modified() {
        times = times.set_modified(t);
    }
    if let Ok(f) = File::open(path) {
        let _ = f.set_times(times);
    }
}

/// Deletes the file it guards unless disarmed, so a failed or cancelled copy leaves no partial.
struct Partial {
    path: PathBuf,
    armed: bool,
}

impl Drop for Partial {
    fn drop(&mut self) {
        if self.armed {
            let _ = fs::remove_file(&self.path);
        }
    }
}

fn part_path(dest: &Path) -> PathBuf {
    let name = name_of(dest);
    dest.with_file_name(format!(".{name}.trove-part"))
}

/// Whether two files hold the same bytes: asked where the copy no longer has the id it was
/// written under, as another file took its place or its drive gave it a new one.
fn same_contents(a: &Path, b: &Path) -> bool {
    let read = |f: &mut File, buf: &mut Vec<u8>| {
        buf.clear();
        f.take(CHUNK as u64).read_to_end(buf)
    };
    // A link to `a` reads the same and holds nothing of its own.
    if !fs::symlink_metadata(b).is_ok_and(|m| m.is_file()) {
        return false;
    }
    let (Ok(mut a), Ok(mut b)) = (File::open(a), File::open(b)) else { return false };
    let (mut x, mut y) = (Vec::new(), Vec::new());
    loop {
        match (read(&mut a, &mut x), read(&mut b, &mut y)) {
            (Ok(0), Ok(0)) => return true,
            (Ok(_), Ok(_)) if x == y => {}
            _ => return false,
        }
    }
}

/// Copies a file and returns the id and size of what was written, read from its open handle.
fn copy_file(ctx: &mut Ctx, src: &Path, dest: &Path, replace: bool, m: &Metadata) -> R<Option<((u64, u64), u64)>> {
    let tmp = (replace && exists(dest)).then(|| part_path(dest));
    let target = tmp.as_deref().unwrap_or(dest);
    let mut input = File::open(src).at(src)?;
    let mut output = OpenOptions::new().write(true).create_new(true).unix_mode(0o600).open(target).at(target)?;
    let mut guard = Partial { path: target.to_path_buf(), armed: true };
    copy_data(ctx, &mut input, &mut output, m.len()).map_err(|e| match e {
        Stop::Failed(msg) => Stop::Failed(format!("{}: {msg}", name_of(src))),
        other => other,
    })?;
    // Before the mode: a read-only file takes no attributes.
    marks::keep(src, target);
    sys::set_file_mode(&output, sys::mode(m) & 0o7777).at(target)?;
    let mut times = FileTimes::new();
    if let Ok(t) = m.accessed() {
        times = times.set_accessed(t);
    }
    if let Ok(t) = m.modified() {
        times = times.set_modified(t);
    }
    let _ = output.set_times(times);
    let written = sys::file_identity(&output).zip(output.metadata().ok().map(|m| m.len()));
    drop(output);
    if let Some(tmp) = &tmp {
        fs::rename(tmp, dest).at(dest)?;
    }
    guard.armed = false;
    Ok(written)
}

fn copy_data(ctx: &mut Ctx, input: &mut File, output: &mut File, len: u64) -> R<()> {
    #[cfg(target_os = "linux")]
    if ctx.reflink && len > 0 {
        // SAFETY: both descriptors are open for the duration of the call.
        let rc = unsafe { libc::ioctl(output.as_raw_fd(), libc::FICLONE, input.as_raw_fd()) };
        if rc == 0 {
            ctx.add_bytes(len);
            return Ok(());
        }
    }
    let mut use_cfr = cfg!(target_os = "linux");
    let mut buf: Vec<u8> = Vec::new();
    let mut copied: u64 = 0;
    loop {
        ctx.check_cancel()?;
        let n = if use_cfr {
            match copy_range(input, output) {
                Ok(0) if copied == 0 && len > 0 => {
                    use_cfr = false;
                    continue;
                }
                Ok(n) => n,
                Err(e) if copied == 0 && cfr_unsupported(&e) => {
                    use_cfr = false;
                    continue;
                }
                Err(e) => return Err(Stop::Failed(crate::job::io_message(&e))),
            }
        } else {
            if buf.is_empty() {
                buf.resize(CHUNK, 0);
            }
            let n = loop {
                match input.read(&mut buf) {
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                    r => break r.map_err(|e| Stop::Failed(crate::job::io_message(&e)))?,
                }
            };
            output.write_all(&buf[..n]).map_err(|e| Stop::Failed(crate::job::io_message(&e)))?;
            n
        };
        if n == 0 {
            return Ok(());
        }
        copied += n as u64;
        ctx.add_bytes(n as u64);
    }
}

#[cfg(target_os = "linux")]
fn cfr_unsupported(e: &io::Error) -> bool {
    matches!(
        e.raw_os_error(),
        Some(libc::EXDEV | libc::ENOSYS | libc::EINVAL | libc::EOPNOTSUPP | libc::EPERM | libc::EBADF)
    )
}

#[cfg(target_os = "linux")]
fn copy_range(input: &File, output: &File) -> io::Result<usize> {
    loop {
        // SAFETY: null offsets use and advance the descriptors' own positions.
        let n = unsafe {
            libc::copy_file_range(
                input.as_raw_fd(),
                std::ptr::null_mut(),
                output.as_raw_fd(),
                std::ptr::null_mut(),
                CHUNK,
                0,
            )
        };
        if n >= 0 {
            return Ok(n as usize);
        }
        let e = io::Error::last_os_error();
        if e.kind() != io::ErrorKind::Interrupted {
            return Err(e);
        }
    }
}

#[cfg(not(target_os = "linux"))]
fn cfr_unsupported(_: &io::Error) -> bool {
    true
}

#[cfg(not(target_os = "linux"))]
fn copy_range(_: &File, _: &File) -> io::Result<usize> {
    Err(io::ErrorKind::Unsupported.into())
}

/// Permanent delete, checking for cancel between items.
pub(crate) fn delete_paths(ctx: &mut Ctx, paths: &[PathBuf]) -> R<()> {
    count(ctx, paths)?;
    for path in paths {
        delete_tree(ctx, path)?;
        trash::forget(ctx, path);
    }
    ctx.progress(true);
    Ok(())
}

pub(crate) fn delete_tree(ctx: &mut Ctx, path: &Path) -> R<()> {
    ctx.check_cancel()?;
    ctx.set_current(path);
    let m = meta(path)?;
    if is_real_dir(&m) {
        for entry in fs::read_dir(path).at(path)? {
            delete_tree(ctx, &entry.at(path)?.path())?;
        }
        fs::remove_dir(path).at(path)?;
    } else {
        fs::remove_file(path).at(path)?;
        ctx.done_bytes += m.len();
    }
    ctx.finish_item();
    Ok(())
}

pub(crate) fn rename(ctx: &mut Ctx, path: &Path, new_name: &str) -> R<()> {
    let name = new_name.trim();
    if name.is_empty() {
        return fail(tr!("The name cannot be empty"));
    }
    if name.contains(sys::bad_name_char) {
        return fail(trove_i18n::text(sys::BAD_NAME));
    }
    if name == "." || name == ".." {
        return fail(tr!("\"{name}\" is not a valid name", name = name));
    }
    let m = meta(path)?;
    let Some(parent) = path.parent() else {
        return fail(tr!("Cannot rename the root folder"));
    };
    let target = parent.join(name);
    if name_of(path) == name {
        ctx.created.push(path.to_path_buf());
        return Ok(());
    }
    let renamed = match fs::symlink_metadata(&target) {
        // Same inode under a name differing only in case is a case-insensitive file system; a hard
        // link under another name is a different file, and rename(2) between links does nothing.
        Ok(tm) if sys::same_file(&tm, &target, &m, path) && name_of(path).to_lowercase() == name.to_lowercase() => {
            fs::rename(path, &target)
        }
        Ok(_) => return fail(tr!("\"{name}\" already exists", name = name)),
        Err(_) => rename_noreplace(path, &target),
    };
    match renamed {
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            return fail(tr!("\"{name}\" already exists", name = name));
        }
        r => r.at(path)?,
    }
    ctx.pairs.push((path.to_path_buf(), target.clone()));
    ctx.created.push(target);
    Ok(())
}

pub(crate) fn rename_many(ctx: &mut Ctx, renames: &[(PathBuf, String)]) -> R<()> {
    ctx.total_files = renames.len() as u64;
    for (path, name) in renames {
        ctx.check_cancel()?;
        ctx.set_current(path);
        rename(ctx, path, name)?;
        ctx.finish_item();
    }
    Ok(())
}

pub(crate) fn set_modes(ctx: &mut Ctx, modes: &[(PathBuf, u32)]) -> R<()> {
    ctx.total_files = modes.len() as u64;
    for (path, bits) in modes {
        ctx.check_cancel()?;
        ctx.set_current(path);
        let before = sys::mode(&fs::metadata(path).at(path)?) & 0o7777;
        let after = bits & 0o7777;
        if before != after {
            sys::set_mode(path, after).at(path)?;
            ctx.modes.push((path.clone(), before));
        }
        ctx.finish_item();
    }
    Ok(())
}

pub(crate) fn set_marks(ctx: &mut Ctx, edits: &[(PathBuf, marks::Edit)]) -> R<()> {
    ctx.total_files = edits.len() as u64;
    for (path, edit) in edits {
        ctx.check_cancel()?;
        ctx.set_current(path);
        let before = marks::read(path);
        let mut after = before.clone();
        edit.apply(&mut after);
        if before != after {
            marks::write(path, edit).at(path)?;
            ctx.marks.push((path.clone(), edit.inverse(before)));
        }
        ctx.finish_item();
    }
    Ok(())
}

pub(crate) fn create(ctx: &mut Ctx, parent: &Path, name: &str, folder: bool, data: &[u8]) -> R<()> {
    if name.is_empty() || name.contains(sys::bad_name_char) || name == "." || name == ".." {
        return fail(tr!("\"{name}\" is not a valid name", name = name));
    }
    if !fs::metadata(parent).at(parent)?.is_dir() {
        return fail(tr!("{name} is not a folder", name = name_of(parent)));
    }
    let mut candidate = free_name(parent, name, folder);
    loop {
        let path = parent.join(&candidate);
        let made = if folder {
            fs::DirBuilder::new().unix_mode(0o777).create(&path)
        } else {
            OpenOptions::new().write(true).create_new(true).unix_mode(0o666).open(&path).and_then(|mut file| {
                file.write_all(data).inspect_err(|_| {
                    let _ = fs::remove_file(&path);
                })
            })
        };
        match made {
            Ok(()) => {
                ctx.made(path);
                return Ok(());
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => candidate = keep_both(parent, &candidate, folder),
            Err(e) => return Err(e).at(&path),
        }
    }
}

/// A symbolic link to each of `paths` in its own folder, pointing at it by its full path.
pub(crate) fn make_links(ctx: &mut Ctx, paths: &[PathBuf]) -> R<()> {
    for path in paths {
        let (Some(dir), Some(name)) = (path.parent(), path.file_name()) else {
            return fail(tr!("{path} has no folder to put a link in", path = path.display()));
        };
        let is_dir = is_real_dir(&meta(path)?);
        let link = dir.join(link_name(dir, &name.to_string_lossy(), is_dir));
        sys::symlink(path, &link).at(&link)?;
        ctx.made(link);
    }
    Ok(())
}

/// Copies `template` into `parent` under a name nothing there has.
pub(crate) fn from_template(ctx: &mut Ctx, template: &Path, parent: &Path) -> R<()> {
    let is_dir = is_real_dir(&meta(template)?);
    if !fs::metadata(parent).at(parent)?.is_dir() {
        return fail(tr!("{name} is not a folder", name = name_of(parent)));
    }
    count(ctx, &[template.to_path_buf()])?;
    let dest = parent.join(free_name(parent, &name_of(template), is_dir));
    copy_entry(ctx, template, &dest, false)?;
    ctx.made(dest);
    ctx.progress(true);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::job::Stop;
    use crate::trash::TrashConfig;
    use crate::{JobId, OpEvent};
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;

    fn ctx() -> (Ctx, flume::Receiver<OpEvent>) {
        let (etx, erx) = flume::unbounded();
        let (_rtx, rrx) = flume::unbounded();
        let cfg = TrashConfig { data_home: PathBuf::new(), uid: 0, mounts: Some(Vec::new()), native: false };
        (Ctx::new(JobId(1), etx, rrx, Arc::new(AtomicBool::new(false)), Arc::new(cfg)), erx)
    }

    #[test]
    fn cancel_mid_copy_leaves_no_partial() {
        let d = tempfile::tempdir().unwrap();
        let src = d.path().join("big.bin");
        let data = vec![7u8; 64 << 20];
        fs::write(&src, &data).unwrap();
        let dest = d.path().join("out.bin");
        let (mut c, _rx) = ctx();
        c.reflink = false;
        c.cancel_after_bytes = Some(8 << 20);
        let r = copy_entry(&mut c, &src, &dest, false);
        assert!(matches!(r, Err(Stop::Cancelled)));
        assert!(!dest.exists());
        let names: Vec<_> = fs::read_dir(d.path()).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(names.len(), 1, "only the source is left: {names:?}");
        assert!(c.done_bytes >= 8 << 20 && c.done_bytes < 64 << 20);
    }

    #[test]
    fn cancel_during_replace_keeps_the_old_file() {
        let d = tempfile::tempdir().unwrap();
        let src = d.path().join("new.bin");
        fs::write(&src, vec![1u8; 16 << 20]).unwrap();
        let dest = d.path().join("old.bin");
        fs::write(&dest, "old").unwrap();
        let (mut c, _rx) = ctx();
        c.reflink = false;
        c.cancel_after_bytes = Some(2 << 20);
        assert!(matches!(copy_entry(&mut c, &src, &dest, true), Err(Stop::Cancelled)));
        assert_eq!(fs::read_to_string(&dest).unwrap(), "old");
        assert_eq!(fs::read_dir(d.path()).unwrap().count(), 2);
    }

    #[cfg(unix)]
    #[test]
    fn a_cross_device_move_copies_everything_then_deletes() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
        let d = tempfile::tempdir().unwrap();
        let src = d.path().join("tree");
        fs::create_dir_all(src.join("sub/deep")).unwrap();
        fs::write(src.join("a.txt"), "alpha").unwrap();
        fs::write(src.join("sub/b.sh"), "#!/bin/sh").unwrap();
        fs::set_permissions(src.join("sub/b.sh"), fs::Permissions::from_mode(0o750)).unwrap();
        symlink("a.txt", src.join("link")).unwrap();
        symlink("missing", src.join("dangling")).unwrap();
        fs::set_permissions(src.join("sub/deep"), fs::Permissions::from_mode(0o555)).unwrap();
        let old = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000);
        File::open(src.join("a.txt")).unwrap().set_times(FileTimes::new().set_modified(old)).unwrap();

        let dest = d.path().join("copy");
        let (mut c, _rx) = ctx();
        c.force_exdev = true;
        move_entry(&mut c, &src, &dest, false).unwrap();

        assert!(!src.exists());
        assert_eq!(fs::read_to_string(dest.join("a.txt")).unwrap(), "alpha");
        assert_eq!(fs::metadata(dest.join("a.txt")).unwrap().modified().unwrap(), old);
        assert_eq!(fs::metadata(dest.join("sub/b.sh")).unwrap().mode() & 0o777, 0o750);
        assert_eq!(fs::metadata(dest.join("sub/deep")).unwrap().mode() & 0o777, 0o555);
        assert_eq!(fs::read_link(dest.join("link")).unwrap(), PathBuf::from("a.txt"));
        assert_eq!(fs::read_link(dest.join("dangling")).unwrap(), PathBuf::from("missing"));
        fs::set_permissions(dest.join("sub/deep"), fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn a_cross_device_move_leaves_what_changed_after_the_copy() {
        let d = tempfile::tempdir().unwrap();
        let (src, dest) = (d.path().join("src"), d.path().join("dest"));
        fs::create_dir_all(src.join("sub")).unwrap();
        for name in ["same.txt", "edited.txt", "sub/b.txt"] {
            fs::write(src.join(name), "old").unwrap();
        }
        let (mut c, _rx) = ctx();
        c.copied = Some(Vec::new());
        copy_entry(&mut c, &src, &dest, false).unwrap();
        fs::write(src.join("edited.txt"), "edited since").unwrap();
        fs::write(src.join("added.txt"), "added since").unwrap();
        let copied = c.copied.take().unwrap();
        remove_copied(&mut c, &copied).unwrap();
        let mut left: Vec<_> = fs::read_dir(&src).unwrap().map(|e| e.unwrap().file_name()).collect();
        left.sort();
        assert_eq!(left, ["added.txt", "edited.txt"]);
        assert_eq!(fs::read_to_string(src.join("added.txt")).unwrap(), "added since");
        assert!(matches!(left_in_place(&c), Err(Stop::Changed(m)) if m.contains("changed")));
    }

    #[test]
    fn a_file_put_in_place_of_the_copy_is_not_what_was_written() {
        let d = tempfile::tempdir().unwrap();
        let (src, dest) = (d.path().join("a.txt"), d.path().join("b.txt"));
        fs::write(&src, "mine").unwrap();
        let (mut c, _rx) = ctx();
        let m = fs::metadata(&src).unwrap();
        let (id, size) = copy_file(&mut c, &src, &dest, false, &m).unwrap().unwrap();
        assert!(item_version(&dest).unwrap().is_file(id, size));
        assert!(same_contents(&src, &dest));
        // The same size and time as the copy, and other bytes.
        let other = d.path().join("other");
        fs::write(&other, "else").unwrap();
        File::options().write(true).open(&other).unwrap().set_modified(m.modified().unwrap()).unwrap();
        fs::rename(&other, &dest).unwrap();
        assert!(!item_version(&dest).unwrap().is_file(id, size));
        assert!(!same_contents(&src, &dest));
        #[cfg(unix)]
        {
            fs::remove_file(&dest).unwrap();
            std::os::unix::fs::symlink(&src, &dest).unwrap();
            assert!(!same_contents(&src, &dest));
        }
    }

    #[test]
    fn a_cross_device_move_keeps_the_sources_whose_copies_are_gone() {
        let d = tempfile::tempdir().unwrap();
        let (src, dest) = (d.path().join("src"), d.path().join("dest"));
        fs::create_dir(&src).unwrap();
        for name in ["same.txt", "vanished.txt", "replaced.txt", "twin.txt"] {
            fs::write(src.join(name), "old").unwrap();
        }
        let (mut c, _rx) = ctx();
        c.copied = Some(Vec::new());
        copy_entry(&mut c, &src, &dest, false).unwrap();
        fs::remove_file(dest.join("vanished.txt")).unwrap();
        fs::remove_file(dest.join("replaced.txt")).unwrap();
        fs::write(dest.join("replaced.txt"), "someone else's").unwrap();
        // The size and time of the copy, and other bytes.
        let other = d.path().join("other");
        fs::write(&other, "new").unwrap();
        let time = fs::metadata(dest.join("twin.txt")).unwrap().modified().unwrap();
        File::options().write(true).open(&other).unwrap().set_modified(time).unwrap();
        fs::rename(&other, dest.join("twin.txt")).unwrap();
        let copied = c.copied.take().unwrap();
        remove_copied(&mut c, &copied).unwrap();
        let mut left: Vec<_> = fs::read_dir(&src).unwrap().map(|e| e.unwrap().file_name()).collect();
        left.sort();
        assert_eq!(left, ["replaced.txt", "twin.txt", "vanished.txt"]);
        assert!(matches!(left_in_place(&c), Err(Stop::Changed(m)) if m.contains("changed")));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn names_that_are_not_text_stay_apart_in_a_transfer() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;
        let names = [OsStr::from_bytes(b"a\xff"), OsStr::from_bytes(b"a\xfe")];
        for (mode, merged) in [(Mode::Copy, false), (Mode::Copy, true), (Mode::Move, true)] {
            let d = tempfile::tempdir().unwrap();
            let (src, out) = (d.path().join("src"), d.path().join("out"));
            fs::create_dir(&src).unwrap();
            fs::create_dir_all(out.join("src")).unwrap();
            for name in names {
                fs::write(src.join(name), name.as_bytes()).unwrap();
            }
            let (mut c, _rx) = ctx();
            c.sticky = Some(Resolution::Replace);
            let items: Vec<_> = if merged {
                vec![(src.clone(), out.clone())]
            } else {
                names.iter().map(|n| (src.join(n), out.join("src"))).collect()
            };
            transfer(&mut c, mode, &items).unwrap();
            for name in names {
                assert_eq!(fs::read(out.join("src").join(name)).unwrap(), name.as_bytes());
            }
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_read_only_copy_keeps_its_tags() {
        let d = tempfile::tempdir().unwrap();
        let (src, dest) = (d.path().join("a.txt"), d.path().join("b.txt"));
        fs::write(&src, "a").unwrap();
        let tags = marks::Edit { tags: Some(vec!["work".into()]), rating: Some(6) };
        if marks::write(&src, &tags).is_err() {
            return eprintln!("no extended attributes in the temporary folder, so tags went untested");
        }
        sys::set_mode(&src, 0o444).unwrap();
        let (mut c, _rx) = ctx();
        copy_entry(&mut c, &src, &dest, false).unwrap();
        assert_eq!(marks::read(&dest), marks::Marks { tags: vec!["work".into()], rating: 6 });
        assert_eq!(sys::mode(&fs::metadata(&dest).unwrap()) & 0o777, 0o444);
    }

    #[test]
    fn cross_device_replace_merges_and_overwrites() {
        let d = tempfile::tempdir().unwrap();
        let (src, dest) = (d.path().join("src"), d.path().join("dest"));
        fs::create_dir_all(src.join("sub")).unwrap();
        fs::create_dir_all(dest.join("sub")).unwrap();
        fs::write(src.join("a.txt"), "new").unwrap();
        fs::write(src.join("sub/b.txt"), "new b").unwrap();
        fs::write(dest.join("a.txt"), "old").unwrap();
        fs::write(dest.join("sub/b.txt"), "old b").unwrap();
        fs::write(dest.join("keep.txt"), "kept").unwrap();
        let (mut c, _rx) = ctx();
        c.force_exdev = true;
        move_entry(&mut c, &src, &dest, true).unwrap();
        assert!(!src.exists());
        assert_eq!(fs::read_to_string(dest.join("a.txt")).unwrap(), "new");
        assert_eq!(fs::read_to_string(dest.join("sub/b.txt")).unwrap(), "new b");
        assert_eq!(fs::read_to_string(dest.join("keep.txt")).unwrap(), "kept");
    }

    #[cfg(unix)]
    #[test]
    fn cross_device_move_keeps_a_source_holding_special_files() {
        use std::os::unix::fs::FileTypeExt;
        let d = tempfile::tempdir().unwrap();
        let src = d.path().join("tree");
        fs::create_dir(&src).unwrap();
        fs::write(src.join("a.txt"), "alpha").unwrap();
        let fifo = std::ffi::CString::new(src.join("pipe").into_os_string().into_encoded_bytes()).unwrap();
        // SAFETY: a NUL-terminated path.
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        let out = d.path().join("out");
        fs::create_dir(&out).unwrap();
        let (mut c, _rx) = ctx();
        c.force_exdev = true;
        match transfer(&mut c, Mode::Move, &[(src.clone(), out.clone())]) {
            Err(Stop::Failed(msg)) => assert_eq!(
                msg,
                "Copied, but kept the originals: they hold a pipe, socket or device that cannot be moved"
            ),
            other => panic!("expected a failure, got {other:?}"),
        }
        assert!(fs::symlink_metadata(src.join("pipe")).unwrap().file_type().is_fifo());
        assert_eq!(fs::read_to_string(out.join("tree/a.txt")).unwrap(), "alpha");
        assert!(c.pairs.is_empty(), "nothing to move back");
    }

    #[test]
    fn a_move_without_replace_never_overwrites() {
        let d = tempfile::tempdir().unwrap();
        let (a, b) = (d.path().join("a"), d.path().join("b"));
        fs::write(&a, "a").unwrap();
        fs::write(&b, "b").unwrap();
        let (mut c, _rx) = ctx();
        assert!(matches!(move_entry(&mut c, &a, &b, false), Err(Stop::Failed(m)) if m.contains("already exists")));
        assert_eq!(fs::read_to_string(&b).unwrap(), "b");
        assert!(a.exists());
    }

    #[test]
    fn renaming_onto_a_hard_link_of_itself_is_refused() {
        let d = tempfile::tempdir().unwrap();
        let (a, b) = (d.path().join("a"), d.path().join("b"));
        fs::write(&a, "a").unwrap();
        fs::hard_link(&a, &b).unwrap();
        let (mut c, _rx) = ctx();
        assert!(matches!(rename(&mut c, &a, "b"), Err(Stop::Failed(m)) if m.contains("already exists")));
        assert!(a.exists() && b.exists());
        assert!(c.pairs.is_empty());
    }

    #[test]
    fn large_copy_is_byte_exact_both_paths() {
        let d = tempfile::tempdir().unwrap();
        let src = d.path().join("f");
        let data: Vec<u8> = (0..(3 << 20) + 17).map(|i| (i % 251) as u8).collect();
        fs::write(&src, &data).unwrap();
        for (i, reflink) in [true, false].into_iter().enumerate() {
            let dest = d.path().join(format!("out{i}"));
            let (mut c, _rx) = ctx();
            c.reflink = reflink;
            copy_entry(&mut c, &src, &dest, false).unwrap();
            assert_eq!(fs::read(&dest).unwrap(), data);
            assert_eq!(c.done_bytes, data.len() as u64);
        }
    }
}
