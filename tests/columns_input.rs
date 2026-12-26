#![cfg(target_os = "linux")]
#![allow(clippy::expect_used, clippy::unwrap_used)]

//! Tier 2: the columns view under real key events on the GPUI presenter, drawn headless. Which
//! column holds the keys and how far the row is scrolled exist only there: `TestBackend` moves
//! no selection for Down and scrolls no row.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use nd::components::services::Chrome;
use nd::core::{Point, Rect, WindowId};
use nd::prelude::*;
use nd::test::{Role, SemanticNode};
use nd_backend_gpui::{GpuiBackend, GpuiChrome, GpuiHost};
use nd_gpui::gpui::{self, HeadlessAppContext, KeyDownEvent, Keystroke, PlatformInput};
use trove::actions::{GoTo, OpenPlaceInNewTab};
use trove::{Location, Root, Start, Tab, View};

const WIDTH: f32 = 1200.;
/// Long enough for a machine with far more to do than it has processors.
const WAIT: Duration = Duration::from_secs(30);
/// Under a pointer at rest nothing opens once a late layout has changed what is there, until the hand
/// moves. A hand that waited this long for a folder does.
const NUDGE: Duration = Duration::from_secs(4);

struct Rig {
    cx: HeadlessAppContext,
    host: GpuiHost,
    window: WindowId,
    root: Entity<Root>,
    home: PathBuf,
    _dir: tempfile::TempDir,
}

impl Rig {
    /// The columns view of `Library`, in a fixture where `prepare` ran first.
    fn library(prepare: impl FnOnce(&Path)) -> Self {
        let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
        let home = trove::demo_root_in(dir.path());
        prepare(&home.join("Library"));
        let start = home.join("Library");
        let text = nd_gpui::gpui_platform::current_platform(true).text_system();
        let mut cx =
            HeadlessAppContext::with_platform(text, Arc::new(()), nd_gpui::gpui_platform::current_headless_renderer);
        let mut opened = None;
        let host = cx.update(|cx| {
            GpuiHost::builder().quit_when_empty(false).start(cx, |app| {
                let backend = app.backend_as::<GpuiBackend>().cloned().unwrap();
                app.set_global(Chrome(GpuiChrome::new(backend)));
                trove::init(app);
                let options = WindowOptions::main("main").size(size(px(WIDTH), px(700.))).takes_file_moves();
                let handle =
                    app.open_window(options, |window, cx| cx.new(|cx| Root::new(Start::Path(start), window, cx)));
                opened = Some((handle.id(), handle.root().clone()));
            })
        });
        let (window, root) = opened.unwrap();
        let mut rig = Self { cx, host, window, root, home, _dir: dir };
        rig.settle();
        rig.with_tab(|t, cx| t.set_view(View::Columns, cx));
        assert!(rig.focused("files-columns"), "the columns have the keys");
        rig
    }

    fn frames(&mut self, n: usize) {
        for _ in 0..n {
            self.cx.run_until_parked();
            let host = &self.host;
            self.cx.update(|cx| {
                host.pump(cx);
                host.draw(cx);
            });
            std::thread::sleep(Duration::from_millis(4));
        }
    }

    /// Draws, with everything the listings sent applied: no pump runs on this host.
    fn settle(&mut self) {
        for _ in 0..2 {
            self.frames(3);
            let (host, root) = (&self.host, &self.root);
            self.cx.update(|cx| {
                host.update(cx, |app| {
                    let tab = root.update(app, |r, cx| {
                        r.drain(WAIT, cx);
                        r.active_tab().clone()
                    });
                    tab.update(app, |t, cx| t.drain_extras(WAIT, cx));
                });
            });
        }
        self.frames(4);
    }

    fn tab<R>(&self, read: impl FnOnce(&Tab) -> R) -> R {
        self.host.read(|app| read(self.root.read(app).active_tab().read(app)))
    }

    fn with_app<R>(&mut self, change: impl FnOnce(&mut App) -> R) -> R {
        let host = &self.host;
        let out = self.cx.update(|cx| host.update(cx, change));
        self.settle();
        out
    }

    fn with_tab(&mut self, change: impl FnOnce(&mut Tab, &mut Context<Tab>)) {
        let tab = self.host.read(|app| self.root.read(app).active_tab().clone());
        self.with_app(|app| tab.update(app, change));
    }

    fn location(&self) -> Location {
        self.tab(|t| t.location().clone())
    }

    fn selected(&self) -> Vec<String> {
        self.tab(Tab::selected_names)
    }

    /// Presses and lets go of `button` in the middle of `id`, with nothing applied after.
    fn press(&mut self, id: &str, button: gpui::MouseButton) {
        let at = self.bounds(id);
        let (x, y) = (at.origin.x + at.size.width / 2., at.origin.y + at.size.height / 2.);
        let position = gpui::point(gpui::px(x), gpui::px(y));
        let handle = self.host.window_handle(self.window).unwrap();
        self.cx.update(|cx| {
            let down = gpui::MouseDownEvent { button, position, click_count: 1, ..Default::default() };
            let up = gpui::MouseUpEvent { button, position, click_count: 1, ..Default::default() };
            for event in [PlatformInput::MouseDown(down), PlatformInput::MouseUp(up)] {
                let _ = handle.update(cx, |_, window, cx| window.dispatch_event(event, cx));
            }
        });
        self.frames(1);
    }

    fn key(&mut self, key: &'static str) {
        self.send_key(key);
        self.settle();
    }

    fn send_key(&mut self, key: &'static str) {
        self.key_down(key, false);
    }

    /// The repeat of a key held down.
    fn repeat(&mut self, key: &'static str) {
        self.key_down(key, true);
        self.settle();
    }

    fn key_down(&mut self, key: &'static str, is_held: bool) {
        let keystroke = Keystroke::parse(key).unwrap();
        let handle = self.host.window_handle(self.window).unwrap();
        self.cx.update(|cx| {
            let event = KeyDownEvent { keystroke, is_held, prefer_character_input: false };
            let _ = handle.update(cx, |_, window, cx| window.dispatch_event(PlatformInput::KeyDown(event), cx));
        });
        self.frames(1);
    }

    /// Every name under the first `role` shown, itself included.
    fn names_in(&self, role: Role) -> Option<Vec<String>> {
        fn first(node: &SemanticNode, role: Role) -> Option<&SemanticNode> {
            if node.role == role { Some(node) } else { node.children.iter().find_map(|c| first(c, role)) }
        }
        fn names(node: &SemanticNode, out: &mut Vec<String>) {
            out.push(node.name.clone());
            node.children.iter().for_each(|c| names(c, out));
        }
        let tree = self.host.read(|app| app.semantic_window(self.window)).unwrap();
        let mut out = Vec::new();
        names(first(&tree.root, role)?, &mut out);
        Some(out)
    }

    fn focus(&mut self, id: &'static str) {
        let window = self.window;
        self.with_app(|app| app.focus_id(window, id));
        assert!(self.focused(id), "{id} has the keys");
    }

    fn wheel(&mut self, id: &str, dy: f32) {
        let at = self.bounds(id);
        let position =
            gpui::point(gpui::px(at.origin.x + at.size.width / 2.), gpui::px(at.origin.y + at.size.height / 2.));
        // A notched wheel, so each call is a gesture of its own.
        let delta = gpui::ScrollDelta::Lines(gpui::point(0., dy));
        let handle = self.host.window_handle(self.window).unwrap();
        self.cx.update(|cx| {
            let event = gpui::ScrollEvent { position, delta, ..Default::default() };
            let _ = handle.update(cx, |_, window, cx| window.dispatch_event(PlatformInput::Scroll(event), cx));
        });
        self.settle();
    }

    fn toggle_preview(&mut self) {
        let window = self.window;
        self.with_app(|app| app.dispatch_action(window, &trove::actions::TogglePreview));
    }

    fn resize(&mut self, width: f32) {
        let was = self.bounds("columns").size.width;
        let handle = self.host.window_handle(self.window).unwrap();
        self.cx.update(|cx| {
            let _ = handle.update(cx, |_, window, cx| {
                window.resize(gpui::size(gpui::px(width), gpui::px(700.)));
                window.bounds_changed(cx);
            });
        });
        self.settle();
        assert_ne!(self.bounds("columns").size.width, was, "the row takes the new width");
    }

    fn node(&self, id: &str) -> Option<SemanticNode> {
        fn find(node: &SemanticNode, id: &str) -> Option<SemanticNode> {
            if node.test_id.as_deref() == Some(id) {
                return Some(node.clone());
            }
            node.children.iter().find_map(|c| find(c, id))
        }
        let tree = self.host.read(|app| app.semantic_window(self.window))?;
        find(&tree.root, id)
    }

    fn focused(&self, id: &str) -> bool {
        self.node(id).is_some_and(|n| n.focused)
    }

    fn bounds(&self, id: &str) -> Rect {
        self.node(id).and_then(|n| n.bounds).unwrap_or_else(|| panic!("no bounds for {id}"))
    }

    /// The middle of the row `name` in the column `list`, once the folder's watch has listed it.
    fn row(&mut self, list: &str, name: &str) -> (f32, f32) {
        fn find(node: &SemanticNode, name: &str) -> Option<Rect> {
            let own = (node.name == name).then_some(node.bounds).flatten();
            own.or_else(|| node.children.iter().find_map(|c| find(c, name)))
        }
        let deadline = std::time::Instant::now() + WAIT;
        loop {
            if let Some(at) = self.node(list).and_then(|node| find(&node, name)) {
                return (at.origin.x + at.size.width / 2., at.origin.y + at.size.height / 2.);
            }
            assert!(std::time::Instant::now() < deadline, "no row {name} in {list}");
            self.settle();
        }
    }

    /// As [`row`](Self::row), once the columns no longer scroll.
    fn row_at_rest(&mut self, list: &str, name: &str) -> (f32, f32) {
        let deadline = std::time::Instant::now() + WAIT;
        let mut at = self.row(list, name);
        loop {
            self.frames(2);
            let now = self.row(list, name);
            if now == at {
                return at;
            }
            assert!(std::time::Instant::now() < deadline, "{name} moves on: {at:?}, {now:?}");
            at = now;
        }
    }

    /// Drags what is at `from` onto `to` and waits for `lands` to be there.
    fn drag(&mut self, from: (f32, f32), to: (f32, f32), lands: &str) {
        let button = gpui::MouseButton::Left;
        let down = gpui::MouseDownEvent { button, position: point_at(from), click_count: 1, ..Default::default() };
        self.input(PlatformInput::MouseDown(down));
        self.drag_to((from.0 + 12., from.1));
        // No frame with the drag over a folder: on a slow machine one is a rest, which opens it.
        let over = gpui::MouseMoveEvent { position: point_at(to), pressed_button: Some(button), ..Default::default() };
        let up = gpui::MouseUpEvent { button, position: point_at(to), click_count: 1, ..Default::default() };
        self.inputs([PlatformInput::MouseMove(over), PlatformInput::MouseUp(up)]);
        let path = self.home.join("Library").join(lands);
        let deadline = std::time::Instant::now() + WAIT;
        while !path.exists() {
            assert!(std::time::Instant::now() < deadline, "nothing landed at {lands}");
            self.with_app(trove::ops::run_deferred);
        }
    }

