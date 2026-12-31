//! The window's file commands: clipboard, undo, trash and delete, new items, rename, compress,
//! Open with, bookmarks, the Trash, and drops. A command on files acts on its [`Items`] and
//! submits to the app's `Ops`; what a job makes comes back selected (`ops::Jobs`).

use std::path::{Path, PathBuf};
use trove_i18n::tr;

use nd::prelude::*;
use trove_fs::SortKey;
use trove_ops::{Op, browse};

use crate::actions::*;
use crate::location::Location;
use crate::ops::{self, Origin, describe};
use crate::root::Root;
use crate::tab::Tab;

pub const NEW_FOLDER: &str = "untitled folder";
pub const NEW_FILE: &str = "untitled file";

pub fn register(root: Scaffold, cx: &mut Context<Root>, split: bool) -> Scaffold {
    let root = if split {
        let root = on_selection::<CopyToOtherPane>(root, cx);
        on_selection::<MoveToOtherPane>(root, cx)
    } else {
        root
    };
    let root = on_selection::<Open>(root, cx);
    let root = on_selection::<OpenInNewTab>(root, cx);
    let root = on_selection::<OpenTerminal>(root, cx);
    let root = on_selection::<OpenWith>(root, cx);
    let root = on_selection::<SetDefaultApp>(root, cx);
    let root = on_selection::<Copy>(root, cx);
    let root = on_selection::<Cut>(root, cx);
    let root = on_selection::<PasteInto>(root, cx);
    let root = on_selection::<Trash>(root, cx);
    let root = on_selection::<DeletePermanently>(root, cx);
    let root = on_selection::<Restore>(root, cx);
    let root = on_selection::<Rename>(root, cx);
    let root = on_selection::<BatchRename>(root, cx);
    let root = on_selection::<Duplicate>(root, cx);
    let root = on_selection::<MakeLink>(root, cx);
    let root = on_selection::<Compress>(root, cx);
    let root = on_selection::<ExtractHere>(root, cx);
    let root = on_selection::<ExtractAndTrash>(root, cx);
    let root = on_selection::<ExtractTo>(root, cx);
    let root = on_selection::<CopyPath>(root, cx);
    let root = on_selection::<CopyDropboxLink>(root, cx);
    let root = on_selection::<SendNearby>(root, cx);
    let root = on_selection::<CopyTo>(root, cx);
    let root = on_selection::<OtherApp>(root, cx);
    let root = on_selection::<MoveTo>(root, cx);
    let root = on_selection::<AddBookmark>(root, cx);
    let root = on_selection::<DiskUsage>(root, cx);
    let root = on_selection::<Properties>(root, cx);
    let root = in_folder_shown::<Paste>(root, cx);
    let root = in_folder_shown::<NewFolder>(root, cx);
    let root = in_folder_shown::<NewFile>(root, cx);
    let root = in_folder_shown::<NewFromTemplate>(root, cx);
    root.on_action(cx.listener(|r, OnItems { items, action }: &OnItems, window, cx| {
        if let Some(on) = items {
            run(r, &**action, on, window, cx);
        }
    }))
    .on_action(cx.listener(|r, _: &Undo, _, cx| {
        let o = origin(r, cx);
        ops::undo(cx, o);
    }))
    .on_action(cx.listener(|r, _: &Redo, _, cx| {
        let o = origin(r, cx);
        ops::redo(cx, o);
    }))
    .on_action(cx.listener(|r, OpenTemplatesFolder(dir): &OpenTemplatesFolder, _, cx| {
        let (window, dir) = (r.window_id(), dir.clone());
        let made = dir.clone();
        ops::background(
            cx.weak_entity(),
            move || std::fs::create_dir_all(&made).map_err(|e| e.to_string()),
            move |_: &mut Root, made, cx| match made {
                Ok(()) => {
                    cx.dispatch_action(window, &GoTo(dir));
                }
                Err(why) => nd::chrome::alert(
                    cx,
                    window,
                    Alert::new(tr!("Could not open the templates folder")).message(why),
                    |_, _| {},
                ),
            },
        );
    }))
    .on_action(cx.listener(|r, BookmarkPlace(path): &BookmarkPlace, _, cx| {
        let path = path.clone();
        r.sidebar().clone().update(cx, |s, cx| s.add_bookmark(path, None, cx));
    }))
    .on_action(cx.listener(|r, RemoveBookmark(path): &RemoveBookmark, _, cx| {
        let path = path.clone();
        r.sidebar().clone().update(cx, |s, cx| s.remove_bookmark(&path, cx));
    }))
    .on_action(cx.listener(|r, Eject(mount): &Eject, _, cx| {
        let mount = mount.clone();
        r.sidebar().clone().update(cx, |s, cx| s.eject_mount(&mount, cx));
    }))
    .on_action(cx.listener(|r, _: &EmptyTrash, _, cx| empty_trash(r, cx)))
    .on_action(cx.listener(|r, SortBy(key): &SortBy, _, cx| sort_by(r, *key, cx)))
    .on_action(cx.listener(|r, _: &ToggleFoldersFirst, _, cx| {
        r.active_tab().clone().update(cx, |t, cx| {
            let mut sort = t.sort();
            sort.folders_first = !sort.folders_first;
            t.set_sort(sort, cx);
            t.remember(cx);
        });
    }))
    .on_action(cx.listener(|r, _: &SortAscending, _, cx| set_ascending(r, true, cx)))
    .on_action(cx.listener(|r, _: &SortDescending, _, cx| set_ascending(r, false, cx)))
    .on_action(cx.listener(|r, e: &DropOnto, _, cx| drop_onto(r, e, cx)))
    .on_action(cx.listener(|r, OpenTerminalAt(dir): &OpenTerminalAt, _, cx| open_terminal(r, dir.clone(), cx)))
    .on_action(cx.listener(|_, CopyPathOf(path): &CopyPathOf, _, cx| {
        nd::clipboard::write_text(cx, path.display().to_string());
    }))
    .on_action(cx.listener(|_, DiskUsageOf(dir): &DiskUsageOf, _, cx| {
        crate::usage::open(cx, dir.clone());
    }))
}

