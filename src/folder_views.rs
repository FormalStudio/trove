//! The view, sort, grouping and columns of the folders changed by hand: a bounded JSON store in
//! the state folder, held in memory once read so a lookup never delays a listing.

use std::path::{Path, PathBuf};

use nd::prelude::*;
use nd::settings::Store;
use serde::{Deserialize, Serialize};

use crate::arrange::{ColumnSet, Group};
use crate::session::{SavedSort, SavedView};

/// The folders remembered; past this the one changed longest ago is forgotten.
pub const MAX_FOLDERS: usize = 1000;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FolderView {
    pub view: SavedView,
    pub sort: SavedSort,
    pub ascending: bool,
    #[serde(default)]
    pub group: Group,
    #[serde(default)]
    pub columns: ColumnSet,
    /// The id of a column the listing sorts by that is no sort key of its own.
    #[serde(default)]
    pub column_sort: Option<String>,
}

/// Oldest first.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct FolderViews {
    folders: Vec<(PathBuf, FolderView)>,
}

impl FolderViews {
    pub fn get(&self, dir: &Path) -> Option<&FolderView> {
        self.folders.iter().rev().find(|(d, _)| d == dir).map(|(_, v)| v)
    }

    pub fn put(&mut self, dir: &Path, view: FolderView) {
        self.forget(dir);
        self.folders.push((dir.to_path_buf(), view));
        let over = self.folders.len().saturating_sub(MAX_FOLDERS);
        self.folders.drain(..over);
    }

    pub fn forget(&mut self, dir: &Path) {
        self.folders.retain(|(d, _)| d != dir);
    }

    pub fn len(&self) -> usize {
        self.folders.len()
    }

    pub fn is_empty(&self) -> bool {
        self.folders.is_empty()
    }
}

struct Saved(Store<FolderViews>);

fn store(cx: &mut App) -> &Store<FolderViews> {
    if !cx.has_global::<Saved>() {
        let path = crate::session::state_file("folder-views.json");
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        cx.set_global(Saved(Store::open(path, 1, None)));
    }
    &cx.global::<Saved>().0
}

pub fn get(dir: &Path, cx: &mut App) -> Option<FolderView> {
    store(cx).get().get(dir).cloned()
}

pub fn put(dir: &Path, view: FolderView, cx: &mut App) {
    store(cx).update(|all| all.put(dir, view));
}

pub fn forget(dir: &Path, cx: &mut App) {
    let store = store(cx);
    if store.get().get(dir).is_some() {
        store.update(|all| all.forget(dir));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_oldest_folder_is_forgotten() {
        let view = FolderView {
            view: SavedView::Grid,
            sort: SavedSort::Name,
            ascending: true,
            group: Group::None,
            columns: ColumnSet::default(),
            column_sort: None,
        };
        let mut all = FolderViews::default();
        for i in 0..=MAX_FOLDERS {
            all.put(&PathBuf::from(format!("/f/{i}")), view.clone());
        }
        assert_eq!(all.len(), MAX_FOLDERS);
        assert!(all.get(Path::new("/f/0")).is_none());
        assert!(all.get(Path::new("/f/1")).is_some());
    }
}