    /// Where a column starts in the row, as drawn: 0 at the row's own left edge.
    fn left(&self, id: &str) -> f32 {
        self.bounds(id).origin.x - self.bounds("columns").origin.x
    }

    fn assert_shows(&self, id: &str) {
        let (left, width) = (self.left(id), self.bounds(id).size.width);
        let row = self.bounds("columns").size.width;
        assert!(left >= -1. && left + width <= row + 1., "{id} at {left}, {width} wide, in a row of {row}");
    }
}

fn folders(library: &Path) {
    for path in ["Album/One/Deep", "Album/Two", "Zine"] {
        fs::create_dir_all(library.join(path)).unwrap();
    }
}

#[test]
fn the_arrows_go_on_in_the_column_they_moved_to() {
    let mut rig = Rig::library(folders);
    let library = rig.home.join("Library");
    rig.with_tab(|t, cx| t.select_names(&["Album"], cx));
    rig.key("right");
    assert_eq!(rig.location(), Location::Dir(library.join("Album")));
    assert!(rig.focused("files-columns"), "the column stepped into has the keys");
    rig.key("down");
    assert_eq!(rig.selected(), ["One"]);
    rig.key("down");
    assert_eq!(rig.selected(), ["Two"]);
    rig.key("up");
    rig.key("right");
    assert_eq!(rig.location(), Location::Dir(library.join("Album/One")));
    rig.key("left");
    assert_eq!(rig.location(), Location::Dir(library.join("Album")));
    assert_eq!(rig.selected(), ["One"]);
    rig.key("down");
    assert_eq!(rig.selected(), ["Two"], "Left leaves the keys on the folder it came out of");
    rig.key("space");
    assert!(rig.host.read(|app| rig.root.read(app).quicklook().read(app).is_open()), "Space reaches the files");
}

#[test]
fn files_drag_from_and_onto_every_column() {
    let mut rig = Rig::library(|library| {
        fs::create_dir_all(library.join("Album/One/Deep")).unwrap();
        fs::create_dir_all(library.join("Zine")).unwrap();
        for file in ["a.txt", "Album/b.txt", "Album/c.txt", "Album/One/d.txt"] {
            fs::write(library.join(file), file).unwrap();
        }
    });
    rig.with_tab(|t, cx| t.select_names(&["Album"], cx));
    rig.key("right");
    rig.with_tab(|t, cx| t.select_names(&["One"], cx));
    let (parent, current, next) = ("column-1", "files-columns", "column-next");
    let zine = rig.row(parent, "Zine");
    for (list, file) in [(current, "b.txt"), (parent, "a.txt"), (next, "d.txt")] {
        let from = rig.row(list, file);
        let onto = rig.row(parent, "Zine");
        rig.drag(from, onto, &format!("Zine/{file}"));
    }

    let from = rig.row(current, "c.txt");
    let box_of = rig.bounds("column-box-1");
    rig.drag(from, (zine.0, box_of.origin.y + box_of.size.height - 20.), "c.txt");
    let (from, onto) = (rig.row(parent, "c.txt"), rig.row(next, "Deep"));
    rig.drag(from, onto, "Album/One/Deep/c.txt");
}

#[test]
fn each_column_opened_scrolls_into_view() {
    let deep = "Album/One/Deep/Deeper/Deepest/End";
    let mut rig = Rig::library(|library| fs::create_dir_all(library.join(deep)).unwrap());
    let mut at = rig.home.join("Library");
    for (i, name) in deep.split('/').enumerate() {
        let tab = rig.host.read(|app| rig.root.read(app).active_tab().clone());
        let host = &rig.host;
        rig.cx.update(|cx| host.update(cx, |app| tab.update(app, |t, cx| t.select_names(&[name], cx))));
        rig.frames(8);
        rig.assert_shows(&format!("column-box-{}", i + 2));
        rig.key("right");
        at.push(name);
        assert_eq!(rig.location(), Location::Dir(at.clone()));
    }
    assert!(rig.left("column-box-0") < -100., "the row scrolled: {}", rig.left("column-box-0"));
}

#[test]
fn a_new_width_keeps_the_last_column_in_view_and_a_row_scrolled_back_where_it_is() {
    let deep = "Album/One/Deep/Deeper/Deepest";
    let mut rig = Rig::library(|library| fs::create_dir_all(library.join(deep)).unwrap());
    for name in ["Album", "One", "Deep", "Deeper"] {
        rig.with_tab(|t, cx| t.select_names(&[name], cx));
        rig.key("right");
    }
    let last = "column-box-5";
    rig.assert_shows(last);
    rig.resize(WIDTH - 200.);
    rig.assert_shows(last);

    let window = rig.window;
    rig.with_app(|app| app.scroll_into_view(window, "column-box-0"));
    assert_eq!(rig.left("column-box-0"), 0.);
    rig.resize(WIDTH - 120.);
    assert_eq!(rig.left("column-box-0"), 0., "a wider window");
    rig.resize(WIDTH - 240.);
    assert_eq!(rig.left("column-box-0"), 0., "a narrower window");
}

/// Four folders down with a file in the last, more columns than the row has room for.
fn deep_file() -> Rig {
    let mut rig = Rig::library(|library| {
        fs::create_dir_all(library.join("Album/One/Deep/Deeper")).unwrap();
        fs::write(library.join("Album/One/Deep/Deeper/notes.txt"), "notes").unwrap();
    });
    for name in ["Album", "One", "Deep", "Deeper"] {
        rig.with_tab(|t, cx| t.select_names(&[name], cx));
        rig.key("right");
    }
    rig.with_tab(|t, cx| t.select_names(&["notes.txt"], cx));
    rig
}

#[test]
fn the_preview_button_adds_and_takes_the_last_column() {
    let mut rig = deep_file();
    let files = "column-box-5";
    rig.assert_shows("column-preview");
    rig.toggle_preview();
    assert!(rig.node("column-preview").is_none());
    rig.assert_shows(files);
    rig.toggle_preview();
    rig.assert_shows("column-preview");
    let row = rig.bounds("columns").size.width;
    assert!((row - (WIDTH - rig.bounds("columns").origin.x)).abs() < 2., "no pane takes from the row's {row}");
    rig.toggle_preview();
    assert!(rig.node("column-preview").is_none());
    rig.assert_shows(files);
    let end = rig.left(files) + rig.bounds(files).size.width;
    assert!((end - row).abs() < 2., "the files' column ends the row again, at {end} of {row}");
}

#[test]
fn taking_the_preview_away_leaves_a_row_scrolled_back_where_it_is() {
    let mut rig = deep_file();
    let window = rig.window;
    rig.with_app(|app| app.scroll_into_view(window, "column-box-0"));
    assert_eq!(rig.left("column-box-0"), 0.);
    rig.toggle_preview();
    assert_eq!(rig.left("column-box-0"), 0.);
    rig.toggle_preview();
    rig.assert_shows("column-preview");
}

#[test]
fn in_a_narrow_window_the_button_still_works_the_column() {
    let mut rig = deep_file();
    let files = "column-box-5";
    let quick_look = |rig: &Rig| rig.host.read(|app| rig.root.read(app).quicklook().read(app).is_open());
    for width in [900., 760., 700., 520., 480.] {
        rig.resize(width);
        rig.assert_shows(files);
        rig.assert_shows("column-preview");
        rig.toggle_preview();
        assert!(rig.node("column-preview").is_none(), "off at {width}");
        rig.assert_shows(files);
        rig.toggle_preview();
        rig.assert_shows(files);
        rig.assert_shows("column-preview");
        assert!(!quick_look(&rig), "no Quick Look in its place at {width}");
    }
    // The sidebar leaves the row less than the two need.
    rig.resize(600.);
    assert!(rig.node("column-preview").is_none(), "no room beside the files");
    rig.assert_shows(files);
    rig.toggle_preview();
    assert!(quick_look(&rig), "the button opens Quick Look instead");
    rig.resize(900.);
    rig.assert_shows(files);
    rig.assert_shows("column-preview");
}

#[test]
fn a_row_too_narrow_for_the_next_column_keeps_the_active_one_whole() {
    let deep = "Album/One/Deep/Deeper/Deepest";
    let mut rig = Rig::library(|library| fs::create_dir_all(library.join(deep)).unwrap());
    rig.resize(600.);
    for (i, name) in ["Album", "One", "Deep", "Deeper"].into_iter().enumerate() {
        rig.with_tab(|t, cx| t.select_names(&[name], cx));
        rig.assert_shows(&format!("column-box-{}", i + 1));
        rig.key("right");
        rig.assert_shows(&format!("column-box-{}", i + 2));
    }
}

/// A press while a menu waits for the apps it lists drops the menu.
#[test]
fn a_press_drops_a_menu_still_waiting() {
    let mut rig = deep_file();
    let row = trove::row_id("notes.txt");
    let menu = |rig: &Rig| rig.names_in(Role::Menu).is_some();
    rig.press(&row, gpui::MouseButton::Right);
    rig.settle();
    assert!(menu(&rig), "left alone, it opens");
    rig.key("escape");
    assert!(!menu(&rig));

    rig.press(&row, gpui::MouseButton::Right);
    rig.press("status", gpui::MouseButton::Left);
    rig.settle();
    assert_eq!(rig.selected(), ["notes.txt"]);
    assert!(!menu(&rig), "after a click elsewhere");

    rig.press(&row, gpui::MouseButton::Right);
    rig.send_key("f9");
    rig.settle();
    assert_eq!(rig.selected(), ["notes.txt"]);
    assert!(!menu(&rig), "after a key");
}

/// The Menu key on a selected item that is scrolled out of view shows it and opens its own menu.
#[test]
fn the_menu_key_opens_the_menu_of_a_selected_item_out_of_view() {
    let trash = "../.local/share/Trash";
    let mut rig = Rig::library(|library| {
        for dir in [library.join("Many"), library.join(trash).join("files")] {
            for n in 100..400 {
                fs::create_dir_all(dir.join(format!("Item {n}"))).unwrap();
            }
        }
        fs::create_dir_all(library.join(trash).join("info")).unwrap();
    });
    let many = rig.home.join("Library/Many");
    let bin = rig.home.join(".local/share/Trash/files");
    for (dir, its_own) in [(many, "Open in new tab"), (bin, "Restore")] {
        for view in [View::List, View::Grid, View::Columns] {
            let at = format!("{view:?} of {}", dir.display());
            let (to, window) = (dir.clone(), rig.window);
            rig.with_tab(|t, cx| t.set_view(view, cx));
            rig.with_app(|app| app.dispatch_action(window, &trove::actions::GoTo(to)));
            rig.with_tab(|t, cx| t.select_names(&["Item 101"], cx));
            rig.with_app(|app| app.dispatch_action(window, &trove::actions::FocusFiles));
            let row = trove::row_id("Item 101");
            let last = trove::row_id("Item 399");
            assert!(rig.node(&last).is_none(), "{at}: the last item starts below the fold");
            rig.wheel(&row, -5000.);
            assert!(rig.node(&last).is_some(), "{at}: scrolled to the end");
            rig.key("menu");
            let shown = rig.names_in(Role::Menu).unwrap_or_else(|| panic!("{at}: no menu"));
            assert!(shown.iter().any(|n| n == its_own), "{at}: {shown:?}");
            assert_eq!(rig.selected(), ["Item 101"], "{at}");
            assert!(rig.node(&last).is_none(), "{at}: scrolled back");
            rig.key("escape");
        }
    }
}