/// `A` from a key or the menu bar: on what the active tab has selected.
fn on_selection<A: Action>(root: Scaffold, cx: &mut Context<Root>) -> Scaffold {
    root.on_action(cx.listener(|r, action: &A, window, cx| {
        let on = r.active_tab().update(cx, |t, cx| t.items(cx));
        run(r, action, &on, window, cx);
    }))
}

/// `A` from a key, the menu bar or the tab's own menu: puts something in the folder it shows.
fn in_folder_shown<A: Action>(root: Scaffold, cx: &mut Context<Root>) -> Scaffold {
    root.on_action(cx.listener(|r, action: &A, _, cx| {
        if let Some(dir) = here(r, cx) {
            let origin = origin(r, cx);
            put_in(dir, action, origin, cx);
        }
    }))
}

fn puts_in(action: &dyn std::any::Any) -> bool {
    action.is::<Paste>() || action.is::<NewFolder>() || action.is::<NewFile>() || action.is::<NewFromTemplate>()
}

/// Runs one of the actions [`puts_in`] names on `dir`. A new item gets the next free name
/// ("untitled folder 2") and is already being renamed once it lands.
fn put_in(dir: PathBuf, action: &dyn std::any::Any, origin: Origin, cx: &mut Context<Root>) {
    if action.is::<Paste>() {
        paste(dir, origin, cx);
    } else if action.is::<NewFolder>() {
        ops::submit(cx, origin, Op::NewFolder { parent: dir, name: NEW_FOLDER.into() });
    } else if action.is::<NewFile>() {
        ops::submit(cx, origin, Op::NewFile { parent: dir, name: NEW_FILE.into() });
    } else if let Some(NewFromTemplate(template)) = action.downcast_ref()
        && !template.as_os_str().is_empty()
    {
        ops::submit(cx, origin, Op::NewFromTemplate { template: template.clone(), parent: dir });
    }
}

