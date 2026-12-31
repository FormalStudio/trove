use std::fs::{self, Metadata};
use std::path::{Path, PathBuf};
use std::time::SystemTime;
use trove_i18n::tr;

use crate::mime;
use crate::size::image_size;

#[derive(Clone, Debug, PartialEq)]
pub struct Info {
    pub path: PathBuf,
    pub is_dir: bool,
    /// Apparent size in bytes.
    pub size: u64,
    pub modified: Option<SystemTime>,
    pub created: Option<SystemTime>,
    pub accessed: Option<SystemTime>,
    /// `ls -l` style, e.g. `drwxr-xr-x`.
    pub mode: String,
    /// What the user running this may do with it.
    pub access: Access,
    pub owner: String,
    pub group: String,
    pub mime: String,
    pub link_target: Option<PathBuf>,
    pub dimensions: Option<(u32, u32)>,
    /// How many entries a folder has, hidden ones included.
    pub items: Option<usize>,
}

impl Info {
    /// What is known of the entry of an archive at `path`, which is nobody's yet.
    pub fn in_archive(
        path: &Path,
        is_dir: bool,
        size: u64,
        modified: Option<SystemTime>,
        items: Option<usize>,
    ) -> Self {
        Self {
            path: path.to_path_buf(),
            is_dir,
            size,
            modified,
            created: None,
            accessed: None,
            mode: String::new(),
            access: Access::ReadOnly,
            owner: String::new(),
            group: String::new(),
            mime: mime::mime_of(path, is_dir),
            link_target: None,
            dimensions: None,
            items,
        }
    }
}

/// On a worker thread: stats and reads headers, so never call it from the UI thread directly.
pub fn info(path: PathBuf) -> flume::Receiver<Info> {
    let (tx, rx) = flume::bounded(1);
    let spawned = std::thread::Builder::new().name("trove-info".into()).spawn(move || {
        if let Some(i) = info_blocking(&path) {
            let _ = tx.send(i);
        }
    });
    drop(spawned);
    rx
}

/// Blocking form of [`info`]. `None` when the path cannot be stat'd.
pub fn info_blocking(path: &Path) -> Option<Info> {
    let lstat = fs::symlink_metadata(path).ok()?;
    let link_target = lstat.file_type().is_symlink().then(|| fs::read_link(path).ok()).flatten();
    // Size, dates and mime describe what a link points at; mode and owner describe the link.
    let target: Metadata =
        if link_target.is_some() { fs::metadata(path).unwrap_or_else(|_| lstat.clone()) } else { lstat.clone() };
    let is_dir = target.is_dir();
    let mime = mime::mime_of(path, is_dir);
    let dimensions = (!is_dir && mime.starts_with("image/")).then(|| image_size(path)).flatten();
    Some(Info {
        path: path.to_path_buf(),
        is_dir,
        size: target.len(),
        modified: target.modified().ok(),
        created: target.created().ok(),
        accessed: target.accessed().ok(),
        mode: mode_string(&lstat),
        access: access_of(path),
        owner: owner_name(&lstat),
        group: group_name_of(&lstat),
        mime,
        link_target,
        dimensions,
        items: is_dir.then(|| fs::read_dir(path).ok().map(|d| d.flatten().count())).flatten(),
    })
}

/// Whether the user running this may read and write a file, by `access(2)`, which also counts
/// ACLs and a read-only mount.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Access {
    ReadWrite,
    ReadOnly,
    WriteOnly,
    None,
}

impl Access {
    pub fn label(self) -> &'static str {
        match self {
            Access::ReadWrite => tr!("Read and write"),
            Access::ReadOnly => tr!("Read only"),
            Access::WriteOnly => tr!("Write only"),
            Access::None => tr!("No access"),
        }
    }
}

#[cfg(unix)]
fn access_of(path: &Path) -> Access {
    use std::os::unix::ffi::OsStrExt;
    let Ok(c) = std::ffi::CString::new(path.as_os_str().as_bytes()) else { return Access::None };
    // SAFETY: `c` is a NUL-terminated path that outlives both calls.
    let can = |mode| unsafe { libc::access(c.as_ptr(), mode) } == 0;
    match (can(libc::R_OK), can(libc::W_OK)) {
        (true, true) => Access::ReadWrite,
        (true, false) => Access::ReadOnly,
        (false, true) => Access::WriteOnly,
        (false, false) => Access::None,
    }
}

#[cfg(not(unix))]
fn access_of(path: &Path) -> Access {
    match fs::metadata(path) {
        Ok(m) if m.permissions().readonly() => Access::ReadOnly,
        Ok(_) => Access::ReadWrite,
        Err(_) => Access::None,
    }
}

pub(crate) fn mode_string(m: &Metadata) -> String {
    let kind = kind_char(m.file_type());
    let mode = trove_fs::os::mode_uid_gid(m).0;
    let bit = |mask: u32, ch: char| if mode & mask != 0 { ch } else { '-' };
    let exec = |x: u32, special: u32, on: char, off: char| match (mode & x != 0, mode & special != 0) {
        (true, true) => on,
        (false, true) => off,
        (true, false) => 'x',
        (false, false) => '-',
    };
    [
        kind,
        bit(0o400, 'r'),
        bit(0o200, 'w'),
        exec(0o100, 0o4000, 's', 'S'),
        bit(0o040, 'r'),
        bit(0o020, 'w'),
        exec(0o010, 0o2000, 's', 'S'),
        bit(0o004, 'r'),
        bit(0o002, 'w'),
        exec(0o001, 0o1000, 't', 'T'),
    ]
    .iter()
    .collect()
}