/// Holding Enter runs through the menu and the question it opens without emptying anything.
#[test]
fn enter_held_from_the_menu_key_on_leaves_the_trash_as_it_is() {
    let mut rig = Rig::library(|library| {
        let trash = library.join("../.local/share/Trash");
        fs::create_dir_all(trash.join("files/Keep me")).unwrap();
        fs::create_dir_all(trash.join("info")).unwrap();
    });
    let (bin, window) = (rig.home.join(".local/share/Trash/files"), rig.window);
    let kept = bin.join("Keep me");
    let to = bin.clone();
    rig.with_app(|app| app.dispatch_action(window, &trove::actions::GoTo(to)));
    rig.with_app(|app| app.dispatch_action(window, &trove::actions::FocusFiles));
    assert!(rig.selected().is_empty());

    rig.key("menu");
    let menu = rig.names_in(Role::Menu).expect("the Trash's menu");
    assert_eq!(menu.last().map(String::as_str), Some("Empty Trash"), "{menu:?}");
    rig.key("enter");
    for _ in 0..3 {
        rig.repeat("enter");
    }
    assert!(rig.names_in(Role::Dialog).is_none() && kept.exists());
    rig.key("escape");

    for answer in ["enter", "space", "escape"] {
        rig.with_app(|app| app.dispatch_action(window, &trove::actions::EmptyTrash));
        assert!(rig.names_in(Role::Dialog).is_some(), "it asks");
        if answer == "enter" {
            rig.repeat("enter");
        }
        rig.key(answer);
        assert!(kept.exists(), "{answer} keeps what is there");
        if rig.names_in(Role::Dialog).is_some() {
            rig.key("escape");
        }
    }
    rig.with_app(|app| app.dispatch_action(window, &trove::actions::EmptyTrash));
    rig.key("tab");
    rig.key("enter");
    assert!(!kept.exists(), "the other button empties it");
}

#[test]
fn every_column_has_the_menu_of_its_own_folder() {
    let mut rig = Rig::library(folders);
    let (library, window) = (rig.home.join("Library"), rig.window);
    for (column, folder) in [("column-next", library.join("Album")), ("column-0", rig.home.clone())] {
        rig.with_tab(|t, cx| t.select_names(&["Album"], cx));
        rig.focus(column);
        rig.key("menu");
        let menu = rig.names_in(Role::Menu).unwrap_or_else(|| panic!("{column}: no menu"));
        assert!(menu.iter().any(|n| n == "New folder"), "{menu:?}");
        assert_eq!(rig.selected(), ["Album"], "{column}: the menu leaves the active column as it is");
        rig.key("enter");
        let made = folder.join("untitled folder");
        assert!(made.is_dir(), "{column}: {} is made", made.display());
        assert!(!library.join("untitled folder").exists(), "{column}");
        assert_eq!(rig.location(), Location::Dir(folder), "{column}: it takes over, to name what it made");
        assert_eq!(rig.tab(|t| t.renaming().map(|r| r.original.clone())).as_deref(), Some("untitled folder"));
        rig.key("escape");
        let to = library.clone();
        rig.with_app(|app| app.dispatch_action(window, &trove::actions::GoTo(to)));
    }
}

#[test]
fn a_right_click_in_a_column_pastes_into_its_folder() {
    let mut rig = Rig::library(|library| {
        folders(library);
        fs::write(library.join("notes.txt"), "x").unwrap();
    });
    let (library, window) = (rig.home.join("Library"), rig.window);
    rig.with_tab(|t, cx| t.select_names(&["notes.txt"], cx));
    rig.with_app(|app| app.dispatch_action(window, &trove::actions::Copy));
    rig.with_tab(|t, cx| t.select_names(&["Album"], cx));
    rig.press("column-box-2", gpui::MouseButton::Right);
    rig.settle();
    for _ in 0..4 {
        rig.key("down");
    }
    let menu = rig.names_in(Role::Menu).expect("a menu");
    rig.key("enter");
    assert!(library.join("Album/notes.txt").is_file(), "{menu:?}");
    assert_eq!(rig.location(), Location::Dir(library.join("Album")));
    assert_eq!(rig.selected(), ["notes.txt"]);
    assert!(rig.focused("files-columns"));
}

#[test]
fn the_menu_key_leaves_a_name_being_edited_alone() {
    let mut rig = Rig::library(folders);
    rig.with_tab(|t, cx| t.select_names(&["Album"], cx));
    rig.key("f2");
    rig.with_tab(|t, cx| t.set_rename_text("Half".into(), cx));
    rig.key("menu");
    let menu = rig.names_in(Role::Menu).unwrap_or_default();
    assert!(!menu.iter().any(|n| n == "New folder"), "{menu:?}");
    assert_eq!(rig.tab(|t| t.renaming().map(|r| r.text.to_string())).as_deref(), Some("Half"));
    let library = rig.home.join("Library");
    assert!(library.join("Album").is_dir() && !library.join("Half").exists());
}

impl Rig {
    fn file_drop(&mut self, event: gpui::FileDropEvent) {
        self.input(PlatformInput::FileDrop(event));
    }

    /// Files not known yet are over `position` until what is there is outlined, and are let go.
    fn hold(&mut self, position: gpui::Point<gpui::Pixels>, modifiers: gpui::Modifiers) {
        self.file_drop(gpui::FileDropEvent::Awaited(Some((position, modifiers))));
        self.frames(2);
        self.file_drop(gpui::FileDropEvent::Held { position, modifiers });
    }

    fn input(&mut self, event: PlatformInput) {
        self.inputs([event]);
    }

    fn inputs<const N: usize>(&mut self, events: [PlatformInput; N]) {
        let handle = self.host.window_handle(self.window).unwrap();
        self.cx.update(|cx| {
            for event in events {
                let _ = handle.update(cx, |_, window, cx| window.dispatch_event(event, cx));
            }
        });
        self.frames(1);
    }

    fn drag_to(&mut self, to: (f32, f32)) {
        let pressed_button = Some(gpui::MouseButton::Left);
        let event = gpui::MouseMoveEvent { position: point_at(to), pressed_button, ..Default::default() };
        self.input(PlatformInput::MouseMove(event));
    }

    /// A file of another app's, outside the library.
    fn stray(&self, name: &str) -> gpui::ExternalPaths {
        let path = self.home.join(name);
        fs::write(&path, name).unwrap();
        gpui::ExternalPaths(vec![path].into())
    }

    /// Longer than a drag rests on a folder before it opens.
    fn rest(&mut self) {
        let since = std::time::Instant::now();
        while since.elapsed().as_secs_f64() < nd::test::SPRING_LOAD_DELAY + 0.1 {
            self.frames(1);
        }
    }

    /// Runs until `done`, on the frame clock a resting drag waits on.
    fn until(&mut self, what: &str, done: impl Fn(&Self) -> bool) {
        let deadline = std::time::Instant::now() + WAIT;
        while !done(self) {
            assert!(std::time::Instant::now() < deadline, "{what}");
            self.with_app(trove::ops::run_deferred);
        }
    }
}

/// Runs `run` inside one GPUI update: in test mode GPUI draws every changed window as the outermost
/// update ends, which an app does not.
fn undrawn<R>(cx: &mut HeadlessAppContext, run: impl FnOnce(&mut gpui::App) -> R) -> R {
    use gpui::AppContext as _;
    cx.update(|cx| cx.new(|_| ()).update(cx, |_, cx| run(cx)))
}

/// Another app's files come over `to`, as a drag of their own.
fn over(paths: Vec<PathBuf>, to: (f32, f32)) -> [PlatformInput; 3] {
    let (position, paths) = (point_at(to), gpui::ExternalPaths(paths.into()));
    let entered = gpui::FileDropEvent::Entered { position, paths };
    [gpui::FileDropEvent::Exited, entered, gpui::FileDropEvent::Pending { position }].map(PlatformInput::FileDrop)
}

fn point_at((x, y): (f32, f32)) -> gpui::Point<gpui::Pixels> {
    gpui::point(gpui::px(x), gpui::px(y))
}

/// The other app names the files after they were let go on Zine and Album was opened: they go into
/// Zine, moved, or copied where that was asked for.
#[test]
fn files_named_after_the_drop_land_on_the_folder_let_go_on() {
    let mut rig = Rig::library(folders);
    let library = rig.home.join("Library");
    for (name, control) in [("moved.txt", false), ("copied.txt", true)] {
        rig.with_tab(|t, cx| t.select_names(&["Album"], cx));
        let position = point_at(rig.row("files-columns", "Zine"));
        let modifiers = gpui::Modifiers { control, ..gpui::Modifiers::none() };
        rig.hold(position, modifiers);
        rig.key("right");
        assert_eq!(rig.location(), Location::Dir(library.join("Album")));
        let stray = rig.stray(name);
        let from = stray.paths()[0].clone();
        rig.file_drop(gpui::FileDropEvent::Arrived(Some(stray)));
        rig.until("lands in Zine", |_| library.join("Zine").join(name).exists());
        assert_eq!(from.exists(), control, "{name}");
        rig.key("left");
    }
}

/// A folder a drag rests on opens as the next column, and so on down to one that was not there when
/// the drag began. Held at the left edge, the row scrolls back to the first.
#[test]
fn a_resting_drag_opens_the_way_to_a_folder() {
    let mut rig = Rig::library(|library| fs::create_dir_all(library.join("Album/One/Deep/Deeper/Deepest")).unwrap());
    let paths = rig.stray("far.txt");
    let entered = point_at(rig.row("files-columns", "Album"));
    rig.file_drop(gpui::FileDropEvent::Entered { position: entered, paths });
    for name in ["Album", "One", "Deep", "Deeper", "Deepest"] {
        let list = if name == "Album" { "files-columns" } else { "column-next" };
        let position = point_at(rig.row(list, name));
        // A hand moves in more than one step.
        let near = point_at((f32::from(position.x) - 40., position.y.into()));
        rig.file_drop(gpui::FileDropEvent::Pending { position: near });
        rig.file_drop(gpui::FileDropEvent::Pending { position });
        if name != "Deepest" {
            rig.until("the folder opens", |r| r.selected() == [name]);
        }
    }
    let position = point_at(rig.row("column-next", "Deepest"));
    rig.file_drop(gpui::FileDropEvent::Pending { position });
    let edge = rig.bounds("columns");
    let first = rig.left("column-box-0");
    assert!(first < -100., "the row followed the columns that opened: {first}");
    let at_edge = point_at((edge.origin.x + 4., edge.origin.y + edge.size.height - 60.));
    rig.file_drop(gpui::FileDropEvent::Pending { position: at_edge });
    rig.until("the row scrolls back", |r| r.left("column-box-0") >= -1.);
    let position = point_at(rig.row("column-1", "Album"));
    rig.file_drop(gpui::FileDropEvent::Pending { position });
    rig.file_drop(gpui::FileDropEvent::Submit { position });
    let landed = rig.home.join("Library/Album/far.txt");
    rig.until("lands in Album", move |_| landed.exists());
}