/// Runs a command on files on `on`, in the tab it names.
fn run(r: &mut Root, action: &dyn Action, on: &Items, window: &mut Window, cx: &mut Context<Root>) {
    let Some(tab) = r.tab_of(on.tab) else { return };
    let origin = Origin { window: r.window_id(), tab: Some(tab.downgrade()) };
    let Items { paths, folder, in_trash, .. } = on;
    let paths = paths.clone();
    let some = !paths.is_empty();
    let action = action.as_any();
    let shown = || tab.read(cx).location().dir().map(Path::to_path_buf);
    let fixed = if some {
        paths.iter().any(|p| browse::is_inside(p))
    } else {
        let archive =
            |dir: PathBuf| browse::is_inside(&dir) || !action.is::<Properties>() && browse::archive_of(&dir).is_some();
        folder.clone().or_else(shown).is_some_and(archive)
    };
    if fixed && !crate::archives::takes(action) {
        return;
    }
    if action.is::<Open>() {
        r.open_items(&tab, on, window, cx);
    } else if action.is::<OpenInNewTab>() {
        if let Some(item) = on.target.as_ref().filter(|i| i.is_folder) {
            r.new_tab(Location::Dir(item.path.clone()), false, window, cx);
        }
    } else if action.is::<OpenTerminal>() {
        if let Some(dir) = folder.clone().or_else(|| folder_of(&tab, cx)) {
            open_terminal(r, dir, cx);
        }
    } else if action.is::<DiskUsage>() {
        if let Some(dir) = folder.clone().or_else(|| folder_of(&tab, cx)) {
            crate::usage::open(cx, dir);
        }
    } else if action.is::<Properties>() {
        let shown = || tab.read(cx).location().dir().map(Path::to_path_buf);
        let paths = if some { paths } else { folder.clone().or_else(shown).into_iter().collect() };
        if !paths.is_empty() {
            crate::properties::open(cx, r.window_id(), paths);
        }
    } else if action.is::<SendNearby>() {
        if on.sendable {
            crate::send::open(cx, origin, paths);
        }
    } else if puts_in(action) {
        if let Some(dir) = folder.clone() {
            tab.update(cx, |t, cx| t.enter_column(&dir, window, cx));
            put_in(dir, action, origin, cx);
        }
    } else if action.is::<PasteInto>() {
        if let Some(dest) = folder.clone() {
            paste(dest, origin, cx);
        }
    } else if action.is::<AddBookmark>() {
        if let Some(path) = folder.clone() {
            r.sidebar().clone().update(cx, |s, cx| s.add_bookmark(path, None, cx));
        }
    } else if action.is::<Rename>() {
        // The name is edited in the listing shown.
        if r.active_tab() == &tab
            && let Some(item) = &on.target
        {
            tab.update(cx, |t, cx| t.start_rename(item, window, cx));
        }
    } else if some && !in_trash && (action.is::<CopyToOtherPane>() || action.is::<MoveToOtherPane>()) {
        let Some(other) = r.other_pane().filter(|_| &tab == r.active_tab()) else { return };
        let Some(dest) = folder_of(other, cx) else { return };
        let mode = if action.is::<CopyToOtherPane>() { Transfer::Copy } else { Transfer::Move };
        if paths.iter().any(|p| dest.starts_with(p))
            || mode == Transfer::Move && paths.iter().all(|p| p.parent() == Some(&dest))
        {
            return;
        }
        let origin = Origin { window: r.window_id(), tab: Some(other.downgrade()) };
        let root = cx.weak_entity();
        transfer(cx, root, origin, paths, dest, mode, None);
    } else if some {
        run_on_paths(r, action, paths, *in_trash, origin, cx);
    }
}

