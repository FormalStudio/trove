//! Every command is an action, so a key, a toolbar button and a menu item never disagree. The
//! keys follow the Keys table in `docs/design.md`.

use std::path::{Path, PathBuf};
use trove_i18n::{tr, tr_mark};

use nd::prelude::*;
use trove_fs::{TrashPlace, trash_place};

pub use crate::fileops::Transfer;

pub const COPY_OTHER: &str = tr_mark!("Copy to Other Pane");
pub const MOVE_OTHER: &str = tr_mark!("Move to Other Pane");

actions!(
    trove,
    [
        Open,
        OpenInNewTab,
        Parent,
        GoHome,
        Back,
        Forward,
        IntoFolder,
        Reload,
        ToggleHidden,
        ListView,
        GridView,
        TogglePreview,
        ToggleSplit,
        SwitchPane,
        CopyToOtherPane,
        MoveToOtherPane,
        ToggleTerminal,
        EditPath,
        CancelPathEdit,
        CompletePath,
        FocusSearch,
        ClearSearch,
        NewTab,
        CloseTab,
        NextTab,
        PreviousTab,
        MoveLeft,
        MoveRight,
        Deselect,
        FocusFiles,
        Copy,
        Cut,
        CopyTo,
        OtherApp,
        MoveTo,
        Paste,
        PasteInto,
        Undo,
        Redo,
        Trash,
        DeletePermanently,
        Rename,
        NewFolder,
        NewFile,
        Duplicate,
        MakeLink,
        Compress,
        ExtractHere,
        ExtractAndTrash,
        ExtractTo,
        CopyPath,
        CopyDropboxLink,
        AddBookmark,
        Restore,
        EmptyTrash,
        ToggleFoldersFirst,
        SortAscending,
        SortDescending,
        OpenTerminal,
        Properties,
        BatchRename,
        DiskUsage,
        SendNearby,
    ]
);

