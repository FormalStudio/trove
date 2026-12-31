//! Tier 1: an archive shown as a folder, over one that Compress makes of a folder in a temp dir.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::cell::RefCell;
use std::fs;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

use nd::components::services::{AlertCallback, Chrome, ChromeServices, OpenCallback, SaveCallback};
use nd::components::{Alert, ContextMenu, ContextMenuRequested, Menu, MenuItem, OpenDialog, SaveDialog, TextChanged};
use nd::core::{NodeId, WindowId};
use nd::prelude::*;
use nd::test::{Size, TestApp, by_test_id};
use nd::virtual_list::{ListProps, ViewportChanged};
use trove::actions::*;
use trove::arrange::{Col, ToggleColumn};
use trove::keys::{ColumnsView, QuickLook};
use trove::{Location, Root, Tab};

const WAIT: Duration = Duration::from_secs(5);

/// Keeps the context menus it was asked to show.
#[derive(Default)]
struct Platform {
    menus: RefCell<Vec<Vec<(String, bool)>>>,
}

impl ChromeServices for Platform {
    fn set_menus(&self, _: &mut App, _: Vec<Menu>) {}
    fn show_context_menu(&self, _: &mut App, _: WindowId, _: NodeId, _: f32, _: f32, menu: ContextMenu) {
        let of = |item: &MenuItem| match item {
            MenuItem::Action { label, enabled, .. } => Some((label.to_string(), *enabled)),
            MenuItem::Submenu(m) => Some((m.title.to_string(), true)),
            _ => None,
        };
        self.menus.borrow_mut().push(menu.items.iter().filter_map(of).collect());
    }
    fn alert(&self, _: &mut App, _: WindowId, alert: Alert, _: AlertCallback) {
        panic!("asked {:?}", alert.title);
    }
    fn open_dialog(&self, cx: &mut App, _: WindowId, _: OpenDialog, done: OpenCallback) {
        done(None, cx);
    }
    fn save_dialog(&self, cx: &mut App, _: WindowId, _: SaveDialog, done: SaveCallback) {
        done(None, cx);
    }
}

struct Harness {
    cx: TestApp,
    window: WindowHandle<Root>,
    platform: Rc<Platform>,
    work: PathBuf,
    _dir: tempfile::TempDir,
}

impl Harness {
    /// A window on a folder with `trip`, its archive `trip.zip`, and `out`, which is empty.
    fn new() -> Self {
        let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
        let work = trove::demo_root_in(dir.path()).join("work");
        fs::create_dir_all(work.join("trip/days")).unwrap();
        fs::create_dir(work.join("out")).unwrap();
        for (name, text) in [("b.txt", "words of b"), ("a.txt", "a"), ("days/one.txt", "one")] {
            fs::write(work.join("trip").join(name), text).unwrap();
        }
        let platform = Rc::new(Platform::default());
        let mut cx = TestApp::new();
        cx.set_global(Chrome(platform.clone()));
        let start = work.clone();
        let window = cx.open_window(Size { width: 1200., height: 800. }, |window, cx| {
            trove::init(cx);
            cx.new(|cx| Root::new(trove::Start::Path(start), window, cx))
        });
        let mut h = Self { cx, window, platform, work, _dir: dir };
        h.settle();
        h.select(&["trip"]);
        h.act(Compress);
        h.eventually("the archive is listed", |h| h.names().contains(&"trip.zip".to_owned()));
        h
    }

    /// The same, with the archive's `trip` folder open.
    fn inside() -> Self {
        let mut h = Self::new();
        h.select(&["trip.zip"]);
        h.act(Open);
        h.select(&["trip"]);
        h.act(Open);
        assert_eq!(h.names(), ["days", "a.txt", "b.txt"]);
        h
    }

    fn settle(&mut self) {
        for _ in 0..3 {
            self.cx.run_until_idle();
            self.window.root().clone().update(&mut self.cx, |r, cx| r.drain(WAIT, cx));
        }
        self.cx.run_until_idle();
    }

