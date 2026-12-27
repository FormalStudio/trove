//! Which folders belong to a trash, by their paths: the home one, and on a volume `.Trash-$uid` or
//! `.Trash/$uid`, as the freedesktop.org specification lays them out.

use std::path::{Path, PathBuf};

/// Where a path is in a trash.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrashPlace {
    /// The folder of the trashed items.
    Files,
    /// The rest of it: a trashed item, what is in one, and the trash's own folders.
    Inside,
}

/// Where `path` is in a trash, if it is in one. `home_files` is the home trash's folder of items.
pub fn trash_place(path: &Path, home_files: &Path) -> Option<TrashPlace> {
    let files = files_of_trash(path, home_files)?;
    Some(if path == files { TrashPlace::Files } else { TrashPlace::Inside })
}

/// The root for browsing deleted items, including folders inside them. A trash's own
/// bookkeeping directories are outside this tree.
pub fn trash_root(path: &Path, home_files: &Path) -> Option<PathBuf> {
    files_of_trash(path, home_files).filter(|files| path.starts_with(files))
}

fn files_of_trash(path: &Path, home_files: &Path) -> Option<PathBuf> {
    // The macOS Trash has its items at the top.
    let home = home_files.parent().filter(|_| home_files.ends_with("Trash/files")).unwrap_or(home_files);
    if path.starts_with(home) {
        Some(home_files.to_path_buf())
    } else {
        // The outermost, as a trashed folder can hold a trash of its own.
        Some(path.ancestors().filter(|p| is_volume_trash(p)).last()?.join("files"))
    }
}

fn is_volume_trash(dir: &Path) -> bool {
    let Some(name) = dir.file_name().and_then(|n| n.to_str()) else { return false };
    let uid = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    match name.strip_prefix(".Trash-") {
        Some(rest) => uid(rest),
        None => uid(name) && dir.parent().and_then(Path::file_name).is_some_and(|n| n == ".Trash"),
    }
}

/// Whether `path` is an item in a trash, rather than something in a trashed folder.
pub fn is_trashed(path: &Path, home_files: &Path) -> bool {
    path.parent().is_some_and(|p| trash_place(p, home_files) == Some(TrashPlace::Files))
}

/// Where the trash records what the item `path` was, if `path` is one.
pub fn trash_info_file(path: &Path, home_files: &Path) -> Option<PathBuf> {
    let trash = path.parent().filter(|_| is_trashed(path, home_files))?.parent()?;
    let mut name = path.file_name()?.to_owned();
    name.push(".trashinfo");
    Some(trash.join("info").join(name))
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOME: &str = "/h/.local/share/Trash/files";

    fn place(path: &str) -> Option<TrashPlace> {
        trash_place(Path::new(path), Path::new(HOME))
    }

    #[test]
    fn tells_the_items_folder_from_the_rest_of_a_trash() {
        for trash in ["/h/.local/share/Trash", "/run/media/u/USB/.Trash-1000", "/mnt/.Trash/1000"] {
            assert_eq!(place(&format!("{trash}/files")), Some(TrashPlace::Files), "{trash}");
            for inside in ["", "/info", "/files/Old", "/files/Old/files", "/files/.Trash-1000/files"] {
                assert_eq!(place(&format!("{trash}{inside}")), Some(TrashPlace::Inside), "{trash}{inside}");
            }
        }
        for outside in ["/h/Documents/files", "/h/1000/files", "/h/.Trash-old/files", "/h/.Trash-/files", "/mnt/.Trash"]
        {
            assert_eq!(place(outside), None, "{outside}");
        }
    }

    #[test]
    fn browsing_starts_at_the_outer_items_folder_and_excludes_its_siblings() {
        let home = Path::new(HOME);
        for trash in ["/h/.local/share/Trash", "/run/media/u/USB/.Trash-1000", "/mnt/.Trash/1000"] {
            let trash = Path::new(trash);
            let files = trash.join("files");
            assert_eq!(trash_root(&trash.join("info"), home), None);
            assert_eq!(trash_root(&files.join("Old/.Trash-1000/files"), home), Some(files));
        }
    }

    #[test]
    fn a_trash_with_its_items_at_the_top() {
        let home = Path::new("/Users/u/.Trash");
        assert_eq!(trash_place(home, home), Some(TrashPlace::Files));
        assert_eq!(trash_place(&home.join("Old"), home), Some(TrashPlace::Inside));
        assert_eq!(trash_root(&home.join("Old"), home).as_deref(), Some(home));
        assert_eq!(trash_place(Path::new("/Users/u/Documents"), home), None);
    }

    #[test]
    fn only_items_have_an_info_file() {
        let info = |p: &str| trash_info_file(Path::new(p), Path::new(HOME));
        assert_eq!(
            info("/mnt/.Trash/1000/files/a.txt").as_deref(),
            Some(Path::new("/mnt/.Trash/1000/info/a.txt.trashinfo"))
        );
        assert_eq!(info("/mnt/.Trash/1000/files/Old/a.txt"), None);
        assert_eq!(info("/h/a.txt"), None);
    }
}