/// What a command on files acts on. A key takes it from the active tab as it is pressed; the
/// files' menu carries what it opened on, whatever is active or selected when an item runs.
#[derive(Clone, Debug)]
pub struct Items {
    pub tab: EntityId,
    pub paths: Vec<PathBuf>,
    /// The one to open or rename: the cursor's, else the first.
    pub target: Option<Item>,
    /// The one folder selected, with nothing else, or the folder of the column the menu opened on.
    pub folder: Option<PathBuf>,
    pub in_trash: bool,
    /// Another device can take all of `paths`.
    pub sendable: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Item {
    pub id: trove_fs::EntryId,
    pub path: PathBuf,
    pub is_folder: bool,
}

/// `action` on the items its menu opened on.
#[derive(Debug, Action)]
#[action(namespace = trove, no_json)]
pub struct OnItems {
    /// `None` in the bindings that only give the menu its shortcut texts.
    pub items: Option<Items>,
    pub action: Box<dyn Action>,
}

impl Clone for OnItems {
    fn clone(&self) -> Self {
        Self { items: self.items.clone(), action: self.action.boxed_clone() }
    }
}

/// A menu looks an item's shortcut up by its action, and the items are no part of that.
impl PartialEq for OnItems {
    fn eq(&self, other: &Self) -> bool {
        self.action.partial_eq(&*other.action)
    }
}

/// The context menu's "Open with": the app with this desktop id.
#[derive(Clone, PartialEq, Debug, Action)]
#[action(namespace = trove, no_json)]
pub struct OpenWith(pub String);

/// The context menu's "Convert to": the selected images or videos in this format.
#[derive(Clone, PartialEq, Debug, Action)]
#[action(namespace = trove, no_json)]
pub struct ConvertTo(pub trove_ops::convert::Format);

/// A custom action of the context menu, declared in a file.
#[derive(Clone, PartialEq, Debug, Action)]
#[action(namespace = trove, no_json)]
pub struct RunAction(pub trove_ops::AppInfo);

/// "New from template": copies this file from the templates folder into the folder shown.
#[derive(Clone, PartialEq, Debug, Action)]
#[action(namespace = trove, no_json)]
pub struct NewFromTemplate(pub PathBuf);

/// "Open templates folder": makes it when missing, then goes there.
#[derive(Clone, PartialEq, Debug, Action)]
#[action(namespace = trove, no_json)]
pub struct OpenTemplatesFolder(pub PathBuf);

/// Makes the app with this desktop id the default for the selection's type.
#[derive(Clone, PartialEq, Debug, Action)]
#[action(namespace = trove, no_json)]
pub struct SetDefaultApp(pub String);

/// The context menu's "Sort by".
#[derive(Clone, PartialEq, Debug, Action)]
#[action(namespace = trove, no_json)]
pub struct SortBy(pub trove_fs::SortKey);

/// A sidebar place or volume, from the sidebar's menu.
#[derive(Clone, PartialEq, Debug, Action)]
#[action(namespace = trove, no_json)]
pub struct OpenPlaceInNewTab(pub crate::location::Location);

/// A sidebar folder that is no bookmark yet, from its menu.
#[derive(Clone, PartialEq, Debug, Action)]
#[action(namespace = trove, no_json)]
pub struct BookmarkPlace(pub PathBuf);

#[derive(Clone, PartialEq, Debug, Action)]
#[action(namespace = trove, no_json)]
pub struct RemoveBookmark(pub PathBuf);

#[derive(Clone, PartialEq, Debug, Action)]
#[action(namespace = trove, no_json)]
pub struct Eject(pub PathBuf);

/// The Disk Usage window on a sidebar place or volume. [`DiskUsage`] is the same on the folder
/// selected, else the folder shown.
#[derive(Clone, PartialEq, Debug, Action)]
#[action(namespace = trove, no_json)]
pub struct DiskUsageOf(pub PathBuf);

/// Files were dropped on a folder: dragged from a listing (the whole selection), or in from
/// another app.
#[derive(Clone, PartialEq, Debug, Action)]
#[action(namespace = trove, no_json)]
pub struct DropOnto {
    pub paths: Vec<PathBuf>,
    pub dest: PathBuf,
    pub mode: Transfer,
    /// Where [`ops`](crate::ops) keeps the answer for the app the files come from: it cannot go
    /// between threads, as an action can.
    pub offer: u64,
}

/// Whether `place` takes none of the files a drag carries: they are it or hold it, it is
/// in an archive, or [`trash_refuses`] them.
pub fn refuses(item: &DragItem, place: &Path) -> bool {
    let mut paths = item.ids.iter().map(|id| Path::new(id.as_ref()));
    trove_ops::browse::archive_of(place).is_some()
        || paths.clone().any(|p| place.starts_with(p))
        || trash_refuses(&mut paths, place)
}

/// Whether `place` is in a trash and takes no `files`: a trash takes them on its folder of items
/// alone, where they get a record, and none that are in one already or in an archive.
pub fn trash_refuses<'a>(files: &mut impl Iterator<Item = &'a Path>, place: &Path) -> bool {
    let trash = &crate::env::get().trash;
    match trash_place(place, trash) {
        Some(TrashPlace::Files) => files.any(|f| trash_place(f, trash).is_some() || trove_ops::browse::is_inside(f)),
        Some(TrashPlace::Inside) => true,
        None => false,
    }
}

impl DropOnto {
    /// Puts `files` in `dest` once they are known. `dest` is what they were dropped on, whatever the
    /// window shows by then.
    pub fn send(files: &DropFiles, modifiers: KeyModifiers, dest: PathBuf, window: &mut Window, cx: &mut App) {
        files.if_lost(|window, cx| {
            crate::ops::notify(cx, window.id(), tr!("The other app did not say which files were dropped").to_owned());
        });
        files.then(window, cx, move |item, answer, window, cx| {
            crate::ops::notify_left_out(cx, window.id(), item.left_out);
            let paths = item.ids.iter().map(|id| PathBuf::from(id.as_ref())).collect();
            let mode = Transfer::from_modifiers(modifiers);
            let offer = crate::ops::offer(cx, answer);
            if !cx.dispatch_action(window.id(), &Self { paths, dest, mode, offer }) {
                crate::ops::take_offer(cx, offer);
            }
        });
    }
}

