#![allow(clippy::expect_used, clippy::unwrap_used)]

//! Tier 1: file operations through the window, on `TestBackend`, each test on its own copy of
//! the demo fixture in a temp dir under the target folder. A fake platform keeps the context
//! menus it was asked to show and answers alerts with the button that goes ahead.

use std::cell::RefCell;
use std::fs;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

use nd::components::services::{AlertCallback, Chrome, ChromeServices, OpenCallback, SaveCallback};
use nd::components::{
    Alert, AlertResponse, ButtonRole, ContextMenu, ContextMenuRequested, Menu, MenuItem, OpenDialog, SaveDialog,
    SourceMenuRequested, TabMenuRequested, TextCancelled, TextEditingEnded,
};
use nd::core::{NodeId, Point, WindowId};
use nd::prelude::*;
use nd::test::{Size, TestApp, by_test_id};
use trove::actions::*;
use trove::{Location, Root, Tab};
use trove_ops::{Resolution, ResolutionChoice};

#[derive(Default)]
struct Platform {
    menus: RefCell<Vec<Vec<String>>>,
    /// The last menu shown and where in its node.
    last: RefCell<Option<(f32, f32, ContextMenu)>>,
    alerts: RefCell<Vec<String>>,
    destination: RefCell<Option<PathBuf>>,
    pickers: RefCell<Vec<OpenDialog>>,
}

fn labels(items: &[MenuItem]) -> Vec<String> {
    items
        .iter()
        .map(|item| match item {
            MenuItem::Action { label, enabled, .. } if *enabled => label.to_string(),
            MenuItem::Action { label, .. } => format!("({label})"),
            MenuItem::Submenu(m) => format!("{} >", m.title),
            MenuItem::Separator => "-".to_owned(),
            MenuItem::Heading(label) => format!("# {label}"),
            MenuItem::Role(_) | MenuItem::Buttons { .. } => "?".to_owned(),
        })
        .collect()
}

impl ChromeServices for Platform {
    fn set_menus(&self, _: &mut App, _: Vec<Menu>) {}
    fn show_context_menu(&self, _: &mut App, _: WindowId, _: NodeId, x: f32, y: f32, menu: ContextMenu) {
        self.menus.borrow_mut().push(labels(&menu.items));
        *self.last.borrow_mut() = Some((x, y, menu));
    }
    fn alert(&self, cx: &mut App, _: WindowId, alert: Alert, done: AlertCallback) {
        self.alerts.borrow_mut().push(alert.title.to_string());
        let destructive = alert.buttons.iter().position(|b| b.role == ButtonRole::Destructive);
        if destructive.is_some() {
            let default = alert.default_index().map(|i| alert.buttons[i].role);
            assert_eq!(default, Some(ButtonRole::Cancel), "Return cancels {:?}", alert.title);
        }
        done(AlertResponse::Button(destructive.unwrap_or(0)), cx);
    }
    fn open_dialog(&self, cx: &mut App, _: WindowId, dialog: OpenDialog, done: OpenCallback) {
        self.pickers.borrow_mut().push(dialog);
        done(self.destination.take().map(|dir| vec![dir]), cx);
    }
    fn save_dialog(&self, cx: &mut App, _: WindowId, _: SaveDialog, done: SaveCallback) {
        done(None, cx);
    }
}

struct Harness {
    cx: TestApp,
    window: WindowHandle<Root>,
    platform: Rc<Platform>,
    home: PathBuf,
    _dir: tempfile::TempDir,
}

impl Harness {
    /// A window on a fresh fixture, showing `work`, a folder of its own holding `files`.
    fn new(files: &[&str]) -> Self {
        let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
        let home = trove::demo_root_in(dir.path());
        let work = home.join("work");
        fs::create_dir_all(&work).unwrap();
        for f in files {
            if let Some(d) = f.strip_suffix('/') {
                fs::create_dir_all(work.join(d)).unwrap();
            } else {
                fs::write(work.join(f), f.as_bytes()).unwrap();
            }
        }
        let platform = Rc::new(Platform::default());
        let mut cx = TestApp::new();
        cx.set_global(Chrome(platform.clone()));
        let window = cx.open_window(Size { width: 1200., height: 800. }, |window, cx| {
            trove::init(cx);
            cx.new(|cx| Root::new(trove::Start::Path(work), window, cx))
        });
        let mut h = Self { cx, window, platform, home, _dir: dir };
        h.settle();
        h
    }

    fn work(&self) -> PathBuf {
        self.home.join("work")
    }

    fn root(&self) -> Entity<Root> {
        self.window.root().clone()
    }

    fn settle(&mut self) {
        for _ in 0..3 {
            self.cx.run_until_idle();
            self.root().update(&mut self.cx, |r, cx| r.drain(Duration::from_secs(5), cx));
        }
        self.cx.run_until_idle();
    }