/// The commands that need something to act on. `paths` is never empty.
fn run_on_paths(
    r: &mut Root,
    action: &dyn std::any::Any,
    paths: Vec<PathBuf>,
    in_trash: bool,
    origin: Origin,
    cx: &mut Context<Root>,
) {
    if action.is::<Copy>() {
        ops::copy_to_clipboard(cx, paths, false);
    } else if action.is::<CopyPath>() {
        let text: Vec<String> = paths.iter().map(|p| p.display().to_string()).collect();
        nd::clipboard::write_text(cx, text.join("\n"));
    } else if action.is::<CopyDropboxLink>() {
        if let [path] = paths.as_slice()
            && crate::dropbox::linkable(cx, path)
        {
            crate::dropbox::copy_link(cx, path.clone(), r.window_id());
        }
    } else if action.is::<DeletePermanently>() || in_trash && action.is::<Trash>() {
        delete(paths, origin, cx);
    } else if action.is::<ExtractHere>() || action.is::<ExtractAndTrash>() || action.is::<ExtractTo>() {
        if !in_trash && let [archive] = paths.as_slice() {
            extract(action, archive, origin, cx);
        }
    } else if action.is::<OtherApp>() {
        r.pause_previews(cx);
        crate::app_chooser::open(cx, r.window_id(), paths);
    } else if let Some(RunAction(custom)) = action.downcast_ref() {
        if !in_trash {
            run_custom(cx, r.window_id(), custom.clone(), paths);
        }
    } else if let Some(OpenWith(id)) = action.downcast_ref() {
        open_with(r, id, paths, cx);
    } else if let Some(SetDefaultApp(id)) = action.downcast_ref() {
        set_default(id, &paths[0], cx);
    } else if in_trash {
        if action.is::<Restore>() {
            ops::submit(cx, origin, Op::Restore { trashed: paths });
        }
    } else if action.is::<Cut>() {
        ops::copy_to_clipboard(cx, paths, true);
    } else if action.is::<Trash>() {
        trash(paths, origin, cx);
    } else if let Some(&ConvertTo(to)) = action.downcast_ref() {
        ops::submit(cx, origin, Op::Convert { paths, to });
    } else if action.is::<CopyTo>() || action.is::<MoveTo>() {
        send_to(paths, action.is::<MoveTo>(), origin, cx);
    } else if action.is::<Duplicate>() {
        ops::submit(cx, origin, Op::Duplicate { paths });
    } else if action.is::<MakeLink>() {
        ops::submit(cx, origin, Op::MakeLink { paths });
    } else if action.is::<BatchRename>() {
        crate::batch_rename::open(cx, origin, paths);
    } else if action.is::<Compress>() {
        // "name.zip" for one item, "Archive.zip" for more, beside them.
        if let Some(dest) = paths[0].parent().map(Path::to_path_buf) {
            ops::submit(cx, origin, Op::Compress { paths, dest });
        }
    }
}

/// Asks for a folder, then copies or moves there.
fn send_to(paths: Vec<PathBuf>, cut: bool, origin: Origin, cx: &mut App) {
    let Some(parent) = paths[0].parent() else { return };
    let (title, prompt) = if cut { (tr!("Move to"), tr!("Move")) } else { (tr!("Copy to"), tr!("Copy")) };
    let parent = crate::archives::on_disk(parent);
    let dialog = OpenDialog::directory().title(title).prompt(prompt).starting_in(parent);
    nd::chrome::open_dialog(cx, origin.window, dialog, move |chosen, cx| {
        if let Some([dest]) = chosen.as_deref() {
            put(paths, cut, dest.clone(), origin, cx);
        }
    });
}