/// A tab's menu: the commands on the tab it opened on, by the tab's id.
#[derive(Clone, PartialEq, Debug, Action)]
#[action(namespace = trove, no_json)]
pub struct DuplicateTab(pub u64);

#[derive(Clone, PartialEq, Debug, Action)]
#[action(namespace = trove, no_json)]
pub struct CloseOtherTabs(pub u64);

#[derive(Clone, PartialEq, Debug, Action)]
#[action(namespace = trove, no_json)]
pub struct CloseTabWithId(pub u64);

/// Alt+1..9: the tab at that position, Explorer's order.
#[derive(Clone, PartialEq, Debug, Action)]
#[action(namespace = trove, no_json)]
pub struct SelectTab(pub usize);

/// A character typed in the listing, for type-select.
#[derive(Clone, PartialEq, Debug, Action)]
#[action(namespace = trove, no_json)]
pub struct TypeSelect(pub char);

/// The active view at this step of its sizes: the status bar's slider.
#[derive(Clone, PartialEq, Debug, Action)]
#[action(namespace = trove, no_json)]
pub struct ZoomTo(pub usize);

/// Go to a folder: the path bar's collapsed segments and its menu.
#[derive(Clone, PartialEq, Debug, Action)]
#[action(namespace = trove, no_json)]
pub struct GoTo(pub PathBuf);

/// A terminal in this folder: the path bar's menu on one of its segments.
#[derive(Clone, PartialEq, Debug, Action)]
#[action(namespace = trove, no_json)]
pub struct OpenTerminalAt(pub PathBuf);

/// Puts this path on the clipboard as text: the path bar's menu.
#[derive(Clone, PartialEq, Debug, Action)]
#[action(namespace = trove, no_json)]
pub struct CopyPathOf(pub PathBuf);

/// A context no element has: its bindings run nothing.
const MENU_TEXT: &str = "MenuText";

/// A menu shows the keys of the commands it wraps in [`OnItems`].
fn menu_texts() -> Vec<KeyBinding> {
    fn text(key: &'static str, action: impl Action) -> KeyBinding {
        KeyBinding::new(key, OnItems { items: None, action: Box::new(action) }, Some(MENU_TEXT))
    }
    let mut texts = vec![
        text("enter", Open),
        text("secondary-enter", OpenInNewTab),
        text("secondary-u", DiskUsage),
        text("secondary-c", Copy),
        text("ctrl-alt-c", CopyToOtherPane),
        text("ctrl-alt-m", MoveToOtherPane),
        text("secondary-x", Cut),
        text("secondary-shift-v", PasteInto),
        text("delete", Trash),
        text("shift-delete", DeletePermanently),
        text("secondary-backspace", Restore),
        text("f2", Rename),
        text("secondary-d", Duplicate),
        text("secondary-shift-s", SendNearby),
        text("secondary-v", Paste),
        text("secondary-shift-n", NewFolder),
    ];
    if crate::theme::adwaita() {
        texts.push(text("alt-enter", Properties));
    }
    texts
}

/// The whole window: everything inside the root view.
pub const WINDOW: &str = "Trove";
pub const TERMINAL: &str = "TroveTerminal";
/// The listing's box: its keys match while the list inside it has focus.
pub const FILES: &str = "Files";
/// The columns view, around its lists: Left and Right move between columns, where every other
/// view leaves them to its list.
pub const COLUMNS: &str = "Columns";
pub const SEARCH: &str = "Search";
pub const PATH_EDIT: &str = "PathEdit";
/// The listing while one of its names is being edited: the listing's own keys (type-select,
/// Backspace, Delete) stand down so the field gets them.
pub const RENAMING: &str = "Renaming";
/// What a dragged row or tile carries.
pub const DRAG_FILES: &str = "trove/files";

/// What type-select answers to: letters of either case, digits and the punctuation names start
/// with. A capital binds as Shift and its letter, and "_" matches the character Shift+"-" types.
const TYPED: &str = "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789.-_";