/// A row dragged onto a folder of its own list goes on into it, though the rows it came from are
/// gone, and lands there with nothing but the empty folder's page under it.
#[test]
fn a_row_dragged_into_an_empty_folder_that_opened_lands_there() {
    let mut rig = Rig::library(|library| {
        fs::create_dir_all(library.join("Hollow")).unwrap();
        fs::write(library.join("loose.txt"), "loose").unwrap();
    });
    let library = rig.home.join("Library");
    rig.with_tab(|t, cx| t.set_view(View::List, cx));
    let (from, folder) = (rig.row("files-table", "loose.txt"), rig.row("files-table", "Hollow"));
    let button = gpui::MouseButton::Left;
    let position = point_at(from);
    let down = gpui::MouseDownEvent { button, position, click_count: 1, ..Default::default() };
    rig.input(PlatformInput::MouseDown(down));
    rig.drag_to((from.0 + 12., from.1));
    rig.drag_to(folder);
    let hollow = Location::Dir(library.join("Hollow"));
    rig.until("the folder opens", |r| r.location() == hollow && r.node("files-table-empty").is_some());
    let page = rig.bounds("files-table-empty");
    let to = (page.origin.x + 40., page.origin.y + page.size.height - 40.);
    rig.drag_to(to);
    let up = gpui::MouseUpEvent { button, position: point_at(to), click_count: 1, ..Default::default() };
    rig.input(PlatformInput::MouseUp(up));
    rig.until("lands in it", |_| library.join("Hollow/loose.txt").exists());
}

/// Four folders deep, as a drag that rests on a list finds them: each fills the row the last one was
/// on.
fn nested(library: &Path) {
    fs::create_dir_all(library.join("Alpha/A1/B1/C1")).unwrap();
}

/// The first folder a drag rests on opens, and none under it until the pointer has moved on. Let go
/// there, however long after, the files land in the folder that opened.
#[test]
fn a_drag_at_rest_opens_one_folder() {
    let mut rig = Rig::library(nested);
    let library = rig.home.join("Library");
    rig.with_tab(|t, cx| t.set_view(View::List, cx));
    let at = rig.row("files-table", "Alpha");
    let position = point_at(at);
    let paths = rig.stray("far.txt");
    rig.file_drop(gpui::FileDropEvent::Entered { position, paths });
    rig.file_drop(gpui::FileDropEvent::Pending { position });
    let alpha = Location::Dir(library.join("Alpha"));
    rig.until("Alpha opens", |r| r.location() == alpha);
    rig.settle();
    for shift in [0., 3.] {
        let position = point_at((at.0 + shift, at.1));
        rig.file_drop(gpui::FileDropEvent::Pending { position });
        rig.rest();
        assert_eq!(rig.location(), alpha, "moved by {shift}");
    }
    rig.with_tab(|t, cx| t.reload(cx));
    rig.settle();
    assert_eq!(rig.mark(), Some(("drop-in-opened".to_owned(), None)));
    rig.file_drop(gpui::FileDropEvent::Submit { position });
    let landed = library.join("Alpha/far.txt");
    rig.until("lands in the folder that opened", |_| landed.exists());
}

/// Let go in the very moment the window goes to another folder, before that shows, the files stay
/// where they are. Once it shows as what takes them they go into it, and the keys held count.
#[test]
fn a_drop_as_a_folder_opens_copies_with_control() {
    let mut rig = Rig::library(folders);
    let library = rig.home.join("Library");
    rig.with_tab(|t, cx| t.set_view(View::List, cx));
    let at = rig.row("files-table", "Zine");
    let position = point_at(at);
    let paths = rig.stray("far.txt");
    let from = paths.paths()[0].clone();
    rig.file_drop(gpui::FileDropEvent::Entered { position, paths });
    rig.file_drop(gpui::FileDropEvent::Modifiers(gpui::Modifiers::control()));
    rig.file_drop(gpui::FileDropEvent::Pending { position });
    let (host, window) = (&rig.host, rig.window);
    let taken = rig.cx.update(|cx| {
        // In one go: the window lays the new list out as soon as this returns.
        host.update(cx, |app| {
            app.dispatch_action(window, &GoTo(library.join("Album")));
            app.frame();
            app.drag_released(window, Point { x: at.0, y: at.1 })
        })
    });
    assert!(!taken, "nothing of the folder shows yet");
    rig.file_drop(gpui::FileDropEvent::Submit { position });
    rig.nothing_lands(&from);
    assert!(!library.join("Zine/far.txt").exists() && !library.join("Album/far.txt").exists());

    let at = rig.foot("files-table");
    rig.files_over(vec![from.clone()], at);
    rig.file_drop(gpui::FileDropEvent::Modifiers(gpui::Modifiers::control()));
    assert_eq!(rig.mark(), Some(("files-table".to_owned(), None)));
    rig.let_go(at);
    let landed = library.join("Album/far.txt");
    rig.until("lands in the folder opened", |_| landed.exists());
    assert!(from.exists(), "a copy leaves the other app's file");
}

/// What a drag carries, and when it is let go after the folder under it sprang open.
#[derive(Clone, Copy, Debug)]
struct Release {
    /// A folder of the library's own, else another app's file.
    own: bool,
    /// What the folder holds has been read.
    listed: bool,
    /// Draws in between.
    draws: usize,
    /// The view has changed again since the last of them.
    changed: bool,
}

const RELEASES: [Release; 5] = [
    Release { own: false, listed: false, draws: 0, changed: false },
    Release { own: false, listed: true, draws: 0, changed: false },
    Release { own: true, listed: true, draws: 2, changed: false },
    Release { own: false, listed: true, draws: 8, changed: false },
    Release { own: false, listed: false, draws: 2, changed: true },
];

impl Rig {
    fn dispatch(&mut self, events: impl IntoIterator<Item = PlatformInput>) {
        let handle = self.host.window_handle(self.window).unwrap();
        self.cx.update(|cx| {
            for event in events {
                let _ = handle.update(cx, |_, window, cx| window.dispatch_event(event, cx));
            }
        });
    }

    /// Drags the folder `Aster` of `list`, or a file of another app's, onto its folder `Aria`, rests
    /// there until that opens, moves on to `then`, and lets go. The name of what was dragged.
    fn drop_as_it_opens(&mut self, list: &str, release: Release, then: Option<(f32, f32)>) -> &'static str {
        let button = gpui::MouseButton::Left;
        let over = |own: bool, at| match own {
            true => PlatformInput::MouseMove(gpui::MouseMoveEvent {
                position: point_at(at),
                pressed_button: Some(button),
                ..Default::default()
            }),
            false => PlatformInput::FileDrop(gpui::FileDropEvent::Pending { position: point_at(at) }),
        };
        let at = self.row_at_rest(list, "Aria");
        let shown = |host: &GpuiHost, root: &Entity<Root>| {
            host.read(|app| {
                let tab = root.read(app).active_tab().read(app);
                (tab.location().clone(), tab.selected_names())
            })
        };
        if release.own {
            let from = self.row(list, "Aster");
            let position = point_at(from);
            let down = gpui::MouseDownEvent { button, position, click_count: 1, ..Default::default() };
            self.input(PlatformInput::MouseDown(down));
            self.drag_to((from.0 + 12., from.1));
        }
        // Taken first: on a slow machine the draw that ends this update can be the one that opens it.
        let before = shown(&self.host, &self.root);
        if release.own {
            self.dispatch([over(true, at)]);
        } else {
            let entered = gpui::FileDropEvent::Entered { position: point_at(at), paths: self.stray("far.txt") };
            self.dispatch([PlatformInput::FileDrop(entered), over(false, at)]);
        }
        let deadline = std::time::Instant::now() + WAIT;
        let mut nudge = std::time::Instant::now() + NUDGE;
        while shown(&self.host, &self.root) == before {
            let now = std::time::Instant::now();
            assert!(now < deadline, "Aria opens: {release:?} at {at:?}, marked {:?}", self.mark());
            if now > nudge {
                nudge = now + NUDGE;
                self.dispatch([over(release.own, (at.0 - 40., at.1)), over(release.own, at)]);
                continue;
            }
            // The pump that opens it is not followed by a draw.
            let (host, root) = (&self.host, &self.root);
            self.cx.update(|cx| {
                host.pump(cx);
                if shown(host, root) == before {
                    host.draw(cx);
                }
            });
            std::thread::sleep(Duration::from_millis(4));
        }
        let (host, root) = (&self.host, &self.root);
        self.cx.update(|cx| {
            if release.listed {
                host.update(cx, |app| {
                    let tab = root.read(app).active_tab().clone();
                    tab.update(app, |t, cx| {
                        t.drain(WAIT, cx);
                        t.drain_extras(WAIT, cx);
                    });
                });
            }
            for _ in 0..release.draws {
                host.draw(cx);
                host.pump(cx);
            }
        });
        if let Some(to) = then {
            self.dispatch([over(release.own, to)]);
            self.frames(4);
        }
        let position = point_at(then.unwrap_or(at));
        let let_go = match release.own {
            true => {
                PlatformInput::MouseUp(gpui::MouseUpEvent { button, position, click_count: 1, ..Default::default() })
            }
            false => PlatformInput::FileDrop(gpui::FileDropEvent::Submit { position }),
        };
        let (host, root) = (&self.host, &self.root);
        let handle = host.window_handle(self.window).unwrap();
        undrawn(&mut self.cx, |cx| {
            if release.changed {
                host.update(cx, |app| {
                    let tab = root.read(app).active_tab().clone();
                    tab.update(app, |t, cx| {
                        t.drain(WAIT, cx);
                        t.drain_extras(WAIT, cx);
                        cx.notify();
                    });
                });
            }
            let _ = handle.update(cx, |_, window, cx| window.dispatch_event(let_go, cx));
        });
        self.frames(3);
        if release.own { "Aster" } else { "far.txt" }
    }
}

