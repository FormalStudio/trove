//! The values of the listing's costly columns. Every call here blocks: run it off the main
//! thread.

use std::fs;
use std::path::Path;
use std::time::Duration;

use lofty::file::{AudioFile, TaggedFileExt};
use lofty::tag::Accessor;
use trove_fs::FileKind;

use crate::size::image_size;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Facts {
    pub owner: Option<String>,
    pub dimensions: Option<(u32, u32)>,
    pub duration: Option<Duration>,
    pub artist: Option<String>,
    pub album: Option<String>,
}

/// Which of the values to read.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Want {
    pub owner: bool,
    pub dimensions: bool,
    pub media: bool,
}

/// `uid` is the file's owner, when the listing has it.
pub fn facts(path: &Path, uid: Option<u32>, want: Want) -> Facts {
    let mut out = Facts { owner: uid.filter(|_| want.owner).map(crate::info::user_name), ..Facts::default() };
    if !want.dimensions && !want.media {
        return out;
    }
    // Opening a pipe or a device would wait on whoever is at its other end.
    if !fs::metadata(path).is_ok_and(|m| m.is_file()) {
        return out;
    }
    let kind = path.file_name().map_or(FileKind::Unknown, |n| FileKind::from_name(&n.to_string_lossy()));
    if want.dimensions && kind == FileKind::Image {
        out.dimensions = image_size(path).filter(|(w, h)| *w > 0 && *h > 0);
    }
    if want.media
        && matches!(kind, FileKind::Audio | FileKind::Video)
        && let Ok(file) = lofty::read_from_path(path)
    {
        out.duration = Some(file.properties().duration()).filter(|d| !d.is_zero());
        if let Some(tag) = file.primary_tag().or_else(|| file.first_tag()) {
            out.artist = tag.artist().map(|s| s.into_owned()).filter(|s| !s.is_empty());
            out.album = tag.album().map(|s| s.into_owned()).filter(|s| !s.is_empty());
        }
    }
    out
}
