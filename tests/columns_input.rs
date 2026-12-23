#![cfg(target_os = "linux")]
#![allow(clippy::expect_used, clippy::unwrap_used)]

//! Tier 2: the columns view under real key events on the GPUI presenter, drawn headless. Which
//! column holds the keys and how far the row is scrolled exist only there: `TestBackend` moves
//! no selection for Down and scrolls no row.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use nd::core::{Rect, WindowId};
use nd::prelude::*;
use nd::test::SemanticNode;
use nd_backend_gpui::GpuiHost;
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

    fn key(&mut self, key: &'static str) {
        let keystroke = Keystroke::parse(key).unwrap();
        let handle = self.host.window_handle(self.window).unwrap();
        self.cx.update(|cx| {
            let event = KeyDownEvent { keystroke, is_held: false, prefer_character_input: false };
            let _ = handle.update(cx, |_, window, cx| window.dispatch_event(PlatformInput::KeyDown(event), cx));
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
    assert!(rig.with_app(|app| app.scroll_into_view(window, "column-box-0")));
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
    rig.toggle_preview();
    let window = rig.window;
    assert!(rig.with_app(|app| app.scroll_into_view(window, "column-box-0")));
    assert_eq!(rig.left("column-box-0"), 0.);
    rig.toggle_preview();
    assert_eq!(rig.left("column-box-0"), 0.);
    rig.toggle_preview();
    rig.assert_shows("column-preview");
}

#[test]
fn in_a_narrow_window_the_button_still_works_the_column() {
    let mut rig = deep_file();
    rig.resize(520.);
    rig.toggle_preview();
    rig.assert_shows("column-preview");
    assert!(!rig.host.read(|app| rig.root.read(app).quicklook().read(app).is_open()), "no Quick Look in its place");
}