fn spring_folders(dir: &Path) {
    for n in 0..12 {
        fs::create_dir_all(dir.join(format!("Aria/Sub {n:02}"))).unwrap();
    }
    fs::create_dir_all(dir.join("Album/Inner")).unwrap();
    fs::create_dir_all(dir.join("Aster")).unwrap();
}

/// A folder that springs open puts another one under a pointer that has not moved. The one opened
/// is what takes the drop.
fn lands_in_what_opened(releases: &[Release], under: &str, open: impl Fn(&mut Rig, &Path) -> String) {
    for release in releases {
        let mut rig = Rig::library(|library| spring_folders(&library.join(under)));
        let dir = rig.home.join("Library").join(under);
        let list = open(&mut rig, &dir);
        let name = rig.drop_as_it_opens(&list, *release, None);
        rig.until(&format!("{release:?}"), |_| dir.join("Aria").join(name).exists());
    }
}

#[test]
fn a_drop_as_a_folder_opens_in_the_list_lands_in_it() {
    lands_in_what_opened(&RELEASES, "", |rig, _| {
        rig.with_tab(|t, cx| t.set_view(View::List, cx));
        "files-table".into()
    });
}

#[test]
fn a_drop_as_a_folder_opens_in_the_grid_lands_in_it() {
    lands_in_what_opened(&RELEASES, "", |rig, _| {
        rig.with_tab(|t, cx| t.set_view(View::Grid, cx));
        "files-grid".into()
    });
}

/// The row scrolls to the column that opens.
#[test]
fn a_drop_as_the_last_columns_folder_opens_lands_in_it() {
    lands_in_what_opened(&RELEASES[2..], "A/B/C/D/E", |rig, dir| {
        rig.go_to(dir);
        "files-columns".into()
    });
}

#[test]
fn a_drop_as_the_next_columns_folder_opens_lands_in_it() {
    lands_in_what_opened(&RELEASES[2..], "A/B/C/D/E", |rig, dir| {
        rig.go_to(dir.parent().unwrap());
        rig.with_tab(|t, cx| t.select_names(&["E"], cx));
        "column-next".into()
    });
}

/// Opening a folder of an earlier column takes the later ones away.
#[test]
fn a_drop_as_an_earlier_columns_folder_opens_lands_in_it() {
    lands_in_what_opened(&RELEASES[2..], "A/B/C/D/E", |rig, dir| {
        rig.go_to(dir);
        rig.with_tab(|t, cx| t.select_names(&["Album"], cx));
        rig.key("right");
        rig.with_tab(|t, cx| t.select_names(&["Inner"], cx));
        format!("column-{}", rig.tab(|t| t.column_view().ancestors().len()) - 1)
    });
}

fn a_result_opens(view: View) {
    let releases = [RELEASES[1], RELEASES[3]];
    lands_in_what_opened(&releases, "", |rig, _| {
        rig.with_tab(|t, cx| t.set_view(view, cx));
        rig.search("Aria");
        "results-table".into()
    });
}

#[test]
fn a_drop_as_a_search_result_opens_in_the_columns_lands_in_it() {
    a_result_opens(View::Columns);
}

#[test]
fn a_drop_as_a_search_result_opens_in_the_list_lands_in_it() {
    a_result_opens(View::List);
}

/// Lets another app's file go over `row` at every half frame from before its folder opens until after
/// it did: once a frame is built and not drawn, and once it is.
fn lands_at_every_step(under: &str, open: impl Fn(&mut Rig, &Path) -> String) {
    let mut rig = Rig::library(|library| spring_folders(&library.join(under)));
    let dir = rig.home.join("Library").join(under);
    let landed = dir.join("Aria/far.txt");
    for steps in 0..10 {
        rig.go_to(&dir);
        let list = open(&mut rig, &dir);
        let at = rig.row_at_rest(&list, "Aria");
        let stray = rig.stray("far.txt").paths().to_vec();
        let handle = rig.host.window_handle(rig.window).unwrap();
        let (host, root, window) = (rig.host.clone(), rig.root.clone(), rig.window);
        let shown = move |host: &GpuiHost| {
            host.read(|app| {
                let tab = root.read(app).active_tab().read(app);
                let target = format!("{:?}", app.semantic_window(window)).contains("drop-in-opened");
                (tab.location().clone(), tab.selected_names(), target)
            })
        };
        let before = shown(&host);
        // Without a frame: on a slow machine that is the rest that opens it.
        rig.dispatch(over(stray, at));
        let deadline = std::time::Instant::now() + WAIT;
        let mut nudge = std::time::Instant::now() + NUDGE;
        while !undrawn(&mut rig.cx, |cx| {
            host.pump(cx);
            if shown(&host) == before {
                host.draw(cx);
                return false;
            }
            for step in 0..steps {
                if step % 2 == 0 { host.draw(cx) } else { host.pump(cx) }
            }
            let let_go = PlatformInput::FileDrop(gpui::FileDropEvent::Submit { position: point_at(at) });
            let _ = handle.update(cx, |_, window, cx| window.dispatch_event(let_go, cx));
            true
        }) {
            let now = std::time::Instant::now();
            assert!(now < deadline, "Aria opens {steps} steps on, marked {:?}", rig.mark());
            if now > nudge {
                nudge = now + NUDGE;
                let moves = [(at.0 - 40., at.1), at];
                rig.dispatch(
                    moves.map(|at| PlatformInput::FileDrop(gpui::FileDropEvent::Pending { position: point_at(at) })),
                );
            }
            std::thread::sleep(Duration::from_millis(4));
        }
        rig.frames(3);
        rig.until(&format!("lands {steps} steps on"), |_| landed.exists());
        rig.settle();
        fs::remove_file(&landed).unwrap();
    }
}

#[test]
fn a_drop_at_any_step_of_a_folder_opening_in_the_list_lands_in_it() {
    lands_at_every_step("", |rig, _| {
        rig.with_tab(|t, cx| t.set_view(View::List, cx));
        "files-table".into()
    });
}

#[test]
fn a_drop_at_any_step_of_a_folder_opening_in_the_grid_lands_in_it() {
    lands_at_every_step("", |rig, _| {
        rig.with_tab(|t, cx| t.set_view(View::Grid, cx));
        "files-grid".into()
    });
}

#[test]
fn a_drop_at_any_step_of_a_folder_opening_in_the_columns_lands_in_it() {
    lands_at_every_step("A/B/C/D/E", |rig, dir| {
        rig.go_to(dir);
        "files-columns".into()
    });
}

#[test]
fn a_drop_at_any_step_of_a_search_result_opening_lands_in_it() {
    lands_at_every_step("", |rig, _| {
        rig.with_tab(|t, cx| t.set_view(View::List, cx));
        rig.search("Aria");
        "results-table".into()
    });
}

/// A folder of the path opens, and the bar shows other folders of the path in its place.
#[test]
fn a_drop_as_a_folder_in_the_path_opens_lands_in_it() {
    let mut rig = Rig::library(|library| fs::create_dir_all(library.join("A/B/C/D/E/F")).unwrap());
    let library = rig.home.join("Library");
    rig.with_tab(|t, cx| t.set_view(View::List, cx));
    rig.go_to(&library.join("A/B/C/D/E/F"));
    let crumb = (0..12).rev().map(|i| format!("crumb-drop-{i}")).find(|id| rig.node(id).is_some()).unwrap();
    let at = rig.middle(&crumb);
    let stray = rig.stray("far.txt").paths().to_vec();
    rig.files_over(stray, at);
    let opened = library.join("A/B/C/D/E");
    rig.until("E opens", |r| r.location() == Location::Dir(opened.clone()));
    rig.settle();
    rig.rest();
    assert_eq!(rig.mark(), Some(("drop-in-opened".to_owned(), None)));
    rig.let_go(at);
    rig.until("lands in E", |_| opened.join("far.txt").exists());
}

#[test]
fn a_drag_that_moves_on_after_a_folder_opened_drops_in_one_of_its_own() {
    let mut rig = Rig::library(spring_folders);
    let aria = rig.home.join("Library/Aria");
    rig.with_tab(|t, cx| t.set_view(View::List, cx));
    rig.go_to(&aria);
    let sub = rig.row("files-table", "Sub 07");
    rig.go_to(aria.parent().unwrap());
    let release = Release { own: true, listed: true, draws: 2, changed: false };
    let name = rig.drop_as_it_opens("files-table", release, Some(sub));
    rig.until("lands in the folder it moved to", |_| aria.join("Sub 07").join(name).exists());
}

/// A folder dragged a little and let go where it was, or on another of the folders dragged with it,
/// stays, and so do the others.
#[test]
fn a_dragged_folder_takes_no_part_of_its_drag() {
    let mut rig = Rig::library(|library| {
        nested(library);
        fs::create_dir_all(library.join("Beta")).unwrap();
        fs::write(library.join("loose.txt"), "loose").unwrap();
    });
    let library = rig.home.join("Library");
    rig.with_tab(|t, cx| t.set_view(View::List, cx));
    let button = gpui::MouseButton::Left;
    for (selected, onto) in [(&["Alpha"][..], "Alpha"), (&["Alpha", "Beta", "loose.txt"], "Beta")] {
        rig.with_tab(|t, cx| t.select_names(selected, cx));
        rig.frames(2);
        let (from, to) = (rig.row("files-table", "Alpha"), rig.row("files-table", onto));
        let down = gpui::MouseDownEvent { button, position: point_at(from), click_count: 1, ..Default::default() };
        rig.input(PlatformInput::MouseDown(down));
        rig.drag_to((from.0 + 14., from.1));
        rig.drag_to(to);
        rig.rest();
        assert_eq!(rig.location(), Location::Dir(library.clone()), "{onto} does not open");
        let up = gpui::MouseUpEvent { button, position: point_at(to), click_count: 1, ..Default::default() };
        rig.input(PlatformInput::MouseUp(up));
        rig.frames(10);
        rig.with_app(trove::ops::run_deferred);
        rig.settle();
        for name in ["Alpha/A1/B1/C1", "Beta", "loose.txt"] {
            assert!(library.join(name).exists(), "{name} after a drop on {onto}");
        }
    }
}

/// Files the other app never names, and a folder that is gone by the time it does.
#[test]
fn a_drop_that_comes_to_nothing_says_so() {
    let mut rig = Rig::library(folders);
    let library = rig.home.join("Library");
    let notices = |rig: &Rig| {
        rig.host.read(|cx| trove::ops::jobs(cx).read(cx).notices().iter().map(|n| n.title.clone()).collect::<Vec<_>>())
    };
    let hold = |rig: &mut Rig| {
        let position = point_at(rig.row("files-columns", "Zine"));
        rig.hold(position, gpui::Modifiers::none());
    };
    hold(&mut rig);
    rig.file_drop(gpui::FileDropEvent::Arrived(None));
    rig.frames(2);
    assert_eq!(notices(&rig), ["The other app did not say which files were dropped"]);

    hold(&mut rig);
    fs::remove_dir_all(library.join("Zine")).unwrap();
    let stray = rig.stray("kept.txt");
    let from = stray.paths()[0].clone();
    rig.file_drop(gpui::FileDropEvent::Arrived(Some(stray)));
    rig.until("the failure shows", |rig| notices(rig).len() == 2);
    assert!(from.exists());
}