    fn eventually(&mut self, what: &str, done: impl Fn(&mut Self) -> bool) {
        for _ in 0..100 {
            if done(self) {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
            self.settle();
        }
        panic!("{what}: still {:?} in\n{}", self.names(), self.cx.semantic_tree().snapshot());
    }

    fn act(&mut self, action: impl Action) {
        self.cx.dispatch_action(self.window.id(), &action);
        self.settle();
    }

    fn tab(&self) -> Entity<Tab> {
        self.window.root().read(&self.cx).active_tab().clone()
    }

    fn names(&self) -> Vec<String> {
        self.tab().read(&self.cx).visible_names()
    }

    fn select(&mut self, names: &[&str]) {
        self.tab().update(&mut self.cx, |t, cx| t.select_names(names, cx));
        self.cx.run_until_idle();
        assert_eq!(self.tab().read(&self.cx).selected_names(), names);
    }

    fn shows(&self, dir: &Path) -> bool {
        *self.tab().read(&self.cx).location() == Location::Dir(dir.to_path_buf())
    }

    fn menu_on(&mut self, test_id: &str) -> Vec<(String, bool)> {
        let node = by_test_id(&mut self.cx, self.window.id(), test_id)
            .unwrap_or_else(|| panic!("no `{test_id}` in\n{}", self.cx.semantic_tree().snapshot()))
            .id;
        // Below the list's header, whose right click is the columns'.
        self.cx.emit(node, ContextMenuRequested { node, x: 4., y: 200. });
        self.settle();
        self.platform.menus.borrow_mut().pop().expect("a context menu")
    }

    fn sees(&mut self, text: &str) -> bool {
        self.cx.semantic_tree().snapshot().contains(text)
    }
}

fn enabled(menu: &[(String, bool)], label: &str) -> Option<bool> {
    menu.iter().find(|(l, _)| l == label).map(|(_, on)| *on)
}

#[test]
fn an_archive_opens_as_a_folder_in_the_same_tab() {
    let mut h = Harness::new();
    let zip = h.work.join("trip.zip");
    h.select(&["trip.zip"]);
    h.act(Open);
    assert!(h.shows(&zip));
    assert_eq!(h.names(), ["trip"]);
    h.select(&["trip"]);
    h.act(Open);
    assert_eq!(h.names(), ["days", "a.txt", "b.txt"]);
    h.act(GridView);
    assert_eq!(h.names(), ["days", "a.txt", "b.txt"]);
    h.act(Back);
    assert!(h.shows(&zip));
    h.act(Back);
    assert!(h.shows(&h.work.clone()));
    h.act(Forward);
    assert_eq!(h.names(), ["trip"]);
    h.act(GoTo(zip.join("trip/days")));
    assert_eq!(h.names(), ["one.txt"]);
}

#[test]
fn an_archive_shows_in_columns() {
    let mut h = Harness::new();
    h.act(ColumnsView);
    h.act(GoTo(h.work.join("trip.zip/trip/days")));
    by_test_id(&mut h.cx, h.window.id(), "");
    h.tab().update(&mut h.cx, |t, cx| t.drain_columns(WAIT, cx));
    h.cx.run_until_idle();
    // No window lays the columns out here, and one without a height draws two rows.
    let trip = by_test_id(&mut h.cx, h.window.id(), "column-3").unwrap().id;
    let props = h.cx.backend().props(trip).unwrap();
    props.downcast_ref::<ListProps>().unwrap().handle.0.borrow_mut().set_viewport(900., 2000.);
    h.cx.emit(trip, ViewportChanged::default());
    h.cx.run_until_idle();
    assert!(h.sees("one.txt") && h.sees("b.txt"), "{}", h.cx.semantic_tree().snapshot());
}

#[test]
fn the_search_field_filters_the_folder_shown() {
    let mut h = Harness::inside();
    h.act(FocusSearch);
    let field = by_test_id(&mut h.cx, h.window.id(), "search").unwrap().id;
    h.cx.emit(field, TextChanged { text: "b".into() });
    h.settle();
    assert_eq!(h.names(), ["b.txt"]);
}

#[test]
fn what_would_change_an_archive_is_off() {
    let mut h = Harness::new();
    let menu = h.menu_on(&trove::row_id("trip.zip"));
    assert_eq!(enabled(&menu, "Extract"), Some(true), "{menu:?}");
    h.select(&["out"]);
    h.act(Copy);

    h.act(GoTo(h.work.join("trip.zip/trip")));
    let before = fs::read(h.work.join("trip.zip")).unwrap();
    let menu = h.menu_on(&trove::row_id("a.txt"));
    for on in ["Open", "Copy", "Copy to\u{2026}", "Copy path"] {
        assert_eq!(enabled(&menu, on), Some(true), "{on} in {menu:?}");
    }
    for off in ["Cut", "Move to\u{2026}", "Rename\u{2026}", "Move to Trash"] {
        assert_eq!(enabled(&menu, off), Some(false), "{off} in {menu:?}");
    }
    let menu = h.menu_on("files");
    for off in ["New folder", "Paste"] {
        assert_eq!(enabled(&menu, off), Some(false), "{off} in {menu:?}");
    }
    h.select(&["a.txt"]);
    h.act(Paste);
    h.act(NewFolder);
    h.act(Rename);
    h.act(Trash);
    assert!(by_test_id(&mut h.cx, h.window.id(), trove::RENAME_FIELD).is_none());
    assert_eq!(h.names(), ["days", "a.txt", "b.txt"]);
    assert_eq!(fs::read(h.work.join("trip.zip")).unwrap(), before);
}

#[test]
fn an_entry_has_no_owner() {
    let mut h = Harness::new();
    let owner = |h: &Harness, name: &str| h.tab().read(&h.cx).column_value(name, Col::Owner).unwrap();
    h.act(ToggleColumn(Col::Owner));
    let sort = |h: &mut Harness| {
        let list = by_test_id(&mut h.cx, h.window.id(), "files-table").unwrap().id;
        h.cx.emit(list, SortChanged { column: "owner".into(), direction: SortDirection::Ascending });
        h.settle();
    };
    sort(&mut h);
    h.eventually("the file has an owner", |h| !owner(h, "trip.zip").is_empty());
    h.act(GoTo(h.work.join("trip.zip/trip")));
    sort(&mut h);
    assert_eq!(h.names(), ["days", "a.txt", "b.txt"]);
    assert_eq!(owner(&h, "a.txt"), "");
}

#[test]
fn entries_paste_outside_and_undo() {
    let mut h = Harness::inside();
    h.select(&["days", "b.txt"]);
    h.act(Copy);
    let out = h.work.join("out");
    h.act(GoTo(out.clone()));
    h.act(Paste);
    h.eventually("the copies are listed", |h| h.names() == ["days", "b.txt"]);
    assert_eq!(fs::read_to_string(out.join("b.txt")).unwrap(), "words of b");
    assert_eq!(fs::read_to_string(out.join("days/one.txt")).unwrap(), "one");
    h.act(Undo);
    h.eventually("the copies go", |h| h.names().is_empty());
}

#[test]
fn an_entry_previews_from_its_own_file() {
    let mut h = Harness::inside();
    h.select(&["b.txt"]);
    h.act(QuickLook);
    h.eventually("the text shows", |h| {
        let look = h.window.root().read(&h.cx).quicklook().clone();
        look.update(&mut h.cx, |q, cx| q.drain(WAIT, cx));
        h.cx.run_until_idle();
        h.sees("words of b")
    });
}

#[test]
fn a_broken_archive_says_so() {
    let mut h = Harness::new();
    fs::write(h.work.join("bad.zip"), "no archive").unwrap();
    h.act(GoTo(h.work.join("bad.zip")));
    assert!(h.sees("Could not open the archive"));
    assert!(h.sees("The archive is damaged."), "{}", h.cx.semantic_tree().snapshot());
}

/// Opens two more archives, which puts the names of the others out of memory.
fn forget_the_archive(h: &Harness) {
    for name in ["one.zip", "two.zip"] {
        let other = h.work.join("out").join(name);
        fs::copy(h.work.join("trip.zip"), &other).unwrap();
        let options = trove_fs::ListOptions { show_hidden: true };
        let listing = trove_fs::list_with(other, options, trove_ops::browse::list);
        while !matches!(listing.events.recv_timeout(WAIT).unwrap(), trove_fs::ListEvent::Complete) {}
    }
    assert!(trove_ops::browse::held(&h.work.join("trip.zip/trip/days")).is_none());
}

/// The preview pane with these items in it.
fn previewed(h: &mut Harness, names: &[&str]) -> Entity<trove::Preview> {
    h.act(TogglePreview);
    h.select(names);
    let pane = h.window.root().read(&h.cx).preview().clone();
    pane.update(&mut h.cx, |p, cx| p.drain(WAIT, cx));
    pane
}

#[test]
fn a_folder_previews_as_one_without_the_names_in_memory() {
    let mut h = Harness::inside();
    forget_the_archive(&h);
    let pane = previewed(&mut h, &["days"]);
    let info = pane.read(&h.cx).loaded().info.clone().expect("the folder's information");
    assert!(info.is_dir);
}

#[test]
fn entries_picked_together_add_up() {
    let mut h = Harness::inside();
    forget_the_archive(&h);
    let pane = previewed(&mut h, &["days", "a.txt", "b.txt"]);
    assert_eq!(pane.read(&h.cx).loaded().total, Some(("a".len() + "words of b".len()) as u64));
}