/// A picker may remain open while the selection changes. Keep the menu's archive.
fn extract(action: &dyn std::any::Any, path: &Path, origin: Origin, cx: &mut App) {
    let Some(parent) = path.parent() else { return };
    let archive = path.to_path_buf();
    if action.is::<ExtractTo>() {
        let dialog = OpenDialog::directory().title(tr!("Extract to")).prompt(tr!("Extract")).starting_in(parent);
        nd::chrome::open_dialog(cx, origin.window, dialog, move |chosen, cx| {
            if let Some([dest_dir]) = chosen.as_deref() {
                ops::submit(cx, origin, Op::Extract { archive, dest_dir: dest_dir.clone() });
            }
        });
    } else if action.is::<ExtractAndTrash>() {
        let window = origin.window;
        let submit = move |cx: &mut App| {
            ops::submit(cx, origin, Op::ExtractAndTrash { archive });
        };
        if crate::settings::get(cx).confirm_trash {
            let title = tr!("Move {items} to the Trash after extracting it?", items = describe(&[path.to_path_buf()]));
            ops::confirm(cx, window, title, None, tr!("Extract and Trash"), submit);
        } else {
            submit(cx);
        }
    } else {
        ops::submit(cx, origin, Op::Extract { archive, dest_dir: parent.to_path_buf() });
    }
}

fn origin(r: &Root, _cx: &App) -> Origin {
    Origin { window: r.window_id(), tab: Some(r.active_tab().downgrade()) }
}

/// The folder new items, pastes and archives go to: the tab's own, never Recent, a trash or an
/// archive.
fn here(r: &Root, cx: &App) -> Option<PathBuf> {
    folder_of(r.active_tab(), cx)
}

fn folder_of(tab: &Entity<Tab>, cx: &App) -> Option<PathBuf> {
    let tab = tab.read(cx);
    if tab.is_trash() {
        return None;
    }
    tab.location().dir().filter(|dir| browse::archive_of(dir).is_none()).map(Path::to_path_buf)
}

/// Ctrl+V into the folder shown, Ctrl+Shift+V into the selected folder. A cut moves (and a
/// cut pasted where it already is changes nothing); a copy pasted beside its original makes
/// "name copy".
fn paste(dest: PathBuf, origin: Origin, cx: &mut Context<Root>) {
    ops::read_clipboard(cx, move |found, cx| match found {
        Some((paths, cut)) => put(paths, cut, dest, origin, cx),
        None => paste_content(dest, origin, cx),
    });
}

/// With no files on the clipboard, its text or image becomes a new file.
fn paste_content(dest: PathBuf, origin: Origin, cx: &mut App) {
    ops::read_content(cx, move |found, cx| {
        let Some(content) = found else { return };
        let op = Op::NewFileWith { parent: dest, name: content.name.into(), data: content.data.into() };
        ops::submit(cx, origin, op);
    });
}

/// A move of something already in `dest` does nothing.
fn put(paths: Vec<PathBuf>, cut: bool, dest: PathBuf, origin: Origin, cx: &mut App) {
    if cut {
        let sources: Vec<PathBuf> = paths.into_iter().filter(|p| p.parent() != Some(dest.as_path())).collect();
        if !sources.is_empty() {
            ops::submit(cx, origin, Op::Move { sources, dest_dir: dest });
        }
    } else {
        ops::submit(cx, origin, Op::Copy { sources: paths, dest_dir: dest });
    }
}

/// Delete: to the Trash. Inside a trash it is [`delete`].
fn trash(paths: Vec<PathBuf>, origin: Origin, cx: &mut Context<Root>) {
    if crate::settings::get(cx).confirm_trash {
        let title = tr!("Move {items} to the Trash?", items = describe(&paths));
        ops::confirm(cx, origin.window, title, None, tr!("Move to Trash"), move |cx| {
            ops::submit(cx, origin, Op::Trash { paths });
        });
        return;
    }
    ops::submit(cx, origin, Op::Trash { paths });
}