impl Rig {
    fn search(&mut self, name: &str) {
        let window = self.window;
        self.with_app(|app| app.dispatch_action(window, &trove::actions::FocusSearch));
        let search = self.node("search").expect("a search field").id;
        let typed = nd::components::TextChanged { text: name.into() };
        self.with_app(|app| app.events().emitter(search).emit(typed));
        self.until("the results show", |r| r.tab(|t| t.showing_results() && !t.results().names().is_empty()));
    }

    /// What is outlined under the drag: an element or a list as a whole, or an item in one.
    fn mark(&self) -> Option<(String, Option<usize>)> {
        let (node, item) = self.host.backend().drop_mark()?;
        let tree = self.host.read(|app| app.semantic_window(self.window))?;
        let id = tree.root.iter().find(|n| n.id == node).and_then(|n| n.test_id.clone());
        Some((id.expect("what takes drops has an id"), item))
    }

    fn files_over(&mut self, paths: Vec<PathBuf>, to: (f32, f32)) {
        // One frame only: on a slow machine the second can come after the rest that opens a folder.
        self.inputs(over(paths, to));
    }

    fn let_go(&mut self, at: (f32, f32)) {
        self.file_drop(gpui::FileDropEvent::Submit { position: point_at(at) });
    }

    /// The drop just made did nothing: `from` is still where it was, and nothing is said.
    fn nothing_lands(&mut self, from: &Path) {
        self.frames(3);
        self.with_app(trove::ops::run_deferred);
        self.settle();
        assert!(from.exists());
        assert_eq!(self.notices(), [""; 0]);
    }

    fn notices(&self) -> Vec<String> {
        self.host.read(|cx| trove::ops::jobs(cx).read(cx).notices().iter().map(|n| n.title.clone()).collect())
    }

    fn middle(&self, id: &str) -> (f32, f32) {
        let at = self.bounds(id);
        (at.origin.x + at.size.width / 2., at.origin.y + at.size.height / 2.)
    }

    /// Near the foot of what `id` names, below any rows.
    fn foot(&self, id: &str) -> (f32, f32) {
        let at = self.bounds(id);
        (at.origin.x + at.size.width / 2., at.origin.y + at.size.height - 20.)
    }
}

/// The space under a column's rows is that column's folder: it is outlined, and gets the files.
#[test]
fn the_space_in_a_column_takes_files_for_its_folder() {
    let mut rig = Rig::library(folders);
    let library = rig.home.join("Library");
    rig.with_tab(|t, cx| t.select_names(&["Album"], cx));
    rig.key("right");
    let own = rig.foot("column-box-2");
    rig.files_over(vec![library.join("Album")], own);
    assert_eq!(rig.mark(), None, "a folder does not go into itself");
    rig.let_go(own);
    rig.nothing_lands(&library.join("Album"));
    for (column, list, folder) in [
        ("column-box-1", "column-1", library.clone()),
        ("column-box-2", "files-columns", library.join("Album")),
        ("column-box-3", "column-next", library.join("Album/Two")),
    ] {
        let name = format!("{list}.txt");
        let stray = rig.stray(&name).paths().to_vec();
        rig.with_tab(|t, cx| t.select_names(&["Two"], cx));
        let at = rig.foot(column);
        rig.files_over(stray, at);
        assert_eq!(rig.mark(), Some((list.to_owned(), None)));
        rig.let_go(at);
        rig.until("lands in the column's folder", |_| folder.join(&name).exists());
    }
}

/// Files let go on the preview or beside the last column stay where they are.
#[test]
fn the_preview_and_the_space_beside_the_columns_take_nothing() {
    let mut rig = Rig::library(folders);
    let from = rig.stray("far.txt").paths()[0].clone();
    let (row, last) = (rig.bounds("columns"), rig.bounds("column-box-1"));
    let end = (last.origin.x + last.size.width, row.origin.x + row.size.width);
    assert!(end.1 - end.0 > 100., "there is space beside the last column");
    let beside = ((end.0 + end.1) / 2., row.origin.y + 100.);
    rig.files_over(vec![from.clone()], beside);
    assert_eq!(rig.mark(), None);
    rig.let_go(beside);
    rig.nothing_lands(&from);

    let mut rig = deep_file();
    let from = rig.stray("far.txt").paths()[0].clone();
    let preview = rig.middle("column-preview");
    rig.files_over(vec![from.clone()], preview);
    assert_eq!(rig.mark(), None);
    rig.let_go(preview);
    rig.nothing_lands(&from);
    assert!(!rig.home.join("Library/Album/One/Deep/Deeper/far.txt").exists());
}

impl Rig {
    fn go_to(&mut self, dir: &Path) {
        let window = self.window;
        self.with_app(|app| app.dispatch_action(window, &GoTo(dir.to_path_buf())));
    }

    /// Files over `at` are outlined nowhere, and let go there stay where they are.
    fn refused(&mut self, from: &Path, at: (f32, f32), what: &str) {
        self.files_over(vec![from.to_path_buf()], at);
        assert_eq!(self.mark(), None, "{what}");
        self.let_go(at);
        self.nothing_lands(from);
    }
}

/// Files dropped on a trash are trashed, in whichever column it shows and whichever is the active
/// one. The folders in it are no place to put files, nor are the trash's own.
#[test]
fn a_trash_takes_files_on_its_list_and_not_in_its_folders() {
    let mut rig = Rig::library(folders);
    let home_trash = rig.home.join(".local/share/Trash");
    let usb = rig.home.join("Library/.Trash-1000");
    for (n, trash) in [home_trash.clone(), usb].into_iter().enumerate() {
        let files = trash.join("files");
        fs::create_dir_all(files.join("Old/Older")).unwrap();
        fs::create_dir_all(trash.join("info")).unwrap();

        // The folder inside is the active column, the list of the trash the one before it.
        rig.go_to(&files);
        rig.with_tab(|t, cx| t.select_names(&["Old"], cx));
        let inside = rig.foot("column-next");
        let folder = rig.row("files-columns", "Old");
        let from = rig.stray(&format!("far-{n}.txt")).paths()[0].clone();
        rig.refused(&from, inside, "a trashed folder's column");
        rig.refused(&from, folder, "a trashed folder's row");
        let list = rig.foot("files-columns");
        let own = rig.home.join(".local/share/Trash/files/Old");
        rig.refused(&own, list, "what is in a trash already");
        rig.key("right");
        assert_eq!(rig.location(), Location::Dir(files.join("Old")));
        rig.refused(&from, rig.foot("files-columns"), "the active column");

        let at = (0..9)
            .map(|i| format!("column-{i}"))
            .rfind(|id| rig.node(id).is_some())
            .map(|id| rig.foot(&id))
            .expect("the trash's column");
        rig.files_over(vec![from.clone()], at);
        assert!(rig.mark().is_some(), "the trash's own column");
        rig.let_go(at);
        let info = home_trash.join(format!("info/far-{n}.txt.trashinfo"));
        rig.until("it is trashed, with a record", |_| !from.exists() && info.exists());
    }
}

/// The folders in the path take files, each outlined. One that is dragged, or in a dragged folder,
/// neither takes them nor opens.
#[test]
fn a_folder_in_the_path_takes_files_but_not_itself() {
    let mut rig = Rig::library(folders);
    let library = rig.home.join("Library");
    rig.with_tab(|t, cx| t.set_view(View::List, cx));
    let window = rig.window;
    rig.with_app(|app| app.dispatch_action(window, &GoTo(library.join("Album"))));
    let crumb =
        (0..9).rev().map(|i| format!("crumb-drop-{i}")).find(|id| rig.node(id).is_some()).expect("the folders above");
    let at = rig.middle(&crumb);
    rig.files_over(vec![library.clone()], at);
    assert_eq!(rig.mark(), None);
    rig.rest();
    assert_eq!(rig.location(), Location::Dir(library.join("Album")), "the dragged folder does not open");
    rig.let_go(at);
    rig.nothing_lands(&library);

    let stray = rig.stray("far.txt").paths().to_vec();
    rig.files_over(stray, at);
    assert_eq!(rig.mark(), Some((crumb, None)));
    rig.let_go(at);
    rig.until("lands in Library", |_| library.join("far.txt").exists());
}

/// A tab takes files for the folder it shows, the strip beside the tabs none.
#[test]
fn a_tab_takes_files_for_its_folder_but_not_that_folder() {
    let mut rig = Rig::library(folders);
    let library = rig.home.join("Library");
    let window = rig.window;
    rig.with_app(|app| app.dispatch_action(window, &OpenPlaceInNewTab(Location::Dir(library.join("Zine")))));
    let strip = rig.bounds("tabs");
    let from = rig.stray("far.txt").paths()[0].clone();
    let y = strip.origin.y + strip.size.height / 2.;
    let mut tabs = std::collections::BTreeMap::new();
    let steps = (strip.size.width / 8.) as usize;
    for x in (1..steps).map(|i| strip.origin.x + 8. * i as f32) {
        rig.files_over(vec![from.clone()], (x, y));
        if let Some((_, Some(tab))) = rig.mark() {
            tabs.entry(tab).or_insert(x + 16.);
        }
    }
    let zine = (*tabs.get(&1).expect("the second tab is outlined"), y);
    assert_eq!(tabs.len(), 2);
    rig.files_over(vec![library.join("Zine")], zine);
    assert_eq!(rig.mark(), None);
    rig.let_go(zine);
    rig.nothing_lands(&library.join("Zine"));

    rig.files_over(vec![from.clone()], zine);
    assert_eq!(rig.mark(), Some(("tabs".to_owned(), Some(1))));
    rig.let_go(zine);
    rig.until("lands in Zine", |_| library.join("Zine/far.txt").exists());
}

/// Search results are in no one folder: only the folders among them take files.
#[test]
fn the_space_beside_search_results_takes_nothing() {
    let mut rig = Rig::library(folders);
    let library = rig.home.join("Library");
    let from = rig.stray("far.txt").paths()[0].clone();
    rig.search("Zine");
    let table = rig.foot("results-table");
    rig.files_over(vec![from.clone()], table);
    assert_eq!(rig.mark(), None);
    rig.let_go(table);
    rig.nothing_lands(&from);

    let zine = rig.row("results-table", "Zine");
    rig.files_over(vec![from], zine);
    assert_eq!(rig.mark(), Some(("results-table".to_owned(), Some(0))));
    rig.let_go(zine);
    rig.until("lands in Zine", |_| library.join("Zine/far.txt").exists());
}

