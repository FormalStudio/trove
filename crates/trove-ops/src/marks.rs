//! A file's tags and star rating, where its file manager keeps them: the freedesktop
//! `user.xdg.tags` and `user.baloo.rating` extended attributes on Linux (what Dolphin reads),
//! Finder's tags on macOS, which has no rating.

use std::io;
use std::path::Path;

/// Whether this system keeps tags on files.
pub const TAGS: bool = cfg!(any(target_os = "linux", target_os = "macos"));
/// Whether it keeps a rating too.
pub const RATINGS: bool = cfg!(target_os = "linux");

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Marks {
    pub tags: Vec<String>,
    /// 0 to 10, two to a star as Baloo counts; 0 is unrated.
    pub rating: u8,
}

impl Marks {
    pub fn is_empty(&self) -> bool {
        self.tags.is_empty() && self.rating == 0
    }
}

/// A change to a file's marks: what is `None` stays as the file has it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Edit {
    pub tags: Option<Vec<String>>,
    pub rating: Option<u8>,
}

impl Edit {
    pub fn apply(&self, marks: &mut Marks) {
        if let Some(tags) = &self.tags {
            marks.tags.clone_from(tags);
        }
        if let Some(rating) = self.rating {
            marks.rating = rating;
        }
    }

    /// The edit that puts back what this one changes in `before`.
    pub(crate) fn inverse(&self, before: Marks) -> Self {
        Self { tags: self.tags.is_some().then_some(before.tags), rating: self.rating.map(|_| before.rating) }
    }
}

/// A comma separated list as tags: trimmed, without empty or repeated ones.
pub fn parse_tags(list: &str) -> Vec<String> {
    let mut tags: Vec<String> = Vec::new();
    for tag in list.split(',').map(str::trim).filter(|t| !t.is_empty()) {
        if !tags.iter().any(|t| t == tag) {
            tags.push(tag.to_owned());
        }
    }
    tags
}

#[cfg(target_os = "linux")]
mod system {
    use std::ffi::{CStr, CString};
    use std::io;
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;

    use super::{Edit, Marks, parse_tags};

    const TAGS: &CStr = c"user.xdg.tags";
    const RATING: &CStr = c"user.baloo.rating";

    fn get(path: &CStr, name: &CStr) -> Option<String> {
        // The largest value an attribute can have.
        let mut buf = [0u8; 65536];
        // SAFETY: both names are NUL terminated and `buf` is `buf.len()` long.
        let n = unsafe { libc::getxattr(path.as_ptr(), name.as_ptr(), buf.as_mut_ptr().cast(), buf.len()) };
        let n = usize::try_from(n).ok()?;
        Some(String::from_utf8_lossy(&buf[..n]).into_owned())
    }

    /// Sets `name` to `value`, or removes it when `value` is empty.
    fn set(path: &CStr, name: &CStr, value: &str) -> io::Result<()> {
        let done = if value.is_empty() {
            // SAFETY: both are NUL terminated.
            unsafe { libc::removexattr(path.as_ptr(), name.as_ptr()) }
        } else {
            // SAFETY: both names are NUL terminated and `value` is `value.len()` long.
            unsafe { libc::setxattr(path.as_ptr(), name.as_ptr(), value.as_ptr().cast(), value.len(), 0) }
        };
        if done == 0 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        if value.is_empty() && error.raw_os_error() == Some(libc::ENODATA) { Ok(()) } else { Err(error) }
    }

    fn c_path(path: &Path) -> io::Result<CString> {
        CString::new(path.as_os_str().as_bytes()).map_err(io::Error::other)
    }

    pub fn read(path: &Path) -> Marks {
        let Ok(path) = c_path(path) else { return Marks::default() };
        Marks {
            tags: get(&path, TAGS).map(|t| parse_tags(&t)).unwrap_or_default(),
            rating: get(&path, RATING).and_then(|r| r.trim().parse().ok()).map_or(0, |r: u8| r.min(10)),
        }
    }

    pub fn write(path: &Path, edit: &Edit) -> io::Result<()> {
        let path = c_path(path)?;
        if let Some(tags) = &edit.tags {
            set(&path, TAGS, &tags.join(","))?;
        }
        match edit.rating {
            Some(0) => set(&path, RATING, ""),
            Some(rating) => set(&path, RATING, &rating.to_string()),
            None => Ok(()),
        }
    }
}

#[cfg(target_os = "macos")]
mod system {
    use std::io;
    use std::path::Path;

    use objc2::rc::Retained;
    use objc2::runtime::AnyObject;
    use objc2_foundation::{NSArray, NSString, NSURL, NSURLTagNamesKey};

    use super::{Edit, Marks};

    pub fn read(path: &Path) -> Marks {
        let Some(url) = NSURL::from_file_path(path) else { return Marks::default() };
        let mut value: Option<Retained<AnyObject>> = None;
        // SAFETY: the key is an immutable string constant.
        let read = unsafe { url.getResourceValue_forKey_error(&mut value, NSURLTagNamesKey) };
        let names = value.filter(|_| read.is_ok()).and_then(|v| v.downcast::<NSArray>().ok());
        let tags = names
            .map(|a| a.iter().filter_map(|n| n.downcast::<NSString>().ok().map(|n| n.to_string())).collect())
            .unwrap_or_default();
        Marks { tags, rating: 0 }
    }

    pub fn write(path: &Path, edit: &Edit) -> io::Result<()> {
        let Some(tags) = &edit.tags else { return Ok(()) };
        let url = NSURL::from_file_path(path).ok_or_else(|| io::Error::other("not a file path"))?;
        let names: Vec<Retained<NSString>> = tags.iter().map(|t| NSString::from_str(t)).collect();
        let names = NSArray::from_retained_slice(&names);
        let value: &AnyObject = &names;
        // SAFETY: the key takes an array of strings.
        unsafe { url.setResourceValue_forKey_error(Some(value), NSURLTagNamesKey) }
            .map_err(|e| io::Error::other(e.localizedDescription().to_string()))
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
mod system {
    use std::io;
    use std::path::Path;

    use super::{Edit, Marks};

    pub fn read(_: &Path) -> Marks {
        Marks::default()
    }

    pub fn write(_: &Path, _: &Edit) -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }
}

/// What `path` carries; nothing when it cannot be read.
pub fn read(path: &Path) -> Marks {
    system::read(path)
}

pub fn write(path: &Path, edit: &Edit) -> io::Result<()> {
    system::write(path, edit)
}

/// Gives a copy the marks of its source, where the destination can hold them.
pub(crate) fn keep(source: &Path, copy: &Path) {
    let marks = read(source);
    if !marks.is_empty() {
        let _ = write(copy, &Edit { tags: Some(marks.tags), rating: Some(marks.rating) });
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn a_list_becomes_tags_without_repeats() {
        assert_eq!(parse_tags(" work, , to do,work "), ["work", "to do"]);
    }
}
