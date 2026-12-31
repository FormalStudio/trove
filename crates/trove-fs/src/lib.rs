//! The file system as Trove sees it: entries, kinds, sorting, streaming directory listings,
//! watching, volumes and places. No UI types.
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]

pub mod du;
pub mod entry;
pub mod listing;
pub mod os;
pub mod places;
pub mod trash;
pub mod volumes;

pub use du::{
    DevTag, DuEvent, Found as DuFound, Node as DuNode, NodeKind as DuKind, Progress as DuProgress, dev_finds,
    scan as du_scan, walk_blocking as du_walk,
};
pub use entry::{
    Entry, EntryId, EntryKind, FileKind, IdMap, IdSet, Meta, SortKey, SortOrder, compare_entries, natural_cmp,
    natural_key, sort_entries,
};
pub use listing::{Change, ListError, ListEvent, ListOptions, Listing, Sink, list, list_with};
pub use places::{
    Place, PlaceIcon, add_bookmark, bookmarks, file_uri, parse_templates_dir, recent, remove_bookmark, state_home,
    templates_dir, trash_dir, trash_files_dir, uri_path, user_dirs,
};
pub use trash::{TrashPlace, is_trashed, trash_info_file, trash_place, trash_root};
pub use volumes::{Usage, Volume, VolumeKind, is_network_path, unmount, usage, volumes, watch_volumes};