impl Rig {
    /// The middle of each row of the sidebar that is outlined for `carried`, by its place there.
    fn places_for(&mut self, carried: &Path) -> std::collections::BTreeMap<usize, (f32, f32)> {
        let places = self.node("places").expect("the sidebar");
        let rows = places.children.iter().flat_map(SemanticNode::iter).filter_map(|n| n.bounds);
        let rows: Vec<_> =
            rows.map(|at| (at.origin.x + at.size.width / 2., at.origin.y + at.size.height / 2.)).collect();
        let was = self.location();
        let (host, handle) = (&self.host, self.host.window_handle(self.window).unwrap());
        let mut outlined = std::collections::BTreeMap::new();
        // One frame for each, and no other: on a slow machine a second is a rest, which opens the place.
        undrawn(&mut self.cx, |cx| {
            for at in rows {
                for event in over(vec![carried.to_path_buf()], at) {
                    let _ = handle.update(cx, |_, window, cx| window.dispatch_event(event, cx));
                }
                host.pump(cx);
                host.draw(cx);
                if let Some((_, Some(row))) = host.backend().drop_mark() {
                    outlined.insert(row, at);
                }
            }
            let exited = PlatformInput::FileDrop(gpui::FileDropEvent::Exited);
            let _ = handle.update(cx, |_, window, cx| window.dispatch_event(exited, cx));
        });
        self.frames(1);
        // That one frame can be as long as a rest too.
        if self.location() != was {
            let Location::Dir(dir) = was else { panic!("a place opened over {was:?}") };
            self.go_to(&dir);
            self.settle();
        }
        outlined
    }

    fn bookmarks(&self) -> Vec<String> {
        self.host.read(|app| {
            let sidebar = self.root.read(app).sidebar().read(app);
            sidebar.bookmarks().iter().map(|b| b.label.clone()).collect()
        })
    }
}

/// Places take files, each outlined. Recent is no folder, and a dragged folder neither takes itself
/// nor opens.
#[test]
fn a_place_takes_files_but_not_itself() {
    let mut rig = Rig::library(folders);
    let holiday = rig.home.join("Pictures/Holiday");
    let from = rig.stray("far.txt").paths()[0].clone();
    let all = rig.places_for(&from);
    let without = rig.places_for(&holiday);
    let (row, at) = all.iter().find(|(row, _)| !without.contains_key(row)).map(|(row, at)| (*row, *at)).unwrap();
    assert_eq!(without.len() + 1, all.len(), "Holiday takes all of these but itself: {all:?} {without:?}");
    let folders_above = all.range(..row).count();
    assert_eq!(folders_above, 9, "Home, the Trash, six places and a bookmark, but not Recent");

    let here = rig.location();
    rig.files_over(vec![holiday.clone()], at);
    rig.rest();
    assert_eq!(rig.location(), here, "the dragged folder does not open");
    rig.let_go(at);
    rig.nothing_lands(&holiday);

    rig.files_over(vec![from], at);
    rig.let_go(at);
    rig.until("lands in Holiday", |_| holiday.join("far.txt").exists());
}

/// A folder let go between bookmarks becomes one right there, and files beside it are left out.
/// Between the other places nothing takes it.
#[test]
fn a_folder_between_bookmarks_becomes_one_there() {
    let mut rig = Rig::library(folders);
    let library = rig.home.join("Library");
    let from = rig.stray("far.txt").paths()[0].clone();
    let rows: Vec<(f32, f32)> = rig.places_for(&from).into_values().collect();
    assert_eq!(rig.bookmarks(), ["trove", "Holiday"]);
    let between = |a: (f32, f32), b: (f32, f32)| (a.0, (a.1 + b.1) / 2.);

    let places = between(rows[5], rows[6]);
    rig.files_over(vec![library.join("Zine")], places);
    assert_eq!(rig.mark(), None);
    rig.let_go(places);
    rig.nothing_lands(&library.join("Zine"));
    assert_eq!(rig.bookmarks(), ["trove", "Holiday"]);

    let slot = between(rows[8], rows[9]);
    rig.files_over(vec![library.join("Zine"), from.clone()], slot);
    rig.let_go(slot);
    rig.until("Zine is a bookmark", |r| r.bookmarks() == ["trove", "Zine", "Holiday"]);
    assert_eq!(rig.notices(), ["1 item was left out of the drop"]);
    assert!(from.exists() && library.join("Zine").exists());
}

/// Without bookmarks the first one goes where their section will be, below the places.
#[test]
fn the_first_bookmark_goes_below_the_places() {
    let mut rig = Rig::library(folders);
    let library = rig.home.join("Library");
    let from = rig.stray("far.txt").paths()[0].clone();
    let sidebar = rig.host.read(|app| rig.root.read(app).sidebar().clone());
    let gone = [rig.home.join("Projects/trove"), rig.home.join("Pictures/Holiday")];
    rig.with_app(|app| sidebar.update(app, |s, cx| gone.iter().for_each(|path| s.remove_bookmark(path, cx))));
    assert!(rig.bookmarks().is_empty());
    let rows: Vec<(f32, f32)> = rig.places_for(&from).into_values().collect();
    let half = (rows[7].1 - rows[6].1) / 2.;
    let edges = rows[..8].iter().map(|row| (row.0, row.1 + half - 2.));
    for (i, at) in edges.enumerate() {
        rig.files_over(vec![library.join("Zine")], at);
        rig.let_go(at);
        rig.frames(3);
        rig.with_app(trove::ops::run_deferred);
        if i < 7 {
            assert!(rig.bookmarks().is_empty(), "under place {i}");
        }
    }
    rig.until("Zine is a bookmark", |r| r.bookmarks() == ["Zine"]);
}

/// What a drop could not bring is said, with how many, whether the files were known before the
/// release or came after it.
#[test]
fn a_drop_says_how_many_it_left_out() {
    let mut rig = Rig::library(folders);
    let library = rig.home.join("Library");
    let at = rig.row("files-columns", "Zine");
    let known = rig.stray("known.txt").paths().to_vec();
    rig.file_drop(gpui::FileDropEvent::LeftOut(1));
    rig.files_over(known, at);
    rig.let_go(at);
    rig.until("lands in Zine", |_| library.join("Zine/known.txt").exists());
    assert_eq!(rig.notices(), ["1 item was left out of the drop"]);

    let later = rig.stray("later.txt");
    rig.hold(point_at(at), gpui::Modifiers::none());
    rig.file_drop(gpui::FileDropEvent::LeftOut(3));
    rig.file_drop(gpui::FileDropEvent::Arrived(Some(later)));
    rig.until("lands in Zine", |_| library.join("Zine/later.txt").exists());
    assert_eq!(rig.notices()[1..], ["3 items were left out of the drop"]);

    rig.file_drop(gpui::FileDropEvent::LeftOut(2));
    rig.files_over(Vec::new(), at);
    rig.let_go(at);
    rig.until("a drop of nothing else says so too", |r| r.notices().len() == 3);
    assert_eq!(rig.notices()[2], "2 items were left out of the drop");
}

/// Two folders alike down to the names in them, for a window that goes from one to the other.
fn twins(library: &Path) {
    for twin in ["Left", "Right"] {
        fs::create_dir_all(library.join(twin).join("Mid/Deep/End")).unwrap();
    }
}

/// A file let go on a row in the moment the tab goes from a folder of the one twin to the same of the
/// other, while the screen still shows the first, never lands in the second's row of that name.
fn stays_out_of_its_namesake(view: View, row: impl Fn(&mut Rig) -> (f32, f32)) {
    let mut rig = Rig::library(twins);
    let library = rig.home.join("Library");
    rig.with_tab(|t, cx| t.set_view(view, cx));
    rig.go_to(&library.join("Left/Mid"));
    rig.with_tab(|t, cx| t.select_names(&["Deep"], cx));
    let at = row(&mut rig);
    let from = rig.stray("far.txt").paths()[0].clone();
    rig.files_over(vec![from.clone()], at);
    assert!(matches!(rig.mark(), Some((_, Some(_)))), "{view:?}: a row is outlined at {at:?}");
    let to = library.join("Right/Mid");
    let (host, root, window) = (&rig.host, &rig.root, rig.window);
    let handle = host.window_handle(window).unwrap();
    undrawn(&mut rig.cx, |cx| {
        host.update(cx, |app| {
            app.dispatch_action(window, &GoTo(to.clone()));
            app.frame();
            let tab = root.read(app).active_tab().clone();
            assert_eq!(tab.read(app).location(), &Location::Dir(to));
            tab.update(app, |t, cx| {
                t.select_names(&["Deep"], cx);
                t.drain(WAIT, cx);
                t.drain_extras(WAIT, cx);
            });
            app.frame();
        });
        let release = PlatformInput::FileDrop(gpui::FileDropEvent::Submit { position: point_at(at) });
        let _ = handle.update(cx, |_, window, cx| window.dispatch_event(release, cx));
    });
    rig.frames(3);
    rig.with_app(trove::ops::run_deferred);
    rig.settle();
    let stray = |dir: &Path| fs::read_dir(dir).unwrap().any(|e| e.unwrap().file_name() == "far.txt");
    let right = ["Right", "Right/Mid", "Right/Mid/Deep", "Right/Mid/Deep/End"].map(|dir| library.join(dir));
    assert!(!right.iter().any(|dir| stray(dir)), "{view:?}: dropped at {at:?} on the folder that came");
}

#[test]
fn a_drop_on_a_row_of_the_list_never_goes_to_its_namesake() {
    stays_out_of_its_namesake(View::List, |rig| rig.row("files-table", "Deep"));
}

#[test]
fn a_drop_on_a_tile_never_goes_to_its_namesake() {
    stays_out_of_its_namesake(View::Grid, |rig| rig.row("files-grid", "Deep"));
}

#[test]
fn a_drop_on_a_row_of_the_column_never_goes_to_its_namesake() {
    stays_out_of_its_namesake(View::Columns, |rig| rig.row("files-columns", "Deep"));
}

#[test]
fn a_drop_on_a_row_of_the_next_column_never_goes_to_its_namesake() {
    stays_out_of_its_namesake(View::Columns, |rig| rig.row("column-next", "End"));
}

#[test]
fn a_drop_on_a_row_of_an_earlier_column_never_goes_to_its_namesake() {
    stays_out_of_its_namesake(View::Columns, |rig| {
        let before = rig.tab(|t| t.column_view().ancestors().len()) - 1;
        rig.row(&format!("column-{before}"), "Mid")
    });
}