#[cfg(unix)]
fn kind_char(ft: fs::FileType) -> char {
    use std::os::unix::fs::FileTypeExt;
    if ft.is_dir() {
        'd'
    } else if ft.is_symlink() {
        'l'
    } else if ft.is_block_device() {
        'b'
    } else if ft.is_char_device() {
        'c'
    } else if ft.is_fifo() {
        'p'
    } else if ft.is_socket() {
        's'
    } else {
        '-'
    }
}

#[cfg(not(unix))]
fn kind_char(ft: fs::FileType) -> char {
    if ft.is_dir() {
        'd'
    } else if ft.is_symlink() {
        'l'
    } else {
        '-'
    }
}

#[cfg(unix)]
fn owner_name(m: &Metadata) -> String {
    user_name(trove_fs::os::mode_uid_gid(m).1)
}

#[cfg(unix)]
fn group_name_of(m: &Metadata) -> String {
    group_name(trove_fs::os::mode_uid_gid(m).2)
}

/// Windows owners are SIDs; the pane shows nothing for them.
#[cfg(not(unix))]
fn owner_name(_: &Metadata) -> String {
    String::new()
}

#[cfg(not(unix))]
fn group_name_of(_: &Metadata) -> String {
    String::new()
}

#[cfg(unix)]
pub(crate) fn user_name(uid: u32) -> String {
    let mut buf = vec![0u8; 1024];
    loop {
        // SAFETY: zeroed passwd is a valid out-parameter; buf outlives the call and its length is passed.
        let mut pw: libc::passwd = unsafe { std::mem::zeroed() };
        let mut out: *mut libc::passwd = std::ptr::null_mut();
        let rc = unsafe { libc::getpwuid_r(uid, &mut pw, buf.as_mut_ptr().cast(), buf.len(), &mut out) };
        if rc == libc::ERANGE && buf.len() < 1 << 20 {
            buf.resize(buf.len() * 4, 0);
            continue;
        }
        if rc != 0 || out.is_null() {
            return uid.to_string();
        }
        // SAFETY: on success pw_name points into buf, NUL terminated.
        return unsafe { std::ffi::CStr::from_ptr(pw.pw_name) }.to_string_lossy().into_owned();
    }
}

/// Windows owners are SIDs.
#[cfg(not(unix))]
pub(crate) fn user_name(uid: u32) -> String {
    uid.to_string()
}

#[cfg(unix)]
fn group_name(gid: u32) -> String {
    let mut buf = vec![0u8; 1024];
    loop {
        // SAFETY: as in `user_name`.
        let mut gr: libc::group = unsafe { std::mem::zeroed() };
        let mut out: *mut libc::group = std::ptr::null_mut();
        let rc = unsafe { libc::getgrgid_r(gid, &mut gr, buf.as_mut_ptr().cast(), buf.len(), &mut out) };
        if rc == libc::ERANGE && buf.len() < 1 << 20 {
            buf.resize(buf.len() * 4, 0);
            continue;
        }
        if rc != 0 || out.is_null() {
            return gid.to_string();
        }
        // SAFETY: on success gr_name points into buf, NUL terminated.
        return unsafe { std::ffi::CStr::from_ptr(gr.gr_name) }.to_string_lossy().into_owned();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::os::unix::fs::{PermissionsExt, symlink};

    #[cfg(unix)]
    #[test]
    fn mode_strings() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("f");
        fs::write(&f, "x").unwrap();
        fs::set_permissions(&f, fs::Permissions::from_mode(0o4755)).unwrap();
        assert_eq!(mode_string(&fs::metadata(&f).unwrap()), "-rwsr-xr-x");
        fs::set_permissions(&f, fs::Permissions::from_mode(0o640)).unwrap();
        assert_eq!(mode_string(&fs::metadata(&f).unwrap()), "-rw-r-----");
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o1777)).unwrap();
        assert_eq!(mode_string(&fs::metadata(dir.path()).unwrap()), "drwxrwxrwt");
    }

    #[cfg(unix)]
    #[test]
    fn info_for_file_dir_and_link() {
        let dir = tempfile::tempdir().unwrap();
        let png = dir.path().join("a.png");
        let mut bytes = Vec::new();
        image::DynamicImage::new_rgb8(7, 5)
            .write_to(&mut std::io::Cursor::new(&mut bytes), image::ImageFormat::Png)
            .unwrap();
        fs::write(&png, &bytes).unwrap();
        let i = info_blocking(&png).unwrap();
        assert_eq!((i.size, i.mime.as_str(), i.dimensions), (bytes.len() as u64, "image/png", Some((7, 5))));
        assert!(i.modified.is_some() && !i.owner.is_empty() && !i.group.is_empty());
        let folder = info_blocking(dir.path()).unwrap();
        assert_eq!((folder.mime.as_str(), folder.items), ("inode/directory", Some(1)));
        let link = dir.path().join("l");
        symlink(&png, &link).unwrap();
        let l = info_blocking(&link).unwrap();
        assert_eq!(l.link_target.as_deref(), Some(png.as_path()));
        assert!(l.mode.starts_with('l'));
        assert_eq!(l.size, bytes.len() as u64);
        assert!(info_blocking(&dir.path().join("missing")).is_none());
    }

    #[test]
    fn heic_info_carries_dimensions() {
        let dir = tempfile::tempdir().unwrap();
        let heic = dir.path().join("IMG_0001.HEIC");
        fs::write(&heic, include_bytes!("../tests/fixtures/tiny.heic")).unwrap();
        let i = info_blocking(&heic).unwrap();
        assert_eq!((i.mime.as_str(), i.dimensions), ("image/heic", Some((64, 48))));
    }

    #[test]
    fn channel_form_delivers() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("t.txt");
        fs::write(&f, "hi").unwrap();
        let i = info(f).recv().unwrap();
        assert_eq!(i.size, 2);
    }
}
