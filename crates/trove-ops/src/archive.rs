use std::fs::{self, File, OpenOptions};
use std::io::{self, BufWriter, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;
use trove_i18n::tr;

use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, DateTime, ZipArchive, ZipWriter};

use crate::fsops::{CHUNK, count};
use crate::job::{At, Ctx, R, Stop, fail, io_message, name_of};
use crate::names::{exists, free_name, split_ext};
use crate::sys::{self, ModeExt, local_time};

fn zip_err(e: zip::result::ZipError) -> Stop {
    Stop::Failed(e.to_string())
}

struct Part(PathBuf, bool);

impl Drop for Part {
    fn drop(&mut self) {
        if self.1 {
            let _ = fs::remove_file(&self.0);
        }
    }
}

pub(crate) fn compress(ctx: &mut Ctx, paths: &[PathBuf], dest: &Path) -> R<()> {
    let Some(first) = paths.first() else {
        return fail(tr!("Nothing to compress"));
    };
    let target = if dest.is_dir() {
        let name = if paths.len() == 1 { format!("{}.zip", name_of(first)) } else { "Archive.zip".to_owned() };
        dest.join(name)
    } else {
        dest.to_path_buf()
    };
    let Some(dir) = target.parent() else {
        return fail(tr!("Invalid archive location"));
    };
    let final_path = dir.join(free_name(dir, &name_of(&target), false));
    count(ctx, paths)?;

    let tmp = dir.join(format!(".{}.trove-part", name_of(&final_path)));
    let file = OpenOptions::new().write(true).create_new(true).unix_mode(0o666).open(&tmp).at(&tmp)?;
    let mut guard = Part(tmp.clone(), true);
    let mut zip = ZipWriter::new(BufWriter::new(file));
    for path in paths {
        add_entry(ctx, &mut zip, path, &name_of(path))?;
    }
    zip.finish().map_err(zip_err)?.flush().at(&tmp)?;
    fs::rename(&tmp, &final_path).at(&final_path)?;
    guard.1 = false;
    ctx.made(final_path);
    ctx.progress(true);
    Ok(())
}

fn zip_time(m: &fs::Metadata) -> Option<DateTime> {
    let (y, mo, d, h, mi, s) = local_time(m.modified().ok()?);
    DateTime::from_date_and_time(u16::try_from(y).ok()?, mo as u8, d as u8, h as u8, mi as u8, s as u8).ok()
}

fn add_entry<W: Write + io::Seek>(ctx: &mut Ctx, zip: &mut ZipWriter<W>, path: &Path, name: &str) -> R<()> {
    ctx.check_cancel()?;
    ctx.set_current(path);
    let m = fs::symlink_metadata(path).at(path)?;
    let mut opts = SimpleFileOptions::default()
        .compression_method(CompressionMethod::Deflated)
        .unix_permissions(sys::mode(&m) & 0o7777)
        .large_file(m.len() >= u64::from(u32::MAX));
    if let Some(t) = zip_time(&m) {
        opts = opts.last_modified_time(t);
    }
    let ft = m.file_type();
    if ft.is_dir() {
        zip.add_directory(format!("{name}/"), opts).map_err(zip_err)?;
        let mut children: Vec<PathBuf> =
            fs::read_dir(path).at(path)?.filter_map(Result::ok).map(|e| e.path()).collect();
        children.sort();
        for child in children {
            add_entry(ctx, zip, &child, &format!("{name}/{}", name_of(&child)))?;
        }
    } else if ft.is_symlink() {
        let target = fs::read_link(path).at(path)?;
        zip.add_symlink(name, target.to_string_lossy(), opts).map_err(zip_err)?;
    } else if ft.is_file() {
        zip.start_file(name, opts).map_err(zip_err)?;
        let mut input = File::open(path).at(path)?;
        let mut buf = vec![0u8; 128 * 1024];
        loop {
            ctx.check_cancel()?;
            let n = input.read(&mut buf).at(path)?;
            if n == 0 {
                break;
            }
            zip.write_all(&buf[..n]).at(path)?;
            ctx.add_bytes(n as u64);
        }
    } else {
        return Ok(());
    }
    ctx.finish_item();
    Ok(())
}

const TAR_SUFFIXES: [&str; 8] = [".tar", ".tgz", ".tbz2", ".txz", ".tar.gz", ".tar.bz2", ".tar.xz", ".tar.zst"];

