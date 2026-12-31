use std::borrow::Cow;
use std::ffi::OsString;
use std::fs::{self, DirBuilder, File, FileType, Metadata, OpenOptions};
use std::io;
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};
use trove_i18n::tr_mark;

/// The raw error a rename across file systems fails with.
pub(crate) const CROSS_DEVICE: i32 = libc::EXDEV;

pub(crate) const BAD_NAME: &str = tr_mark!("The name cannot contain \"/\"");

pub(crate) fn bad_name_char(c: char) -> bool {
    c == '/' || c == '\0'
}

pub(crate) fn dev(m: &Metadata, _path: &Path) -> Option<u64> {
    Some(m.dev())
}

pub(crate) fn identity(m: &Metadata, _: &Path) -> Option<(u64, u64)> {
    Some((m.dev(), m.ino()))
}

pub(crate) fn file_identity(f: &File) -> Option<(u64, u64)> {
    f.metadata().ok().map(|m| (m.dev(), m.ino()))
}

pub(crate) fn same_file(a: &Metadata, _: &Path, b: &Metadata, _: &Path) -> bool {
    a.dev() == b.dev() && a.ino() == b.ino()
}

pub(crate) fn mode(m: &Metadata) -> u32 {
    m.mode()
}

pub(crate) fn owner(m: &Metadata) -> u32 {
    m.uid()
}

pub(crate) fn set_file_mode(f: &File, mode: u32) -> io::Result<()> {
    f.set_permissions(fs::Permissions::from_mode(mode))
}

pub(crate) fn set_mode(path: &Path, mode: u32) -> io::Result<()> {
    fs::set_permissions(path, fs::Permissions::from_mode(mode))
}

/// Permission bits for something being created.
pub(crate) trait ModeExt {
    fn unix_mode(&mut self, mode: u32) -> &mut Self;
}

impl ModeExt for OpenOptions {
    fn unix_mode(&mut self, mode: u32) -> &mut Self {
        self.mode(mode)
    }
}

impl ModeExt for DirBuilder {
    fn unix_mode(&mut self, mode: u32) -> &mut Self {
        self.mode(mode)
    }
}

/// Fails the open rather than follow a link at the last component.
pub(crate) fn no_follow(o: &mut OpenOptions) -> &mut OpenOptions {
    o.custom_flags(libc::O_NOFOLLOW)
}

pub(crate) fn symlink(target: &Path, link: &Path) -> io::Result<()> {
    std::os::unix::fs::symlink(target, link)
}

/// Recreates the link `ft` describes, pointing at `target`.
pub(crate) fn copy_symlink(_ft: &FileType, target: &Path, link: &Path) -> io::Result<()> {
    std::os::unix::fs::symlink(target, link)
}

pub(crate) fn uid() -> u32 {
    // SAFETY: getuid cannot fail.
    unsafe { libc::getuid() }
}

/// Whether chmod(2) on a file owned by `uid` can succeed for this process: it owns the file,
/// or it is root.
pub(crate) fn may_change_mode(uid: u32) -> bool {
    // SAFETY: geteuid has no preconditions and cannot fail.
    let me = unsafe { libc::geteuid() };
    me == 0 || me == uid
}

pub(crate) fn home() -> Option<OsString> {
    std::env::var_os("HOME")
}

/// `tool` as a file name on PATH.
pub(crate) fn exe_name(tool: &str) -> Cow<'_, str> {
    Cow::Borrowed(tool)
}

/// A file name another program wrote as bytes.
pub(crate) fn os_name(bytes: &[u8]) -> OsString {
    OsString::from_vec(bytes.to_vec())
}

/// Only Windows opens a console for a program without a window.
pub(crate) fn no_console(_: &mut Command) {}

/// The time a local (year, month, day, hour, minute, second) names.
pub(crate) fn from_local_time(
    (year, month, day, hour, minute, second): (i32, u32, u32, u32, u32, u32),
) -> Option<SystemTime> {
    // SAFETY: tm is plain data and mktime reads and normalises it.
    let secs = unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        tm.tm_year = year - 1900;
        tm.tm_mon = month as i32 - 1;
        tm.tm_mday = day as i32;
        tm.tm_hour = hour as i32;
        tm.tm_min = minute as i32;
        tm.tm_sec = second as i32;
        tm.tm_isdst = -1;
        libc::mktime(&mut tm)
    };
    UNIX_EPOCH.checked_add(std::time::Duration::from_secs(u64::try_from(secs).ok()?))
}

/// Broken-down local time of `t`: (year, month, day, hour, minute, second).
pub(crate) fn local_time(t: SystemTime) -> (i32, u32, u32, u32, u32, u32) {
    let secs = t.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs()) as libc::time_t;
    // SAFETY: tm is plain data and localtime_r fills it from the valid pointers.
    let tm = unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&secs, &mut tm);
        tm
    };
    (
        tm.tm_year + 1900,
        (tm.tm_mon + 1) as u32,
        tm.tm_mday as u32,
        tm.tm_hour as u32,
        tm.tm_min as u32,
        tm.tm_sec as u32,
    )
}

/// The mark the system keeps on a downloaded file, to ask before it runs.
#[cfg(target_os = "macos")]
pub(crate) fn downloaded(path: &Path) -> Option<Vec<u8>> {
    let path = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).ok()?;
    let mut mark = vec![0u8; 1024];
    // SAFETY: both strings are NUL-terminated and the buffer holds `mark.len()` writable bytes.
    let n = unsafe {
        libc::getxattr(
            path.as_ptr(),
            QUARANTINE.as_ptr(),
            mark.as_mut_ptr().cast(),
            mark.len(),
            0,
            libc::XATTR_NOFOLLOW,
        )
    };
    mark.truncate(usize::try_from(n).ok()?);
    Some(mark)
}

#[cfg(target_os = "macos")]
pub(crate) fn mark_downloaded(path: &Path, mark: &[u8]) -> io::Result<()> {
    let path = std::ffi::CString::new(path.as_os_str().as_encoded_bytes())?;
    // SAFETY: both strings are NUL-terminated and `mark` is `mark.len()` readable bytes.
    let rc = unsafe {
        libc::setxattr(path.as_ptr(), QUARANTINE.as_ptr(), mark.as_ptr().cast(), mark.len(), 0, libc::XATTR_NOFOLLOW)
    };
    if rc == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
}

#[cfg(target_os = "macos")]
const QUARANTINE: &std::ffi::CStr = c"com.apple.quarantine";

/// Linux has no mark that anything asks about.
#[cfg(not(target_os = "macos"))]
pub(crate) fn downloaded(_: &Path) -> Option<Vec<u8>> {
    None
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn mark_downloaded(_: &Path, _: &[u8]) -> io::Result<()> {
    Ok(())
}
