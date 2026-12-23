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
use nd::core::{Rect, WindowId};
use nd::prelude::*;
use nd::test::{Role, SemanticNode};
use nd_backend_gpui::{GpuiBackend, GpuiChrome, GpuiHost};
use nd_gpui::gpui::{self, HeadlessAppContext, KeyDownEvent, Keystroke, PlatformInput};
use trove::{Location, Root, Start, Tab, View};

const WIDTH: f32 = 1200.;
const WAIT: Duration = Duration::from_secs(5);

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
                let options = WindowOptions::main("main").size(size(px(WIDTH), px(700.)));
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