fn is_zip(name: &str) -> bool {
    name.to_ascii_lowercase().ends_with(".zip")
}

fn is_tar(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    TAR_SUFFIXES.iter().any(|s| lower.ends_with(s))
}

/// "photos.zip" -> "photos", "src.tar.gz" -> "src".
fn archive_stem(name: &str) -> &str {
    let lower = name.to_ascii_lowercase();
    for suffix in TAR_SUFFIXES {
        if lower.ends_with(suffix) {
            return &name[..name.len() - suffix.len()];
        }
    }
    split_ext(name, false).0
}

pub(crate) fn find_in_path(tool: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    let file = sys::exe_name(tool);
    std::env::split_paths(&path).map(|d| d.join(&*file)).find(|p| p.is_file())
}

/// What was at a path: which item, and how its contents stood.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Version {
    id: (u64, u64),
    /// Tells a new file from the deleted one whose id it got.
    born: Option<std::time::SystemTime>,
    folder: bool,
    size: u64,
    modified: std::time::SystemTime,
}

impl Version {
    /// Whether `now` is still this item. A folder's own times change with every entry added or
    /// taken out, so for one only the identity counts.
    pub fn still(&self, now: &Self) -> bool {
        self == now || (self.folder && now.folder && self.id == now.id && self.born == now.born)
    }

    /// Whether `now` can still be what a copy left here. Another id does not rule it out: FAT and
    /// exFAT drives give a file a new one once it falls out of the cache.
    pub fn holds(&self, now: &Self) -> bool {
        self.folder == now.folder && (self.folder || (self.size == now.size && self.modified == now.modified))
    }

    /// Whether this is a file of `size` bytes with that id.
    pub fn is_file(&self, id: (u64, u64), size: u64) -> bool {
        !self.folder && self.id == id && self.size == size
    }
}

fn version(path: &Path) -> R<Version> {
    let m = fs::symlink_metadata(path).at(path)?;
    if !m.is_file() {
        return fail(tr!("Choose a regular archive file"));
    }
    metadata_version(path, &m)
}

pub(crate) fn item_version(path: &Path) -> R<Version> {
    metadata_version(path, &fs::symlink_metadata(path).at(path)?)
}

pub(crate) fn metadata_version(path: &Path, m: &fs::Metadata) -> R<Version> {
    let Some(id) = sys::identity(m, path) else {
        return fail(tr!("Cannot identify \"{name}\"", name = name_of(path)));
    };
    Ok(Version { id, born: m.created().ok(), folder: m.is_dir(), size: m.len(), modified: m.modified().at(path)? })
}

pub(crate) fn extract_and_trash(ctx: &mut Ctx, archive: &Path) -> R<()> {
    let Some(parent) = archive.parent() else { return fail(tr!("Invalid archive location")) };
    let before = version(archive)?;
    extract(ctx, archive, parent)?;
    trash_if_complete(ctx, archive, before)
}

fn trash_if_complete(ctx: &mut Ctx, archive: &Path, before: Version) -> R<()> {
    ctx.check_cancel()?;
    if ctx.created.is_empty() || ctx.skipped > 0 {
        return fail(tr!("Extraction was incomplete. The archive was left in place"));
    }
    if version(archive)? != before {
        return fail(tr!("The archive changed during extraction and was left in place"));
    }
    crate::trash::trash_paths(ctx, &[archive.to_path_buf()])
}

pub(crate) fn extract(ctx: &mut Ctx, archive: &Path, dest_dir: &Path) -> R<()> {
    let name = name_of(archive);
    fs::metadata(archive).at(archive)?;
    if !fs::metadata(dest_dir).at(dest_dir)?.is_dir() {
        return fail(tr!("{name} is not a folder", name = name_of(dest_dir)));
    }
    let staging = staging(dest_dir, &name)?;
    let result = extract_into(ctx, archive, &name, &staging);
    let placed = result.and_then(|()| place_extracted(ctx, &staging, dest_dir, archive_stem(&name)));
    let _ = fs::remove_dir_all(&staging);
    placed?;
    ctx.progress(true);
    Ok(())
}

/// Makes the hidden folder in `dest_dir` that an archive called `name` is unpacked into first.
pub(crate) fn staging(dest_dir: &Path, name: &str) -> R<PathBuf> {
    let staging = (0u32..)
        .map(|n| dest_dir.join(format!(".{name}.trove-extract-{}-{n}", std::process::id())))
        .find(|p| !exists(p))
        .unwrap_or_else(|| dest_dir.join(".trove-extract"));
    fs::create_dir(&staging).at(&staging)?;
    Ok(staging)
}

