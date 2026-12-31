//! What differs by OS under the file operations: file identity, permission bits, links, names
//! and local time.

use std::ffi::OsStr;
use std::path::{Component, Path, Prefix};

#[cfg(unix)]
mod unix;
#[cfg(unix)]
pub(crate) use unix::*;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub(crate) use windows::*;

/// The server and share, or the device, that a Windows path names. Even a look at one signs in to
/// that server.
pub(crate) fn share(path: &Path) -> Option<(&OsStr, &OsStr)> {
    let Some(Component::Prefix(prefix)) = path.components().next() else { return None };
    match prefix.kind() {
        Prefix::UNC(server, share) | Prefix::VerbatimUNC(server, share) => Some((server, share)),
        Prefix::DeviceNS(device) | Prefix::Verbatim(device) => Some((device, OsStr::new(""))),
        Prefix::Disk(_) | Prefix::VerbatimDisk(_) => None,
    }
}