/// Shift+Delete, or Delete in the Trash: asks first, naming the item or the count.
fn delete(paths: Vec<PathBuf>, origin: Origin, cx: &mut Context<Root>) {
    let title = tr!("Delete {items} permanently?", items = describe(&paths));
    ops::confirm(cx, origin.window, title, Some(tr!("This can\u{2019}t be undone.")), tr!("Delete"), move |cx| {
        ops::submit(cx, origin, Op::Delete { paths });
    });
}

fn empty_trash(r: &mut Root, cx: &mut Context<Root>) {
    let origin = origin(r, cx);
    let message = tr!("Everything in the Trash is deleted permanently.");
    ops::confirm(cx, origin.window, tr!("Empty the Trash?"), Some(message), tr!("Empty Trash"), move |cx| {
        ops::submit(cx, origin, Op::EmptyTrash);
    });
}

fn open_with(r: &mut Root, id: &str, paths: Vec<PathBuf>, cx: &mut Context<Root>) {
    let Some(app) = paths.first().and_then(|p| ops::app_by_id(p, id)) else { return };
    r.pause_previews(cx);
    launch(cx, r.window_id(), app, paths);
}

/// Opens `paths` with `app`, saying over `window` when it would not start.
pub(crate) fn launch(cx: &mut App, window: nd::core::WindowId, app: trove_ops::AppInfo, paths: Vec<PathBuf>) {
    // The work belongs to no view: the window asking may close before it ends.
    let host = ops::clip(cx);
    ops::background(
        host.downgrade(),
        move || trove_ops::open_with(&app, &paths).err().map(|e| (app.name.clone(), e)),
        move |_: &mut ops::Clip, failed, cx| {
            if let Some((name, why)) = failed {
                let alert = Alert::new(tr!("Could not open with {name}", name = name)).message(why);
                nd::chrome::alert(cx, window, alert, |_, _| {});
            }
        },
    );
}

/// Starts a custom action off the main thread, saying over `window` when it would not start.
fn run_custom(cx: &mut App, window: nd::core::WindowId, action: trove_ops::AppInfo, paths: Vec<PathBuf>) {
    let host = ops::clip(cx);
    ops::background(
        host.downgrade(),
        move || trove_ops::run_action(&action, &paths).err().map(|e| (action.name.clone(), e)),
        move |_: &mut ops::Clip, failed, cx| {
            if let Some((name, why)) = failed {
                let alert = Alert::new(tr!("Could not run {name}", name = name)).message(why);
                nd::chrome::alert(cx, window, alert, |_, _| {});
            }
        },
    );
}

fn set_default(id: &str, first: &Path, cx: &mut Context<Root>) {
    let (Some(app), Some(mime)) = (ops::app_by_id(first, id), ops::mime_of(first)) else { return };
    ops::forget_apps(&mime);
    ops::background(cx.weak_entity(), move || trove_ops::set_default(&app, &mime), |_: &mut Root, _, _| {});
}

/// Sort by a key: the same key again flips the order; a new one starts the way people read it
/// (names A to Z, the biggest and the newest first).
fn sort_by(r: &mut Root, key: SortKey, cx: &mut Context<Root>) {
    r.active_tab().clone().update(cx, |t, cx| {
        let mut sort = t.sort();
        if sort.key == key {
            sort.ascending = !sort.ascending;
        } else {
            sort.key = key;
            sort.ascending = matches!(key, SortKey::Name | SortKey::Kind);
        }
        t.set_sort(sort, cx);
        t.remember(cx);
    });
}

fn set_ascending(r: &mut Root, ascending: bool, cx: &mut Context<Root>) {
    r.active_tab().clone().update(cx, |t, cx| {
        let mut sort = t.sort();
        sort.ascending = ascending;
        t.set_sort(sort, cx);
        t.remember(cx);
    });
}