/// Control over a trash moves all the same, and what the other app lets only be copied stays.
#[test]
fn a_trash_moves_with_control_held_and_leaves_what_may_only_be_copied() {
    let mut rig = Rig::library(folders);
    let trash = rig.home.join(".local/share/Trash");
    fs::create_dir_all(trash.join("files")).unwrap();
    fs::create_dir_all(trash.join("info")).unwrap();
    rig.with_tab(|t, cx| t.set_view(View::List, cx));
    let own = rig.home.join("Library/own.txt");
    fs::write(&own, "own").unwrap();
    rig.with_tab(|t, cx| t.reload(cx));
    let old = trash.join("files/old.txt");
    let (all, others) = (rig.places_for(&rig.home.join("todo.txt")), rig.places_for(&old));
    let bin = all.iter().find(|(row, _)| !others.contains_key(row)).map(|(_, at)| *at).expect("the Trash");
    let from = rig.row("files-table", "own.txt");
    let control = gpui::Modifiers::control();
    let button = gpui::MouseButton::Left;
    let down = gpui::MouseDownEvent { button, position: point_at(from), click_count: 1, ..Default::default() };
    rig.input(PlatformInput::MouseDown(down));
    rig.drag_to((from.0 + 12., from.1));
    let position = point_at(bin);
    let over = gpui::MouseMoveEvent { position, pressed_button: Some(button), modifiers: control };
    let up = gpui::MouseUpEvent { button, position, click_count: 1, modifiers: control };
    rig.inputs([PlatformInput::MouseMove(over), PlatformInput::MouseUp(up)]);
    rig.until("trashed", |_| !own.exists() && trash.join("files/own.txt").exists());

    let far = rig.stray("far.txt").paths()[0].clone();
    rig.files_over(vec![far.clone()], bin);
    rig.file_drop(gpui::FileDropEvent::Modifiers(control));
    rig.let_go(bin);
    rig.frames(3);
    rig.with_app(trove::ops::run_deferred);
    rig.settle();
    assert!(far.exists() && !trash.join("files/far.txt").exists());
    let said = rig.notices();
    assert!(said.iter().any(|n| n.contains("only lets these files be copied")), "{said:?}");
}

/// How a drag can end with no drop that the window hears of.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum End {
    /// The platform takes it as it leaves the window, and it is let go out there.
    Leaves,
    /// The platform does not take it, and nobody tells of the release.
    Refused,
    FocusLost,
    Escape,
    Menu,
}

const ENDS: [End; 5] = [End::Leaves, End::Refused, End::FocusLost, End::Escape, End::Menu];

struct Other;

impl Render for Other {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div().id("other").size_full()
    }
}

fn button_down(button: gpui::MouseButton, at: (f32, f32)) -> PlatformInput {
    PlatformInput::MouseDown(gpui::MouseDownEvent {
        button,
        position: point_at(at),
        click_count: 1,
        ..Default::default()
    })
}

fn button_up(button: gpui::MouseButton, at: (f32, f32)) -> PlatformInput {
    PlatformInput::MouseUp(gpui::MouseUpEvent { button, position: point_at(at), click_count: 1, ..Default::default() })
}

const LEFT: gpui::MouseButton = gpui::MouseButton::Left;

impl Rig {
    /// `Library` with a file `Aria.txt` beside its folders, and another window that can take the focus.
    fn beside_another() -> (Self, WindowId) {
        let mut rig = Self::library(|library| {
            spring_folders(library);
            fs::write(library.join("Aria.txt"), "file").unwrap();
        });
        let options = WindowOptions::main("other").size(size(px(300.), px(200.)));
        let other = rig.with_app(|app| app.open_window(options, |_, cx| cx.new(|_| Other)).id());
        rig.activate(other);
        rig.activate(rig.window);
        (rig, other)
    }

    fn activate(&mut self, window: WindowId) {
        let handle = self.host.window_handle(window).unwrap();
        self.cx.update(|cx| {
            let _ = handle.update(cx, |_, window, _| window.activate_window());
        });
        self.frames(2);
    }

    fn is_dragging(&self) -> bool {
        self.host.read(|app| app.is_dragging())
    }

    fn menu_open(&self) -> bool {
        self.host.backend().menu_open(self.window)
    }

    /// Ends the drag that is over `at` without a drop in the window.
    fn abandon(&mut self, end: End, at: (f32, f32), other: WindowId) {
        let outside = (-20., at.1);
        match end {
            End::Leaves => {
                let handle = self.host.window_handle(self.window).unwrap();
                let position = point_at(outside);
                let leaves = gpui::MouseMoveEvent { position, pressed_button: Some(LEFT), ..Default::default() };
                // The test platform takes no drag itself. What it answers is read as the update ends.
                let taken = self.cx.update(|cx| {
                    let leave = |_: gpui::AnyView, window: &mut gpui::Window, cx: &mut gpui::App| {
                        window.dispatch_event(PlatformInput::MouseMove(leaves), cx);
                        cx.stop_active_drag(window)
                    };
                    handle.update(cx, leave).unwrap()
                });
                assert!(taken, "the platform is asked");
                self.frames(1);
                self.file_drop(gpui::FileDropEvent::Ended);
            }
            End::Refused => self.drag_to(outside),
            End::FocusLost => {
                self.activate(other);
                self.activate(self.window);
            }
            End::Escape => self.send_key("escape"),
            End::Menu => {
                let right = gpui::MouseButton::Right;
                self.inputs([button_down(right, at), button_up(right, at)]);
                self.until("the menu opens", Self::menu_open);
                assert!(!self.is_dragging());
                self.send_key("escape");
                assert!(!self.menu_open());
            }
        }
        self.frames(2);
        assert_eq!(self.is_dragging(), end == End::Refused, "{end:?}");
    }

    /// Holds the drag of a row at `at` until the folder there has opened by `done`.
    fn rest_until(&mut self, at: (f32, f32), done: impl Fn(&Self) -> bool) {
        let deadline = std::time::Instant::now() + WAIT;
        let mut nudge = std::time::Instant::now() + NUDGE;
        while !done(self) {
            let now = std::time::Instant::now();
            assert!(now < deadline, "the folder opens");
            if now > nudge {
                nudge = now + NUDGE;
                self.drag_to((at.0 - 40., at.1));
                self.drag_to(at);
            }
            self.frames(1);
        }
    }

    /// A click with a hand that slips by `slip`.
    fn click(&mut self, at: (f32, f32), slip: f32) {
        let to = (at.0 + slip, at.1);
        self.input(button_down(LEFT, at));
        self.drag_to(to);
        self.input(button_up(LEFT, to));
        assert!(!self.is_dragging());
    }
}

/// Drags `Aria.txt` of the list that `open` shows over `onto`, which `opens` or not, and ends that
/// without a drop. No click after it moves the file. The next drag does.
fn a_click_after_a_lost_drag_moves_nothing(
    opens: bool,
    open: impl Fn(&mut Rig, &Path) -> &'static str,
    onto: impl Fn(&mut Rig, &str) -> (f32, f32),
) {
    let (mut rig, other) = Rig::beside_another();
    let library = rig.home.join("Library");
    let file = library.join("Aria.txt");
    let list = open(&mut rig, &library);
    let at = onto(&mut rig, list);
    let start = |rig: &mut Rig| {
        rig.go_to(&library);
        let list = open(rig, &library);
        (rig.row(list, "Aria.txt"), rig.row(list, "Aria"))
    };
    let shown = |rig: &Rig| rig.tab(|t| (t.location().clone(), t.selected_names()));
    for end in ENDS {
        let (from, _) = start(&mut rig);
        rig.input(button_down(LEFT, from));
        rig.drag_to((from.0 + 12., from.1));
        rig.drag_to((from.0 + 14., from.1));
        let before = shown(&rig);
        rig.drag_to(at);
        assert!(rig.is_dragging(), "{end:?}");
        if opens {
            rig.rest_until(at, |r| shown(r) != before);
            assert!(rig.is_dragging(), "{end:?}");
        }
        rig.abandon(end, at, other);
        rig.click(at, 1.);
        let foot = rig.foot("files-body");
        rig.click(foot, 1.);
        rig.with_app(trove::ops::run_deferred);
        assert!(file.exists(), "{end:?}");
    }
    rig.nothing_lands(&file);
    let (from, folder) = start(&mut rig);
    rig.drag(from, folder, "Aria/Aria.txt");
}

fn onto_aria(rig: &mut Rig, list: &str) -> (f32, f32) {
    rig.row(list, "Aria")
}

fn onto_a_place(rig: &mut Rig, _: &str) -> (f32, f32) {
    rig.row("places", "Holiday")
}

fn open_list(rig: &mut Rig, _: &Path) -> &'static str {
    rig.with_tab(|t, cx| t.set_view(View::List, cx));
    "files-table"
}

fn open_grid(rig: &mut Rig, _: &Path) -> &'static str {
    rig.with_tab(|t, cx| t.set_view(View::Grid, cx));
    "files-grid"
}

fn open_column(rig: &mut Rig, _: &Path) -> &'static str {
    rig.with_tab(|t, cx| t.select_names(&["Album"], cx));
    "files-columns"
}

fn open_next_column(rig: &mut Rig, library: &Path) -> &'static str {
    rig.go_to(library.parent().unwrap());
    rig.with_tab(|t, cx| t.select_names(&["Library"], cx));
    "column-next"
}

fn open_results(rig: &mut Rig, library: &Path) -> &'static str {
    open_list(rig, library);
    rig.search("Aria");
    "results-table"
}

macro_rules! a_click_after_a_lost_drag_moves_nothing {
    ($($view:ident: $open:ident, $onto:ident;)*) => {
        mod a_click_after_a_lost_drag_moves_nothing {
            $(mod $view {
                use super::super::*;

                #[test]
                fn over_a_folder() {
                    a_click_after_a_lost_drag_moves_nothing(false, $open, $onto);
                }

                #[test]
                fn over_a_folder_that_opened() {
                    a_click_after_a_lost_drag_moves_nothing(true, $open, $onto);
                }
            })*
        }
    };
}

a_click_after_a_lost_drag_moves_nothing! {
    list: open_list, onto_aria;
    grid: open_grid, onto_aria;
    column: open_column, onto_aria;
    next_column: open_next_column, onto_aria;
    results: open_results, onto_aria;
    sidebar: open_list, onto_a_place;
}

/// A row held, not yet moved far enough to drag, as the window loses the focus: the press is over, and
/// neither what is left of it nor a click after it moves the row.
#[test]
fn a_row_held_as_the_focus_goes_is_not_dragged_later() {
    for (view, list) in [(View::List, "files-table"), (View::Grid, "files-grid"), (View::Columns, "files-columns")] {
        let (mut rig, other) = Rig::beside_another();
        rig.with_tab(|t, cx| t.set_view(view, cx));
        let file = rig.home.join("Library/Aria.txt");
        for clicks in [false, true] {
            let (from, album) = (rig.row(list, "Aria.txt"), rig.row(list, "Album"));
            rig.input(button_down(LEFT, from));
            rig.drag_to((from.0 + 1., from.1));
            rig.activate(other);
            rig.activate(rig.window);
            if clicks {
                rig.click(album, 15.);
            } else {
                rig.drag_to((album.0 - 15., album.1));
                rig.drag_to(album);
                assert!(!rig.is_dragging(), "{view:?}");
                rig.input(button_up(LEFT, album));
            }
            rig.nothing_lands(&file);
        }
        let (from, album) = (rig.row(list, "Aria.txt"), rig.row(list, "Album"));
        rig.drag(from, album, "Album/Aria.txt");
    }
}