pub fn bind(cx: &mut App) {
    let w = Some(WINDOW);
    let f = Some(FILES);
    let mut keys = vec![
        KeyBinding::new("alt-left", Back, w),
        KeyBinding::new("alt-right", Forward, w),
        KeyBinding::new("alt-up", Parent, w),
        KeyBinding::new("alt-down", IntoFolder, w),
        KeyBinding::new("f3", ToggleSplit, w),
        KeyBinding::new("f4", ToggleTerminal, w),
        KeyBinding::new("f4", ToggleTerminal, Some(TERMINAL)),
        KeyBinding::new("f6", SwitchPane, w),
        KeyBinding::new("ctrl-alt-c", CopyToOtherPane, f),
        KeyBinding::new("ctrl-alt-m", MoveToOtherPane, f),
        KeyBinding::new("f5", Reload, w),
        KeyBinding::new("secondary-r", Reload, w),
        KeyBinding::new("secondary-h", ToggleHidden, w),
        KeyBinding::new("secondary-1", ListView, w),
        KeyBinding::new("secondary-2", GridView, w),
        KeyBinding::new("secondary-i", TogglePreview, w),
        KeyBinding::new("secondary-l", EditPath, w),
        KeyBinding::new("secondary-f", FocusSearch, w),
        KeyBinding::new("secondary-u", DiskUsage, w),
        KeyBinding::new("secondary-t", NewTab, w),
        KeyBinding::new("secondary-w", CloseTab, w),
        KeyBinding::new("ctrl-tab", NextTab, w),
        KeyBinding::new("ctrl-shift-tab", PreviousTab, w),
        KeyBinding::new("enter", Open, f),
        KeyBinding::new("secondary-enter", OpenInNewTab, f),
        KeyBinding::new("backspace", Parent, f),
        KeyBinding::new("escape", Deselect, f),
        KeyBinding::new("left", MoveLeft, Some(COLUMNS)),
        KeyBinding::new("right", MoveRight, Some(COLUMNS)),
        KeyBinding::new("secondary-c", Copy, f),
        KeyBinding::new("secondary-x", Cut, f),
        KeyBinding::new("secondary-v", Paste, f),
        KeyBinding::new("secondary-shift-v", PasteInto, f),
        KeyBinding::new("secondary-z", Undo, f),
        KeyBinding::new("secondary-shift-z", Redo, f),
        KeyBinding::new("delete", Trash, f),
        KeyBinding::new("shift-delete", DeletePermanently, f),
        KeyBinding::new("secondary-backspace", Restore, f),
        KeyBinding::new("f2", Rename, f),
        KeyBinding::new("secondary-shift-n", NewFolder, w),
        KeyBinding::new("secondary-d", Duplicate, f),
        KeyBinding::new("secondary-shift-s", SendNearby, f),
        KeyBinding::new("escape", ClearSearch, Some(SEARCH)),
        KeyBinding::new("escape", CancelPathEdit, Some(PATH_EDIT)),
        KeyBinding::new("tab", CompletePath, Some(PATH_EDIT)),
    ];
    if crate::theme::adwaita() {
        keys.extend([
            KeyBinding::new("alt-home", GoHome, w),
            KeyBinding::new("alt-enter", Properties, f),
            KeyBinding::new("ctrl-pageup", PreviousTab, w),
            KeyBinding::new("ctrl-pagedown", NextTab, w),
        ]);
    }
    let tabs = ["alt-1", "alt-2", "alt-3", "alt-4", "alt-5", "alt-6", "alt-7", "alt-8", "alt-9"];
    for (n, key) in tabs.into_iter().enumerate() {
        keys.push(KeyBinding::new(key, SelectTab(n), w));
    }
    for (i, c) in TYPED.char_indices() {
        keys.push(KeyBinding::new(&TYPED[i..i + c.len_utf8()], TypeSelect(c), f));
    }
    cx.bind_keys(nd::actions::standard_bindings());
    cx.bind_keys(keys);
    cx.bind_keys(menu_texts());
}
