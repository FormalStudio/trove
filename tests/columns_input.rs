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
use trove::actions::GoTo;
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
        let keystroke = Keystroke::parse(key).unwrap();
        let handle = self.host.window_handle(self.window).unwrap();
        self.cx.update(|cx| {
            let event = KeyDownEvent { keystroke, is_held: false, prefer_character_input: false };
            let _ = handle.update(cx, |_, window, cx| window.dispatch_event(PlatformInput::KeyDown(event), cx));
        });
        self.frames(1);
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

    /// Drags what is at `from` onto `to` and waits for `lands` to be there.
    fn drag(&mut self, from: (f32, f32), to: (f32, f32), lands: &str) {
        let at = |t: f32| gpui::point(gpui::px(from.0 + (to.0 - from.0) * t), gpui::px(from.1 + (to.1 - from.1) * t));
        let button = gpui::MouseButton::Left;
        let down = gpui::MouseDownEvent { button, position: at(0.), click_count: 1, ..Default::default() };
        let moves = (1..=8).map(|i| {
            let position = at(i as f32 / 8.);
            PlatformInput::MouseMove(gpui::MouseMoveEvent {
                position,
                pressed_button: Some(button),
                ..Default::default()
            })
        });
        let up = gpui::MouseUpEvent { button, position: at(1.), click_count: 1, ..Default::default() };
        let events = [PlatformInput::MouseDown(down)].into_iter().chain(moves).chain([PlatformInput::MouseUp(up)]);
        events.for_each(|event| self.input(event));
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
    let menu = |rig: &Rig| {
        fn any(node: &SemanticNode) -> bool {
            node.role == Role::Menu || node.children.iter().any(any)
        }
        any(&rig.host.read(|app| app.semantic_window(rig.window)).unwrap().root)
    };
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

impl Rig {
    fn file_drop(&mut self, event: gpui::FileDropEvent) {
        self.input(PlatformInput::FileDrop(event));
    }

    fn input(&mut self, event: PlatformInput) {
        let handle = self.host.window_handle(self.window).unwrap();
        self.cx.update(|cx| {
            let _ = handle.update(cx, |_, window, cx| window.dispatch_event(event, cx));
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
        rig.file_drop(gpui::FileDropEvent::Held { position, modifiers });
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
        rig.file_drop(gpui::FileDropEvent::Pending { position });
        let opened = rig.selected();
        if name != "Deepest" {
            rig.until("the folder opens", |r| r.selected() == [name] && r.selected() != opened);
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
/// there, the files land in the folder now under the pointer, as in Files.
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
    rig.file_drop(gpui::FileDropEvent::Submit { position });
    let landed = library.join("Alpha/A1/far.txt");
    rig.until("lands in the row under the pointer", |_| landed.exists());
}

/// The drop comes after the window went to a folder and before that folder's list has a place in
/// it: it goes there, and the keys held still count.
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
    rig.cx.update(|cx| {
        // In one go: the window lays the new list out as soon as this returns.
        host.update(cx, |app| {
            app.dispatch_action(window, &GoTo(library.join("Album")));
            app.frame();
            app.drag_released(window, Point { x: at.0, y: at.1 });
        });
    });
    let landed = library.join("Album/far.txt");
    rig.until("lands in the folder opened", |_| landed.exists());
    assert!(from.exists(), "a copy leaves the other app's file");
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
        rig.file_drop(gpui::FileDropEvent::Held { position, modifiers: gpui::Modifiers::none() });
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