fn extract_into(ctx: &mut Ctx, archive: &Path, name: &str, staging: &Path) -> R<()> {
    ctx.set_current(archive);
    if is_zip(name) {
        return extract_zip(ctx, archive, staging);
    }
    // Both refuse absolute and ".." members by default and never extract through a symlink the
    // archive made (GNU tar holds such links back as placeholders), as long as -P is never passed.
    if let Some(bsdtar) = find_in_path("bsdtar") {
        return run_tool(
            ctx,
            Command::new(bsdtar).arg("--no-same-owner").arg("-xf").arg(archive).arg("-C").arg(staging),
        );
    }
    if is_tar(name) {
        if let Some(tar) = find_in_path("tar") {
            return run_tool(
                ctx,
                Command::new(tar).arg("--no-same-owner").arg("-xf").arg(archive).arg("-C").arg(staging),
            );
        }
        return fail(tr!("Cannot extract \"{name}\": tar is not installed", name = name));
    }
    fail(tr!("Cannot extract \"{name}\": bsdtar is not installed", name = name))
}

fn run_tool(ctx: &mut Ctx, cmd: &mut Command) -> R<()> {
    // Keep UTF-8 filenames and avoid startup warnings when a remote locale is unavailable.
    #[cfg(target_os = "linux")]
    cmd.env("LC_ALL", "C.UTF-8");
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| Stop::Failed(io_message(&e)))?;
    // Drain while the tool runs so a long list of warnings cannot fill the pipe.
    // Even a zero exit with warnings is insufficient to discard the original.
    let mut stderr = child.stderr.take().ok_or_else(|| Stop::Failed(tr!("Cannot read extraction warnings").into()))?;
    let warnings = std::thread::spawn(move || {
        let mut first = Vec::new();
        stderr.by_ref().take(4096).read_to_end(&mut first)?;
        io::copy(&mut stderr, &mut io::sink())?;
        io::Result::Ok(first)
    });
    loop {
        if ctx.cancel.load(std::sync::atomic::Ordering::Relaxed) {
            let _ = child.kill();
            let _ = child.wait();
            return Err(Stop::Cancelled);
        }
        match child.try_wait() {
            Ok(Some(status)) => {
                let bytes = warnings
                    .join()
                    .ok()
                    .and_then(Result::ok)
                    .ok_or_else(|| Stop::Failed(tr!("Cannot read extraction warnings").into()))?;
                if status.success() {
                    if !bytes.is_empty() {
                        ctx.skipped += 1;
                    }
                    return Ok(());
                }
                let err = String::from_utf8_lossy(&bytes);
                let line = err.lines().next().unwrap_or(tr!("the archive could not be read"));
                return fail(tr!("Extract failed: {line}", line = line));
            }
            Ok(None) => {
                ctx.progress(false);
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(e) => return Err(Stop::Failed(io_message(&e))),
        }
    }
}

fn extract_zip(ctx: &mut Ctx, archive: &Path, staging: &Path) -> R<()> {
    let file = File::open(archive).at(archive)?;
    let mut zip = ZipArchive::new(file).map_err(zip_err)?;
    // Indexed iteration keeps only the last entry for each name.
    if zip.has_duplicate_names() {
        ctx.skipped += 1;
    }
    ctx.total_files = zip.len() as u64;
    for i in 0..zip.len() {
        ctx.check_cancel()?;
        let mut entry = zip.by_index(i).map_err(zip_err)?;
        let unsafe_path = || fail(tr!("Unsafe path in archive: {path}", path = entry.name().unwrap_or_default()));
        let Some(rel) = entry.enclosed_name() else {
            return unsafe_path();
        };
        if !rel.components().all(|c| matches!(c, Component::Normal(_))) || through_symlink(staging, &rel) {
            return unsafe_path();
        }
        let out = staging.join(rel);
        ctx.set_current(&out);
        if entry.is_dir() {
            fs::create_dir_all(&out).at(&out)?;
        } else {
            if let Some(parent) = out.parent() {
                fs::create_dir_all(parent).at(parent)?;
            }
            if entry.is_symlink() {
                let mut target = String::new();
                entry.read_to_string(&mut target).at(&out)?;
                if sys::share(Path::new(&target)).is_some() {
                    return fail(tr!("Unsafe path in archive: {path}", path = name_of(&out)));
                }
                sys::symlink(Path::new(&target), &out).at(&out)?;
            } else {
                let mut f = sys::no_follow(OpenOptions::new().write(true).create_new(true).unix_mode(0o600))
                    .open(&out)
                    .at(&out)?;
                let mut buf = vec![0u8; CHUNK.min(256 * 1024)];
                loop {
                    ctx.check_cancel()?;
                    let n = entry.read(&mut buf).at(&out)?;
                    if n == 0 {
                        break;
                    }
                    f.write_all(&buf[..n]).at(&out)?;
                    ctx.add_bytes(n as u64);
                }
                if let Some(mode) = entry.unix_mode() {
                    sys::set_file_mode(&f, mode & 0o7777).at(&out)?;
                }
            }
        }
        ctx.finish_item();
    }
    Ok(())
}