    /// Settles until `done` holds: a removal reaches a listing through its watch, which no
    /// job result waits for.
    fn eventually(&mut self, what: &str, done: impl Fn(&Self) -> bool) {
        for _ in 0..60 {
            if done(self) {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
            self.settle();
        }
        panic!("{what}: still {:?}", self.names());
    }

    fn act(&mut self, action: impl Action) {
        let id = self.window.id();
        self.cx.dispatch_action(id, &action);
        self.settle();
    }

    fn tab(&self) -> Entity<Tab> {
        self.root().read(&self.cx).active_tab().clone()
    }

    fn names(&self) -> Vec<String> {
        self.tab().read(&self.cx).visible_names()
    }

    fn selected(&self) -> Vec<String> {
        self.tab().read(&self.cx).selected_names()
    }

    fn select(&mut self, names: &[&str]) {
        self.tab().update(&mut self.cx, |t, cx| t.select_names(names, cx));
        self.cx.run_until_idle();
        assert_eq!(self.selected(), names, "selecting {names:?} in {:?}", self.names());
    }

    fn go(&mut self, path: &Path) {
        self.act(GoTo(path.to_path_buf()));
    }

    fn on_disk(&self) -> Vec<String> {
        let mut names: Vec<String> =
            fs::read_dir(self.work()).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        names.sort();
        names
    }

    fn node(&mut self, test_id: &str) -> NodeId {
        let id = self.window.id();
        by_test_id(&mut self.cx, id, test_id)
            .unwrap_or_else(|| panic!("no `{test_id}` in\n{}", self.cx.semantic_tree().snapshot()))
            .id
    }

    /// Return in the rename field, or focus leaving it: both end the edit with its text.
    fn rename_to(&mut self, text: &str) {
        let field = self.node(trove::RENAME_FIELD);
        self.cx.emit(field, TextEditingEnded { text: text.to_owned().into() });
        self.settle();
    }

    fn cancel_rename(&mut self) {
        let field = self.node(trove::RENAME_FIELD);
        self.cx.emit(field, TextCancelled);
        self.settle();
    }

    fn renaming(&self) -> Option<trove::Rename> {
        self.tab().read(&self.cx).renaming().cloned()
    }

    /// Right-clicks the tab with id `tab` and returns its menu.
    fn menu_on_tab(&mut self, tab: u64) -> Vec<String> {
        let node = self.node("tabs");
        self.cx.emit(node, TabMenuRequested { node, id: format!("tab-{tab}").into(), x: 4., y: 4. });
        self.settle();
        self.platform.menus.borrow_mut().pop().expect("a tab menu")
    }

    /// Right-clicks the sidebar row `id` and returns its menu.
    fn menu_on_place(&mut self, id: &str) -> Vec<String> {
        let node = self.node("places");
        self.cx.emit(node, SourceMenuRequested { node, id: id.to_owned().into(), x: 4., y: 4. });
        self.settle();
        self.platform.menus.borrow_mut().pop().expect("a sidebar menu")
    }

    /// Right-clicks the node with `test_id` and returns the menu the platform was asked for.
    fn menu_on(&mut self, test_id: &str) -> Vec<String> {
        let id = self.window.id();
        let node = by_test_id(&mut self.cx, id, test_id)
            .unwrap_or_else(|| panic!("no `{test_id}` in\n{}", self.cx.semantic_tree().snapshot()))
            .id;
        // Below the list's header, whose right click is the columns'.
        self.cx.emit(node, ContextMenuRequested { node, x: 4., y: 200. });
        self.settle();
        self.platform.menus.borrow_mut().pop().expect("a context menu")
    }
}

impl Harness {
    /// Two tabs on `work`: the first active with `a.txt` selected, the second with `b.txt`.
    fn two_tabs() -> Self {
        let mut h = Self::new(&["a.txt", "b.txt"]);
        h.select(&["a.txt"]);
        h.act(NewTab);
        h.select(&["b.txt"]);
        h.act(PreviousTab);
        assert_eq!(h.selected(), ["a.txt"]);
        h
    }

    /// Right-clicks `file` and stops where its menu waits for the apps it lists.
    fn ask_for_menu(&mut self, file: &str) -> NodeId {
        let node = self.node(&trove::row_id(file));
        self.cx.emit(node, ContextMenuRequested { node, x: 4., y: 4. });
        self.cx.run_until_idle();
        assert!(self.menus().is_empty(), "the menu waits");
        node
    }

    fn menus(&self) -> Vec<Vec<String>> {
        self.platform.menus.borrow_mut().drain(..).collect()
    }