/// The user's terminal in `dir`, saying so when none starts.
fn open_terminal(r: &mut Root, dir: PathBuf, cx: &mut Context<Root>) {
    let window = r.window_id();
    ops::background(
        cx.weak_entity(),
        move || trove_ops::open_terminal(&dir).err(),
        move |_: &mut Root, failed, cx| {
            if let Some(why) = failed {
                nd::chrome::alert(cx, window, Alert::new(tr!("Could not open a terminal")).message(why), |_, _| {});
            }
        },
    );
}

/// How a drop moves its files: by the file system rule, or as the held key asks.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Transfer {
    /// One file system moves, another copies, as Finder and Files do.
    #[default]
    Auto,
    Copy,
    Move,
}

impl Transfer {
    /// Control (or Alt) copies and Shift moves, whatever the file systems.
    pub fn from_modifiers(m: KeyModifiers) -> Self {
        if m.control || m.alt {
            Self::Copy
        } else if m.shift {
            Self::Move
        } else {
            Self::Auto
        }
    }
}

/// Files dropped on a folder. Dropping into a trash trashes them; dropping where they already
/// are does nothing unless the drop asks for a copy, nor does dropping a folder in itself, along
/// with whatever was dragged beside it, as in Files.
fn drop_onto(r: &mut Root, e: &DropOnto, cx: &mut Context<Root>) {
    let dest = e.dest.clone();
    let answer = ops::take_offer(cx, e.offer);
    let sources = e.paths.clone();
    let mut files = sources.iter().map(PathBuf::as_path);
    if browse::archive_of(&dest).is_some()
        || sources.iter().any(|s| dest.starts_with(s))
        || crate::actions::trash_refuses(&mut files, &dest)
    {
        return;
    }
    let o = origin(r, cx);
    if crate::trash::is_trash_files(&dest, &crate::env::get().trash) {
        if !sources.is_empty() {
            let job = ops::submit(cx, o, Op::Trash { paths: sources });
            ops::answer_when_done(cx, job, answer);
        }
        return;
    }
    let all_here = sources.iter().all(|s| s.parent() == Some(dest.as_path()));
    if sources.is_empty() || all_here && e.mode != Transfer::Copy {
        return;
    }
    let root = cx.weak_entity();
    transfer(cx, root, o, sources, dest, e.mode, answer);
}

/// Copies or moves `sources` into `dest`: `Auto` moves when they share its file system. `answer` is
/// for another app that dropped them, and was told of a move: that `Auto` copied, it does not hear.
pub fn transfer(
    cx: &mut App,
    root: WeakEntity<Root>,
    origin: Origin,
    sources: Vec<PathBuf>,
    dest: PathBuf,
    mode: Transfer,
    answer: Option<DropAnswer>,
) {
    let submit = move |cx: &mut App, sources, dest, copy: bool| {
        let answer = answer.filter(|_| !copy || mode == Transfer::Copy);
        let op = if copy { Op::Copy { sources, dest_dir: dest } } else { Op::Move { sources, dest_dir: dest } };
        let job = ops::submit(cx, origin, op);
        ops::answer_when_done(cx, job, answer);
    };
    // An item leaves the Trash wherever it goes, as in Files.
    let trash = &crate::env::get().trash;
    let mode = match mode {
        _ if sources.iter().any(|s| browse::is_inside(s)) => Transfer::Copy,
        Transfer::Auto if sources.iter().all(|s| trove_fs::is_trashed(s, trash)) => Transfer::Move,
        mode => mode,
    };
    if mode != Transfer::Auto {
        submit(cx, sources, dest, mode == Transfer::Copy);
        return;
    }
    let (s, d) = (sources.clone(), dest.clone());
    ops::background(
        root,
        move || {
            let dev = |p: &Path| trove_fs::os::volume_id(p);
            let to = dev(&d);
            to.is_some() && s.iter().all(|p| dev(p) == to)
        },
        move |_: &mut Root, same, cx| submit(cx, sources, dest, !same),
    );
}