/// Whether any part of `rel` under `staging` is a symlink an earlier entry made, which writing
/// through would land outside staging.
pub(crate) fn through_symlink(staging: &Path, rel: &Path) -> bool {
    let mut at = staging.to_path_buf();
    rel.components().any(|c| {
        at.push(c);
        fs::symlink_metadata(&at).is_ok_and(|m| m.file_type().is_symlink())
    })
}

/// A single top-level entry goes straight into `dest_dir`; anything else lands in a new folder
/// named after the archive.
fn place_extracted(ctx: &mut Ctx, staging: &Path, dest_dir: &Path, stem: &str) -> R<()> {
    let mut entries: Vec<PathBuf> =
        fs::read_dir(staging).at(staging)?.map(|e| e.map(|e| e.path())).collect::<io::Result<_>>().at(staging)?;
    if entries.is_empty() {
        return fail(tr!("The archive is empty"));
    }
    let (from, name) = if entries.len() == 1 {
        let only = entries.remove(0);
        let name = name_of(&only);
        (only, name)
    } else {
        (staging.to_path_buf(), if stem.is_empty() { "Extracted".to_owned() } else { stem.to_owned() })
    };
    let is_dir = fs::symlink_metadata(&from).at(&from)?.is_dir();
    let dest = dest_dir.join(free_name(dest_dir, &name, is_dir));
    ctx.check_cancel()?;
    fs::rename(&from, &dest).at(&dest)?;
    ctx.made(dest);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{JobId, TrashConfig};
    use std::sync::{Arc, atomic::AtomicBool};

    fn context(dir: &Path) -> Ctx {
        let trash = TrashConfig { data_home: dir.join("share"), uid: 0, mounts: Some(Vec::new()), native: false };
        Ctx::new(
            JobId(1),
            flume::unbounded().0,
            flume::unbounded().1,
            Arc::new(AtomicBool::new(false)),
            Arc::new(trash),
        )
    }

    #[test]
    fn extract_and_trash_cancelled_during_the_last_file_leaves_the_archive_alone() {
        let dir = tempfile::tempdir().unwrap();
        let archive = dir.path().join("notes.zip");
        let mut zip = ZipWriter::new(File::create(&archive).unwrap());
        zip.start_file("note.txt", SimpleFileOptions::default()).unwrap();
        zip.write_all(b"hello").unwrap();
        zip.finish().unwrap();
        let mut ctx = context(dir.path());
        ctx.cancel_after_bytes = Some(1);
        assert!(matches!(extract_and_trash(&mut ctx, &archive), Err(Stop::Cancelled)));
        assert!(archive.is_file());
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn extract_and_trash_does_not_trash_a_replacement_or_a_partial_result() {
        let dir = tempfile::tempdir().unwrap();
        let archive = dir.path().join("notes.zip");
        fs::write(&archive, b"old").unwrap();
        let mut ctx = context(dir.path());
        ctx.created.push(dir.path().join("note.txt"));
        ctx.skipped = 1;
        assert!(trash_if_complete(&mut ctx, &archive, version(&archive).unwrap()).is_err());
        let before = version(&archive).unwrap();
        fs::rename(&archive, dir.path().join("old.zip")).unwrap();
        fs::write(&archive, b"new").unwrap();
        ctx.skipped = 0;
        assert!(trash_if_complete(&mut ctx, &archive, before).is_err());
        assert_eq!(fs::read(&archive).unwrap(), b"new");
        assert!(ctx.trashed.is_empty());
    }
}