    /// The action behind `label` in the last menu shown.
    fn menu_action(&self, label: &str) -> Box<dyn Action> {
        let last = self.platform.last.borrow();
        let items = &last.as_ref().expect("a menu").2.items;
        let found = items.iter().find_map(|item| match item {
            MenuItem::Action { label: l, action, .. } if &**l == label => Some(action.boxed_clone()),
            _ => None,
        });
        found.unwrap_or_else(|| panic!("no {label:?} in {:?}", labels(items)))
    }
}

#[test]
fn a_menu_still_waiting_when_its_tab_or_row_goes_does_not_open() {
    let mut h = Harness::two_tabs();
    let window = h.window.id();
    h.ask_for_menu("a.txt");
    h.settle();
    assert_eq!(h.menus().len(), 1, "left alone, it opens");

    h.ask_for_menu("a.txt");
    h.cx.dispatch_action(window, &NextTab);
    h.settle();
    assert_eq!(h.selected(), ["b.txt"], "the other tab is active");
    assert_eq!(h.menus(), Vec::<Vec<String>>::new(), "over the other tab");

    h.act(PreviousTab);
    h.ask_for_menu("a.txt");
    h.cx.dispatch_action(window, &GridView);
    h.settle();
    assert_eq!(h.selected(), ["a.txt"], "the tile is still selected");
    assert_eq!(h.menus(), Vec::<Vec<String>>::new(), "the row it was asked on is gone");
}

#[test]
fn a_newer_menu_wins_over_one_still_waiting() {
    let mut h = Harness::new(&["a.txt", "b.txt"]);
    h.select(&["a.txt"]);
    h.ask_for_menu("a.txt");
    let sidebar = h.menu_on_place("recent");
    assert_eq!(sidebar, ["Open in new tab"]);
    assert_eq!(h.menus(), Vec::<Vec<String>>::new(), "the file's menu came after the sidebar's");

    h.ask_for_menu("a.txt");
    let node = h.node(&trove::row_id("a.txt"));
    h.cx.emit(node, ContextMenuRequested { node, x: 9., y: 9. });
    h.settle();
    assert_eq!(h.menus().len(), 1, "two right clicks on a file open one menu");
    assert_eq!(h.platform.last.borrow().as_ref().map(|m| (m.0, m.1)), Some((9., 9.)), "the second one's");
}

#[test]
fn a_menu_that_waited_opens_where_the_click_was() {
    use nd::backend::Backend;
    use nd::core::{Point, Rect};
    let mut h = Harness::new(&["a.txt"]);
    let node = h.node(&trove::row_id("a.txt"));
    let put = |h: &mut Harness, y: f32| {
        let mut probe = h.cx.backend().probe(node);
        probe.bounds = Some(Rect { origin: Point { x: 100., y }, size: Size { width: 200., height: 24. } });
        h.cx.backend_mut().set_probe(node, probe);
    };
    put(&mut h, 300.);
    h.ask_for_menu("a.txt");
    put(&mut h, 250.);
    h.settle();
    assert_eq!(h.platform.last.borrow().as_ref().map(|m| (m.0, m.1)), Some((4., 54.)), "50 below the moved row's 4");
}

#[test]
fn a_menu_acts_on_what_it_opened_on() {
    let mut h = Harness::two_tabs();
    let window = h.window.id();
    h.ask_for_menu("a.txt");
    h.settle();
    let run = |h: &mut Harness, label: &str| {
        let action = h.menu_action(label);
        h.cx.dispatch_action(window, &*action);
        h.settle();
    };
    h.act(NextTab);
    run(&mut h, "Rename\u{2026}");
    assert!(h.renaming().is_none(), "no name is edited in a tab that is not shown");
    run(&mut h, "Duplicate");
    assert_eq!(h.on_disk(), ["a copy.txt", "a.txt", "b.txt"]);
    h.select(&["b.txt"]);
    run(&mut h, "Move to Trash");
    assert_eq!(h.on_disk(), ["a copy.txt", "b.txt"], "the other tab's selection stays");

    let mut h = Harness::new(&["a.txt", "b.txt"]);
    let window = h.window.id();
    h.ask_for_menu("a.txt");
    h.settle();
    h.select(&["b.txt"]);
    let rename = h.menu_action("Rename\u{2026}");
    h.cx.dispatch_action(window, &*rename);
    h.settle();
    assert_eq!(h.renaming().map(|r| r.original), Some("a.txt".to_owned()));
}

#[test]
fn the_files_menu_shows_the_keys_that_do_the_same() {
    let h = Harness::new(&["a.txt"]);
    let keys = h.cx.key_bindings();
    let texts: Vec<_> = keys.iter().filter_map(|b| Some((b, b.action().as_any().downcast_ref::<OnItems>()?))).collect();
    assert!(texts.len() >= 11, "{} texts", texts.len());
    for (text, on) in texts {
        let same = keys.iter().any(|b| b.action().partial_eq(&*on.action) && b.keystrokes() == text.keystrokes());
        assert!(same, "no key of {} is {:?}", on.action.name(), text.keystrokes());
    }
}

#[test]
fn copy_and_paste_beside_the_original_makes_a_copy_and_selects_it() {
    let mut h = Harness::new(&["a.txt", "b.txt"]);
    h.select(&["a.txt"]);
    h.act(Copy);
    h.act(Paste);
    assert_eq!(h.on_disk(), ["a copy.txt", "a.txt", "b.txt"]);
    assert_eq!(h.selected(), ["a copy.txt"], "the copy is selected once it lands");
}

#[test]
fn cut_dims_until_pasted_and_then_moves() {
    let mut h = Harness::new(&["a.txt", "dest/"]);
    h.select(&["a.txt"]);
    h.act(Cut);
    assert_eq!(h.tab().read(&h.cx).cut_names(), ["a.txt"]);
    let dest = h.work().join("dest");
    h.go(&dest);
    h.act(Paste);
    assert_eq!(h.names(), ["a.txt"]);
    assert!(!h.work().join("a.txt").exists());
    assert!(h.tab().read(&h.cx).cut_names().is_empty(), "a pasted cut is spent");
}

#[test]
fn rename_inline_commits_cancels_and_reports_errors() {
    let mut h = Harness::new(&["notes.txt", "taken.txt"]);
    h.select(&["notes.txt"]);
    h.act(Rename);
    let r = h.renaming().expect("renaming");
    assert_eq!(r.text.as_ref(), "notes.txt");

    h.cancel_rename();
    assert!(h.renaming().is_none());
    assert_eq!(h.on_disk(), ["notes.txt", "taken.txt"]);

    h.act(Rename);
    h.rename_to("notes.txt");
    assert!(h.renaming().is_none(), "an unchanged name ends the rename");
    assert_eq!(h.on_disk(), ["notes.txt", "taken.txt"]);

    h.act(Rename);
    h.rename_to("a/b");
    assert!(h.renaming().and_then(|r| r.error).is_some(), "a slash keeps the field with a reason");
    h.rename_to("taken.txt");
    assert!(h.renaming().and_then(|r| r.error).is_some(), "a taken name keeps the field with a reason");
    assert_eq!(h.on_disk(), ["notes.txt", "taken.txt"]);

    h.rename_to("ideas.txt");
    assert!(h.renaming().is_none());
    assert_eq!(h.on_disk(), ["ideas.txt", "taken.txt"]);
    assert_eq!(h.selected(), ["ideas.txt"]);

    h.act(Undo);
    assert_eq!(h.on_disk(), ["notes.txt", "taken.txt"]);
    h.act(Redo);
    assert_eq!(h.on_disk(), ["ideas.txt", "taken.txt"]);
}

#[test]
fn new_folder_lands_selected_and_in_rename() {
    let mut h = Harness::new(&["a.txt"]);
    h.act(NewFolder);
    assert!(h.work().join("untitled folder").is_dir());
    assert_eq!(h.selected(), ["untitled folder"]);
    let r = h.renaming().expect("the new folder is in rename");
    assert_eq!(r.text.as_ref(), "untitled folder");
    h.rename_to("Plans");
    assert!(h.work().join("Plans").is_dir());
}

#[test]
fn trash_and_undo_and_the_trash_view() {
    let mut h = Harness::new(&["old.txt", "keep.txt"]);
    h.select(&["old.txt"]);
    h.act(Trash);
    assert_eq!(h.on_disk(), ["keep.txt"]);
    h.act(Undo);
    assert_eq!(h.on_disk(), ["keep.txt", "old.txt"]);
    h.eventually("the item put back is listed", |h| h.names() == ["keep.txt", "old.txt"]);

    h.select(&["old.txt"]);
    h.act(Trash);
    let trash = h.home.join(".local/share/Trash/files");
    h.go(&trash);
    assert!(h.tab().read(&h.cx).is_trash());
    assert_eq!(h.names(), ["old.txt"]);
    let info = h.tab().read(&h.cx).trash_info("old.txt").cloned().expect("its .trashinfo");
    assert_eq!(info.origin.as_deref(), Some(h.work().as_path()));
    assert!(info.deleted.is_some());

    h.select(&["old.txt"]);
    h.act(Restore);
    h.eventually("the restored item leaves the Trash", |h| h.names().is_empty());
    assert!(h.work().join("old.txt").exists());
}

#[test]
fn returning_to_the_trash_column_restores_or_deletes_only_the_selected_item() {
    let mut h = Harness::new(&["Old/", "Old/inside.txt", "gone.txt"]);
    h.select(&["Old", "gone.txt"]);
    h.act(Trash);
    let trash = h.home.join(".local/share/Trash");
    h.go(&trash.join("files"));
    h.act(trove::keys::ColumnsView);
    h.select(&["Old"]);
    h.act(MoveRight);
    h.select(&["inside.txt"]);
    h.act(Restore);
    assert!(trash.join("files/Old/inside.txt").is_file());
    h.act(MoveLeft);
    assert_eq!(h.selected(), ["Old"]);
    h.act(Restore);
    h.eventually("the folder was restored", |h| h.work().join("Old/inside.txt").is_file());
    assert!(trash.join("info/gone.txt.trashinfo").exists());

    h.select(&["gone.txt"]);
    h.act(Trash);
    assert_eq!(h.platform.alerts.borrow().as_slice(), ["Delete \u{201c}gone.txt\u{201d} permanently?"]);
    h.eventually("the deleted item and its record are gone", |_| {
        !trash.join("files/gone.txt").exists() && !trash.join("info/gone.txt.trashinfo").exists()
    });
    assert!(h.work().join("Old/inside.txt").is_file());
}

#[test]
fn delete_permanently_asks_first() {
    let mut h = Harness::new(&["gone.txt", "keep.txt"]);
    h.select(&["gone.txt"]);
    h.act(DeletePermanently);
    assert_eq!(h.platform.alerts.borrow().as_slice(), ["Delete \u{201c}gone.txt\u{201d} permanently?"]);
    assert_eq!(h.on_disk(), ["keep.txt"]);
}

#[test]
fn a_conflict_waits_for_an_answer() {
    let mut h = Harness::new(&["a.txt", "other/", "other/a.txt"]);
    h.select(&["a.txt"]);
    h.act(Copy);
    let other = h.work().join("other");
    h.go(&other);
    h.act(Paste);
    let jobs = trove::ops::jobs(&h.cx);
    let ask = jobs.read(&h.cx).asking().cloned().expect("a conflict to answer");
    assert_eq!(ask.existing, other.join("a.txt"));
    jobs.update(&mut h.cx, |j, cx| {
        j.answer(ResolutionChoice { resolution: Resolution::KeepBoth, apply_to_all: false }, cx)
    });
    h.settle();
    assert_eq!(h.names(), ["a 2.txt", "a.txt"]);
    assert!(jobs.read(&h.cx).asking().is_none());
}

#[test]
fn a_drop_on_a_tab_goes_to_the_tab_it_names_wherever_that_is_by_now() {
    let mut h = Harness::new(&["a.txt", "one/", "two/"]);
    h.go(&h.work().join("one"));
    h.act(OpenPlaceInNewTab(Location::Dir(h.work().join("two"))));
    let ids = h.root().read(&h.cx).tab_ids();
    let strip = h.node("tabs");
    let drop = |tab: u64, index: usize, file: PathBuf| Dropped {
        item: DragItem::new(DRAG_FILES, file.display().to_string()),
        position: Point::default(),
        local: Point::default(),
        source_window: h.window.id(),
        slot: Some(DropSlot { parent: None, index, on: Some(format!("tab-{tab}").into()) }),
        destination: None,
        action: None,
        modifiers: KeyModifiers::default(),
    };
    let (moved, gone) = (drop(ids[1], 0, h.work().join("a.txt")), drop(99, 0, h.work().join("two/a.txt")));
    h.cx.emit(strip, moved);
    h.cx.run_until_idle();
    trove::ops::run_deferred(&mut h.cx);
    h.eventually("lands in the second tab's folder", |h| h.work().join("two/a.txt").exists());
    h.cx.emit(strip, gone);
    h.cx.run_until_idle();
    trove::ops::run_deferred(&mut h.cx);
    h.settle();
    assert!(h.work().join("two/a.txt").exists(), "a tab that is gone takes nothing");
}

#[test]
fn each_tab_has_its_own_menu() {
    let mut h = Harness::new(&["a.txt", "b/"]);
    let root = h.root();
    let first = root.read(&h.cx).tab_ids()[0];
    h.act(DuplicateTab(first));
    assert_eq!(root.read(&h.cx).tabs().len(), 2);
    assert_eq!(h.tab().read(&h.cx).location(), &Location::Dir(h.work()));
    let second = root.read(&h.cx).tab_ids()[1];
    assert_eq!(h.menu_on_tab(first), ["Duplicate tab", "-", "Close tab", "Close other tabs"]);
    assert_eq!(root.read(&h.cx).active_index(), 1, "the menu leaves the tab it opened on unselected");

    h.act(CloseOtherTabs(first));
    assert_eq!(root.read(&h.cx).tab_ids(), [first], "the tab the menu opened on stays, not the active one");
    h.act(DuplicateTab(first));
    h.act(CloseTabWithId(first));
    assert_eq!(root.read(&h.cx).tab_ids().len(), 1);
    assert_ne!(root.read(&h.cx).tab_ids()[0], second);
}

#[test]
fn each_sidebar_row_has_its_own_menu_and_a_middle_click_opens_a_tab() {
    let mut h = Harness::new(&["a.txt", "b/"]);
    let documents = h.home.join("Documents");
    let id = format!("place:{}", documents.display());
    assert_eq!(h.menu_on_place(&id), ["Open in new tab", "Disk usage", "-", "Add to bookmarks"]);
    assert_eq!(h.menu_on_place("trash"), ["Open in new tab", "-", "Empty Trash"]);
    assert_eq!(h.menu_on_place("recent"), ["Open in new tab"]);
    assert_eq!(h.tab().read(&h.cx).location(), &Location::Dir(h.work()), "a right click opens no place");

    h.act(BookmarkPlace(documents.clone()));
    let bookmark = h.menu_on_place(&id);
    assert_eq!(bookmark, ["Open in new tab", "Disk usage", "-", "Remove from bookmarks"], "{bookmark:?}");

    let places = h.node("places");
    h.cx.emit(places, nd::components::SourceMiddleClicked { id: id.into() });
    h.settle();
    let root = h.root();
    let tabs = root.read(&h.cx).tabs();
    assert_eq!(tabs.len(), 2);
    assert_eq!(tabs[1].read(&h.cx).location(), &Location::Dir(documents));
    assert_eq!(root.read(&h.cx).active_index(), 0, "the new tab opens behind the active one");
}

#[test]
fn the_empty_space_menu_offers_new_items_and_view_options() {
    let mut h = Harness::new(&["a.txt"]);
    let menu = h.menu_on("files");
    let want = [
        "New folder",
        "New file",
        "New from template >",
        "Paste",
        "-",
        "Open in terminal",
        "Disk usage",
        "-",
        "Show hidden files",
        "Sort by >",
        "View >",
        "Filter\u{2026}",
        "Group by >",
        "Columns >",
        "Use as Default",
        "-",
        "Properties\u{2026}",
    ];
    assert_eq!(menu, want, "{menu:?}");
}

#[test]
fn the_trash_menu_ends_on_empty_trash() {
    let mut h = Harness::new(&["old.txt"]);
    h.select(&["old.txt"]);
    h.act(Trash);
    let trash = h.home.join(".local/share/Trash/files");
    h.go(&trash);
    let menu = h.menu_on("files");
    assert_eq!(
        menu,
        [
            "Show hidden files",
            "Sort by >",
            "View >",
            "Filter\u{2026}",
            "Group by >",
            "-",
            "Properties\u{2026}",
            "-",
            "Empty Trash"
        ],
        "{menu:?}"
    );
    h.act(EmptyTrash);
    assert_eq!(h.platform.alerts.borrow().as_slice(), ["Empty the Trash?"]);
    assert_eq!(fs::read_dir(&trash).unwrap().count(), 0, "once chosen, it empties");
}

#[test]
fn a_path_bar_segment_has_its_own_menu() {
    let mut h = Harness::new(&["a.txt"]);
    let menu = h.menu_on("crumb-current");
    assert_eq!(menu, ["Open in new tab", "Open in terminal", "Copy path", "-", "Folders beside it >"], "{menu:?}");
    // The harness lays the bar out at its minimum width, which folds every ancestor away.
    let bar = h.root().read(&h.cx).pathbar().clone();
    bar.update(&mut h.cx, |b, cx| b.set_width(900., cx));
    h.settle();
    let menu = h.menu_on("crumb-drop-0");
    assert_eq!(menu[..3], ["Open in new tab", "Open in terminal", "Copy path"], "{menu:?}");
}

/// The app files are dropped from can delete the ones it hears were moved. It hears that once they
/// are all in their new folder, and never of files that stayed.
#[test]
fn a_drop_answers_the_app_it_came_from_once_the_files_have_moved() {
    let mut h = Harness::new(&["taken.txt"]);
    let window = h.window.id();
    h.cx.backend_mut().set_window_frame(window, nd::core::Rect::new(0., 0., 1200., 800.));
    let other = h.home.join("other");
    fs::create_dir_all(&other).unwrap();
    let copy = KeyModifiers { control: true, ..KeyModifiers::default() };
    let drop = |h: &mut Harness, paths: &[PathBuf], modifiers: KeyModifiers| {
        let at = by_test_id(&mut h.cx, window, "files-table").and_then(|n| n.bounds).unwrap();
        let at = nd::core::Point { x: at.origin.x + at.size.width / 2., y: at.origin.y + at.size.height / 2. };
        let ids = paths.iter().map(|p| p.to_str().unwrap().to_owned());
        h.cx.begin_external_drag(window, DragItem::many(DragItem::FILES, ids));
        h.cx.set_drag_modifiers(modifiers);
        let itself = paths.contains(&h.work());
        assert_eq!(h.cx.drag_released(window, at), !itself);
        h.cx.run_until_idle();
        trove::ops::run_deferred(&mut h.cx);
        h.settle();
        h.cx.backend_mut().take_settled()
    };
    let file = |name: &str| {
        let path = other.join(name);
        fs::write(&path, name).unwrap();
        path
    };
    let (one, two, taken) = (file("one.txt"), file("two.txt"), file("taken.txt"));
    let work = h.work();

    assert_eq!(drop(&mut h, std::slice::from_ref(&one), KeyModifiers::default()), [true]);
    assert!(work.join("one.txt").exists() && !one.exists());
    assert_eq!(drop(&mut h, std::slice::from_ref(&two), copy), [true]);
    assert!(work.join("two.txt").exists() && two.exists());

    assert_eq!(drop(&mut h, &[work.join("one.txt")], KeyModifiers::default()), [false], "it is there already");
    assert_eq!(
        drop(&mut h, &[other.clone(), work.join("one.txt")], KeyModifiers::default()),
        [false],
        "one is not new"
    );
    assert_eq!(drop(&mut h, std::slice::from_ref(&work), KeyModifiers::default()), [false], "onto itself");
    assert_eq!(drop(&mut h, &[work.join("gone")], KeyModifiers::default()), [false], "a failure");

    fs::create_dir_all(&other).unwrap();
    fs::write(&taken, "newer").unwrap();
    assert!(drop(&mut h, std::slice::from_ref(&taken), KeyModifiers::default()).is_empty(), "it asks first");
    let choice = ResolutionChoice { resolution: Resolution::Skip, apply_to_all: false };
    trove::ops::jobs(&h.cx).update(&mut h.cx, |j, cx| j.answer(choice, cx));
    h.settle();
    assert_eq!(h.cx.backend_mut().take_settled(), [false], "skipped");
    assert!(taken.exists());
}

/// A folder does not go into itself or a folder in it, nor does what was dragged beside it, however
/// the drop came about: its files can be named after what they were let go on was picked.
#[test]
fn a_folder_dropped_into_itself_stays_with_all_beside_it() {
    let mut h = Harness::new(&["Outer/", "Outer/Inner/", "loose.txt"]);
    let work = h.work();
    for (dest, mode) in [("Outer", Transfer::Auto), ("Outer/Inner", Transfer::Auto), ("Outer/Inner", Transfer::Copy)] {
        let paths = vec![work.join("Outer"), work.join("loose.txt")];
        h.act(DropOnto { paths, dest: work.join(dest), mode, offer: 0 });
        trove::ops::run_deferred(&mut h.cx);
        h.settle();
        assert_eq!(h.on_disk(), ["Outer", "loose.txt"], "{dest}");
        assert_eq!(fs::read_dir(work.join("Outer/Inner")).unwrap().count(), 0);
        assert_eq!(fs::read_dir(work.join("Outer")).unwrap().count(), 1);
        assert!(trove::ops::jobs(&h.cx).read(&h.cx).notices().is_empty(), "no job was tried");
    }
}

/// Dragged out of the Trash, a file leaves nothing of itself there, and Undo puts all of it back.
#[test]
fn a_file_dragged_out_of_the_trash_is_restored_where_it_lands() {
    let mut h = Harness::new(&["a.txt", "Folder/"]);
    let work = h.work();
    h.select(&["a.txt"]);
    h.act(Trash);
    let trash = h.home.join(".local/share/Trash");
    let info = trash.join("info/a.txt.trashinfo");
    assert!(info.exists());
    let paths = vec![trash.join("files/a.txt")];
    h.act(DropOnto { paths, dest: work.join("Folder"), mode: Transfer::Auto, offer: 0 });
    trove::ops::run_deferred(&mut h.cx);
    h.settle();
    assert!(work.join("Folder/a.txt").exists() && !info.exists());
    h.act(Undo);
    assert!(trash.join("files/a.txt").exists() && info.exists());
}

/// A drop whose files were named after it was let go is judged again once they are known.
#[test]
fn a_trash_takes_drops_on_its_items_folder_alone() {
    let mut h = Harness::new(&["a.txt", "b.txt", ".Trash-1000/files/Old/", ".Trash-1000/info/"]);
    let work = h.work();
    let home_trash = h.home.join(".local/share/Trash");
    let usb = work.join(".Trash-1000");
    let drop = |h: &mut Harness, path: PathBuf, dest: PathBuf| {
        h.act(DropOnto { paths: vec![path], dest, mode: Transfer::Auto, offer: 0 });
        trove::ops::run_deferred(&mut h.cx);
        h.settle();
    };
    for inside in ["files/Old", "info", ""] {
        drop(&mut h, work.join("a.txt"), usb.join(inside));
        assert!(work.join("a.txt").exists(), "{inside:?} takes nothing");
    }
    drop(&mut h, work.join("a.txt"), usb.join("files"));
    assert!(!work.join("a.txt").exists() && home_trash.join("info/a.txt.trashinfo").exists());

    drop(&mut h, usb.join("files/Old"), home_trash.join("files"));
    drop(&mut h, home_trash.join("files/a.txt"), usb.join("files"));
    assert!(usb.join("files/Old").exists() && home_trash.join("files/a.txt").exists(), "trashed already");
    assert!(trove::ops::jobs(&h.cx).read(&h.cx).notices().is_empty());
}

/// The Trash has no copies: with the copy key held a drop on it trashes all the same, and the app
/// the files come from hears that they were taken.
#[test]
fn a_drop_on_the_trash_trashes_whatever_keys_are_held() {
    let mut h = Harness::new(&["copy.txt", "move.txt", "plain.txt"]);
    let window = h.window.id();
    h.cx.backend_mut().set_window_frame(window, nd::core::Rect::new(0., 0., 1200., 800.));
    let trash = h.home.join(".local/share/Trash");
    h.go(&trash.join("files"));
    let held = |control, shift| KeyModifiers { control, shift, ..KeyModifiers::default() };
    for (name, modifiers) in
        [("copy.txt", held(true, false)), ("move.txt", held(false, true)), ("plain.txt", held(false, false))]
    {
        let path = h.work().join(name);
        let at = by_test_id(&mut h.cx, window, "files-body").and_then(|n| n.bounds).unwrap();
        let at = nd::core::Point { x: at.origin.x + at.size.width / 2., y: at.origin.y + at.size.height / 2. };
        h.cx.begin_external_drag(window, DragItem::many(DragItem::FILES, [path.to_str().unwrap().to_owned()]));
        h.cx.set_drag_modifiers(modifiers);
        assert!(h.cx.drag_released(window, at), "{name}");
        h.settle();
        assert_eq!(h.cx.backend_mut().take_settled(), [true], "{name}");
        assert!(!path.exists() && trash.join("files").join(name).exists(), "{name}");
        assert!(trash.join(format!("info/{name}.trashinfo")).exists(), "{name}");
    }
}

/// Another app deletes several files at once: those go from the list, and no others.
#[test]
fn files_deleted_together_leave_the_others_listed() {
    let mut h = Harness::new(&["a.txt", "b.txt", "c.txt", "d.txt", "e.txt"]);
    for name in ["a.txt", "b.txt", "d.txt"] {
        fs::remove_file(h.work().join(name)).unwrap();
    }
    h.eventually("the deleted files go", |h| h.names().len() == 2);
    assert_eq!(h.names(), ["c.txt", "e.txt"]);
}

#[test]
fn the_extract_submenu_uses_its_archive_and_the_folder_that_was_picked() {
    let mut h = Harness::new(&["note.txt", "out/"]);
    h.select(&["note.txt"]);
    h.act(Compress);
    h.eventually("the zip is listed", |h| h.names().contains(&"note.txt.zip".to_owned()));
    h.menu_on(&trove::row_id("note.txt.zip"));
    let commands = {
        let last = h.platform.last.borrow();
        let extract = last
            .as_ref()
            .unwrap()
            .2
            .items
            .iter()
            .find_map(|item| match item {
                MenuItem::Submenu(menu) if &*menu.title == "Extract" => Some(menu),
                _ => None,
            })
            .expect("Extract submenu");
        assert_eq!(labels(&extract.items), ["Extract here", "Extract and trash archive", "Extract to…"]);
        extract
            .items
            .iter()
            .map(|item| match item {
                MenuItem::Action { action, .. } => action.boxed_clone(),
                _ => panic!("expected an action"),
            })
            .collect::<Vec<_>>()
    };
    h.select(&["note.txt"]);
    let run = |h: &mut Harness, index: usize| {
        h.cx.dispatch_action(h.window.id(), &*commands[index]);
        h.settle();
    };
    // Cancel first.
    run(&mut h, 2);
    assert_eq!(h.on_disk(), ["note.txt", "note.txt.zip", "out"]);
    let picker = h.platform.pickers.borrow_mut().pop().unwrap();
    assert!(picker.directories && !picker.files && !picker.multiple);
    assert_eq!(picker.directory, Some(h.work()));
    *h.platform.destination.borrow_mut() = Some(h.work().join("out"));
    run(&mut h, 2);
    assert_eq!(fs::read_to_string(h.work().join("out/note.txt")).unwrap(), "note.txt");
    run(&mut h, 0);
    assert_eq!(h.on_disk(), ["note 2.txt", "note.txt", "note.txt.zip", "out"]);
    run(&mut h, 1);
    assert_eq!(h.on_disk(), ["note 2.txt", "note 3.txt", "note.txt", "out"]);
    h.act(Undo);
    assert_eq!(h.on_disk(), ["note 2.txt", "note.txt", "note.txt.zip", "out"]);
}

#[test]
fn split_commands_copy_move_and_undo_through_the_job_queue() {
    let mut h = Harness::new(&["copy.txt", "move.txt", "target/"]);
    let dest = h.work().join("target");
    let source = h.tab();
    h.act(ToggleSplit);
    h.act(SwitchPane);
    h.go(&dest);
    h.act(SwitchPane);
    h.select(&["copy.txt"]);
    h.act(CopyToOtherPane);
    assert_eq!(fs::read(dest.join("copy.txt")).unwrap(), b"copy.txt");
    assert!(h.work().join("copy.txt").exists());
    assert_eq!(h.tab(), source);
    h.select(&["move.txt"]);
    h.act(MoveToOtherPane);
    assert!(dest.join("move.txt").exists());
    assert!(!h.work().join("move.txt").exists());
    h.act(Undo);
    assert!(!dest.join("move.txt").exists());
    assert!(h.work().join("move.txt").exists());
    h.act(ToggleSplit);
    assert!(!h.cx.dispatch_action(h.window.id(), &MoveToOtherPane));
}

#[test]
fn a_drop_in_the_other_pane_uses_that_folder_and_the_held_modifier() {
    let mut h = Harness::new(&["a.txt", "dest/"]);
    h.act(ToggleSplit);
    h.act(SwitchPane);
    h.go(&h.work().join("dest"));
    h.act(SwitchPane);
    let target = h.node("second-files-body");
    let drop = Dropped {
        item: DragItem::new(DRAG_FILES, h.work().join("a.txt").display().to_string()),
        position: Point::default(),
        local: Point::default(),
        source_window: h.window.id(),
        slot: None,
        destination: None,
        action: None,
        modifiers: KeyModifiers { control: true, ..KeyModifiers::default() },
    };
    h.cx.emit(target, drop);
    h.settle();
    assert!(h.work().join("a.txt").exists());
    assert!(h.work().join("dest/a.txt").exists());
}

#[test]
fn copy_to_and_move_to_go_to_the_folder_that_was_picked() {
    let mut h = Harness::new(&["note.txt", "out/"]);
    let out = h.work().join("out");
    h.select(&["note.txt"]);
    h.act(CopyTo);
    assert_eq!(fs::read_dir(&out).unwrap().count(), 0, "a cancelled picker does nothing");
    *h.platform.destination.borrow_mut() = Some(out.clone());
    h.act(CopyTo);
    assert_eq!(fs::read_to_string(out.join("note.txt")).unwrap(), "note.txt");
    assert_eq!(h.on_disk(), ["note.txt", "out"]);
    fs::remove_file(out.join("note.txt")).unwrap();
    *h.platform.destination.borrow_mut() = Some(out.clone());
    h.menu_on(&trove::row_id("note.txt"));
    let action = h.menu_action("Move to\u{2026}");
    h.cx.dispatch_action(h.window.id(), &*action);
    h.settle();
    assert_eq!(h.on_disk(), ["out"]);
    assert!(out.join("note.txt").exists());
    let asked: Vec<_> = h.platform.pickers.borrow().iter().map(|p| p.title.clone().unwrap().to_string()).collect();
    assert_eq!(asked, ["Copy to", "Copy to", "Move to"]);
}

struct Pasteboard(&'static str, &'static [u8]);

impl trove_ops::clipboard::Backend for Pasteboard {
    fn offer(&self, _: &str, _: &[u8]) -> bool {
        false
    }
    fn types(&self) -> Option<Vec<String>> {
        Some(vec![self.0.to_owned()])
    }
    fn read(&self, _: &str) -> Option<Vec<u8>> {
        Some(self.1.to_vec())
    }
}

#[test]
fn pasting_text_or_an_image_makes_a_file_and_undo_removes_it() {
    let mut h = Harness::new(&["a.txt"]);
    trove_ops::clipboard::use_backend(Box::new(Pasteboard("text/plain", b"hello")));
    h.act(Paste);
    assert_eq!(fs::read(h.work().join("Pasted text.txt")).unwrap(), b"hello");
    assert_eq!(h.selected(), ["Pasted text.txt"]);
    assert!(h.renaming().is_some(), "a pasted file is named like a new one");
    h.cancel_rename();
    h.act(Paste);
    assert_eq!(h.on_disk(), ["Pasted text 2.txt", "Pasted text.txt", "a.txt"]);
    h.cancel_rename();
    h.act(Undo);
    assert_eq!(h.on_disk(), ["Pasted text.txt", "a.txt"]);
    trove_ops::clipboard::use_backend(Box::new(Pasteboard("image/png", b"png")));
    h.act(Paste);
    assert_eq!(fs::read(h.work().join("Pasted image.png")).unwrap(), b"png");
}

#[test]
fn a_job_behind_another_waits_in_the_status_bar_and_can_be_removed() {
    let mut h = Harness::new(&["a.txt", "b.txt", "into/"]);
    let into = h.work().join("into");
    fs::write(into.join("a.txt"), "taken").unwrap();
    let origin = trove::ops::Origin { window: h.window.id(), tab: None };
    let jobs = h.root().update(&mut h.cx, |_, cx| trove::ops::jobs(cx));
    let copy = |h: &mut Harness, name: &str| {
        let op = trove_ops::Op::Copy { sources: vec![h.work().join(name)], dest_dir: into.clone() };
        let job = h.root().update(&mut h.cx, |_, cx| trove::ops::submit(cx, origin.clone(), op));
        h.settle();
        job
    };
    copy(&mut h, "a.txt");
    let ask = jobs.read(&h.cx).asking().cloned().expect("the first copy waits for an answer");
    let second = copy(&mut h, "b.txt");
    let row = jobs.read(&h.cx).rows().iter().find(|r| r.id == second).cloned().expect("a row for the waiting copy");
    assert!(row.waiting);
    let remove = h.node(&format!("job-cancel-{}", second.0));
    h.cx.emit(remove, ClickEvent);
    assert!(jobs.read(&h.cx).rows().iter().all(|r| r.id != second));
    h.root().update(&mut h.cx, |_, cx| trove::ops::cancel(cx, ask.job));
    h.settle();
    assert!(!into.join("b.txt").exists(), "the removed copy never ran");
    assert!(jobs.read(&h.cx).rows().is_empty() && jobs.read(&h.cx).is_idle());
}

#[test]
fn a_job_that_started_unannounced_keeps_its_row_when_it_is_cancelled() {
    let mut h = Harness::new(&["a.txt", "b.txt", "c.txt", "into/"]);
    let into = h.work().join("into");
    for taken in ["a.txt", "c.txt"] {
        fs::write(into.join(taken), "taken").unwrap();
    }
    let origin = trove::ops::Origin { window: h.window.id(), tab: None };
    let jobs = h.root().update(&mut h.cx, |_, cx| trove::ops::jobs(cx));
    let copy = |h: &mut Harness, names: &[&str]| {
        let sources = names.iter().map(|n| h.work().join(n)).collect();
        let op = trove_ops::Op::Copy { sources, dest_dir: into.clone() };
        h.root().update(&mut h.cx, |_, cx| trove::ops::submit(cx, origin.clone(), op))
    };
    let first = copy(&mut h, &["a.txt"]);
    h.settle();
    let second = copy(&mut h, &["b.txt", "c.txt"]);
    h.settle();
    h.root().update(&mut h.cx, |_, cx| trove::ops::cancel(cx, first));
    // The second one now runs, and nothing has applied its events yet.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !into.join("b.txt").exists() {
        assert!(std::time::Instant::now() < deadline, "the second copy never started");
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    h.root().update(&mut h.cx, |_, cx| trove::ops::cancel(cx, second));
    assert!(jobs.read(&h.cx).rows().iter().any(|r| r.id == second), "it is running, so it shows");
    h.settle();
    assert!(jobs.read(&h.cx).rows().is_empty() && jobs.read(&h.cx).is_idle());
}

#[cfg(unix)]
#[test]
fn a_custom_action_shows_on_the_files_it_covers_and_runs_on_them() {
    let mut h = Harness::new(&["notes.txt", "photo.png"]);
    let actions = h.home.join(".local/share/trove/actions");
    fs::create_dir_all(&actions).unwrap();
    let entry = "[Desktop Entry]\nType=Action\nName=Keep a copy\nExec=cp %f %f.kept\nMimeType=text/plain;\n";
    fs::write(actions.join("keep.desktop"), entry).unwrap();
    let menu_on = |h: &mut Harness, file: &str| {
        let node = h.node(&trove::row_id(file));
        h.cx.emit(node, ContextMenuRequested { node, x: 4., y: 4. });
        h.settle();
        h.platform.menus.borrow_mut().pop().expect("a file menu")
    };
    assert!(menu_on(&mut h, "notes.txt").iter().any(|l| l == "Keep a copy"));
    let (_, _, menu) = h.platform.last.borrow_mut().take().unwrap();
    let action = menu.items.iter().find_map(|item| match item {
        MenuItem::Action { label, action, .. } if label.as_ref() == "Keep a copy" => Some(action.boxed_clone()),
        _ => None,
    });
    assert!(!menu_on(&mut h, "photo.png").iter().any(|l| l == "Keep a copy"));
    let id = h.window.id();
    h.cx.dispatch_action(id, &*action.unwrap());
    h.settle();
    let kept = h.work().join("notes.txt.kept");
    h.eventually("the action ran", |_| kept.exists());
}

#[test]
fn images_convert_beside_themselves_and_undo_takes_the_copies_away() {
    let mut h = Harness::new(&["notes.txt"]);
    let png = h.work().join("photo.png");
    image::RgbaImage::from_pixel(3, 2, image::Rgba([10, 20, 30, 0])).save(&png).unwrap();
    h.eventually("the new file is listed", |h| h.names().iter().any(|n| n == "photo.png"));
    h.select(&["photo.png"]);
    let node = h.node(&trove::row_id("photo.png"));
    h.cx.emit(node, ContextMenuRequested { node, x: 4., y: 4. });
    h.settle();
    let menu = h.platform.menus.borrow_mut().pop().expect("a file menu");
    assert!(menu.iter().any(|l| l == "Convert to >"), "{menu:?}");
    let (_, _, menu) = h.platform.last.borrow_mut().take().unwrap();
    let jpeg = menu.items.iter().find_map(|item| match item {
        MenuItem::Submenu(sub) => sub.items.iter().find_map(|item| match item {
            MenuItem::Action { label, action, .. } if label.as_ref() == "JPEG" => Some(action.boxed_clone()),
            _ => None,
        }),
        _ => None,
    });
    let id = h.window.id();
    h.cx.dispatch_action(id, &*jpeg.expect("a JPEG item under Convert to"));
    h.settle();
    let jpg = h.work().join("photo.jpg");
    h.eventually("the copy is written", |_| jpg.exists());
    let pixel = image::open(&jpg).unwrap().to_rgb8().get_pixel(0, 0).0;
    assert!(pixel.iter().all(|&c| c > 250), "a see-through pixel turns white, not {pixel:?}");
    assert!(png.exists());
    h.act(Undo);
    h.eventually("undo trashes the copy", |_| !jpg.exists());
}
