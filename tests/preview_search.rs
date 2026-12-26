#![allow(clippy::expect_used, clippy::unwrap_used)]

//! Tier 1: the preview pane, Quick Look, thumbnails, search results and the columns view on
//! `TestBackend`, over one copy of the demo fixture per process with real images and text
//! added under `look/`. Thumbnails land in the fixture's own cache, never `~/.cache`.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

use nd::components::PaneProps;
use nd::prelude::gpui::Keystroke;
use nd::prelude::*;
use nd::test::{Size, TestApp, TextProps, by_test_id, click};
use trove::actions::*;
use trove::keys::{ColumnsView, FocusResults, QuickLook, ShowInFolder};
use trove::{Location, Root, Scope, Tab, View};

const WAIT: Duration = Duration::from_secs(5);

/// The fixture's home, written once per process.
fn home() -> &'static Path {
    static HOME: OnceLock<PathBuf> = OnceLock::new();
    HOME.get_or_init(|| {
        let dir = tempfile::Builder::new().prefix("trove-ps").tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap().keep();
        let home = trove::demo_root_in(&dir);
        let look = home.join("look");
        fs::create_dir_all(look.join("sub")).unwrap();
        for (name, w, h, rgb) in [("photo.png", 64, 48, [200, 60, 40]), ("second.png", 32, 32, [40, 120, 220])] {
            image::RgbImage::from_pixel(w, h, image::Rgb(rgb)).save(look.join(name)).unwrap();
        }
        let pics = look.join("pics");
        fs::create_dir_all(&pics).unwrap();
        for (name, rgb) in [("a.png", [220, 180, 40]), ("b.png", [60, 170, 90]), ("c.png", [120, 80, 200])] {
            image::RgbImage::from_pixel(400, 300, image::Rgb(rgb)).save(pics.join(name)).unwrap();
        }
        let text: String = (1..=300).map(|n| format!("line {n}\n")).collect();
        fs::write(look.join("long.txt"), text).unwrap();
        // Enough of a film for a preview to know it for one.
        fs::write(look.join("film.mp4"), b"\0\0\0\x18ftypmp42\0\0\0\0mp42isom").unwrap();
        fs::write(look.join("report-final.txt"), "final\n").unwrap();
        fs::write(look.join("sub/report-draft.md"), "# draft\n").unwrap();
        fs::write(look.join("sub/notes.md"), "notes\n").unwrap();
        fs::write(home.join("report-home.txt"), "home\n").unwrap();
        home
    })
}

fn look() -> PathBuf {
    home().join("look")
}

struct Harness {
    cx: TestApp,
    window: WindowHandle<Root>,
}

impl Harness {
    fn at(dir: PathBuf) -> Self {
        let _ = home();
        let mut cx = TestApp::new();
        // The test's clock stands still, and a page on its way to its place with it.
        cx.set_reduce_motion(true);
        let window = cx.open_window(Size { width: 1400., height: 900. }, |window, cx| {
            trove::init(cx);
            cx.new(|cx| Root::new(trove::Start::Path(dir), window, cx))
        });
        let mut h = Self { cx, window };
        h.settle();
        h
    }

    fn root(&self) -> Entity<Root> {
        self.window.root().clone()
    }

    fn tab(&self) -> Entity<Tab> {
        self.root().read(&self.cx).active_tab().clone()
    }

    fn preview(&self) -> Entity<trove::Preview> {
        self.root().read(&self.cx).preview().clone()
    }

    fn quicklook(&self) -> Entity<trove::QuickLook> {
        self.root().read(&self.cx).quicklook().clone()
    }

    /// Everything the workers send, applied, with the observers and a frame run in between:
    /// the selection moves the preview, which then loads.
    fn settle(&mut self) {
        for _ in 0..4 {
            self.cx.run_until_idle();
            self.root().update(&mut self.cx, |r, cx| r.drain(WAIT, cx));
            self.tab().update(&mut self.cx, |t, cx| t.drain_extras(WAIT, cx));
            self.cx.run_until_idle();
            self.preview().update(&mut self.cx, |p, cx| p.drain(WAIT, cx));
            self.quicklook().update(&mut self.cx, |q, cx| q.drain(WAIT, cx));
            trove::drain_thumbnails(WAIT, &mut self.cx);
        }
        self.cx.run_until_idle();
    }

    fn act(&mut self, action: impl Action) {
        let id = self.window.id();
        self.cx.dispatch_action(id, &action);
        self.settle();
    }

    fn panel(&self) -> nd::core::WindowId {
        let others: Vec<_> = self.cx.window_ids().filter(|id| *id != self.window.id()).collect();
        assert_eq!(others.len(), 1);
        others[0]
    }

    fn key(&mut self, window: nd::core::WindowId, key: &'static str) {
        self.cx.dispatch_keystroke(window, &Keystroke::parse(key).unwrap());
        self.settle();
    }

    fn select(&mut self, names: &[&str]) {
        self.tab().update(&mut self.cx, |t, cx| t.select_names(names, cx));
        self.settle();
        assert_eq!(self.tab().read(&self.cx).selected_names(), names);
    }

    fn search(&mut self, text: &str) {
        self.act(FocusSearch);
        let window = self.window.id();
        let field = by_test_id(&mut self.cx, window, "search").expect("a search field");
        self.cx.emit(field.id, nd::components::TextChanged { text: text.into() });
        self.settle();
    }

    fn snapshot(&mut self) -> String {
        self.cx.run_until_idle();
        self.cx.semantic_tree().snapshot()
    }

    fn has(&mut self, test_id: &str) -> bool {
        let window = self.window.id();
        by_test_id(&mut self.cx, window, test_id).is_some()
    }

    /// Whether something with an id that starts with `id` is on screen, in any window.
    fn shows(&mut self, id: &str) -> bool {
        self.snapshot().contains(id)
    }

    fn title(&self) -> Option<String> {
        self.preview().read(&self.cx).title()
    }

    fn result_names(&self) -> Vec<String> {
        self.tab().read(&self.cx).results().names()
    }

    fn location(&self) -> Location {
        self.tab().read(&self.cx).location().clone()
    }
}

/// Whether the pane beside the files shows, and whether the columns' last column does.
fn previews(h: &mut Harness) -> (bool, bool) {
    let window = h.window.id();
    previews_in(h, window)
}

fn previews_in(h: &mut Harness, window: nd::core::WindowId) -> (bool, bool) {
    let pane = by_test_id(&mut h.cx, window, "nd-inspector").expect("the inspector").id;
    let props = h.cx.backend().props(pane).unwrap();
    let collapsed = props.downcast_ref::<PaneProps>().expect("a pane").collapsed;
    (!collapsed, by_test_id(&mut h.cx, window, "column-preview").is_some())
}

#[test]
fn preview_pane_follows_the_selection() {
    let mut h = Harness::at(look());
    assert!(!h.root().read(&h.cx).shows_preview(&h.cx));
    h.act(TogglePreview);
    assert!(h.root().read(&h.cx).shows_preview(&h.cx));
    assert_eq!(h.title().as_deref(), Some("look"), "nothing selected shows the folder");

    h.select(&["photo.png"]);
    assert_eq!(h.title().as_deref(), Some("photo.png"));
    assert!(h.shows("nd-preview-picture-"), "the picture itself");
    let tree = h.snapshot();
    assert!(tree.contains("64 \u{d7} 48"), "dimensions row in\n{tree}");
    assert!(tree.contains("PNG image") || tree.contains("Image"), "kind row in\n{tree}");

    h.select(&["long.txt"]);
    let tree = h.snapshot();
    assert!(tree.contains("line 1"), "the text's first line in\n{tree}");

    h.select(&["sub"]);
    assert!(h.snapshot().contains("Folder \u{b7} 2 items"), "{}", h.snapshot());

    h.select(&["photo.png", "second.png"]);
    assert_eq!(h.title().as_deref(), Some("2 items"));
    let total = h.preview().read(&h.cx).loaded().total;
    let want =
        fs::metadata(look().join("photo.png")).unwrap().len() + fs::metadata(look().join("second.png")).unwrap().len();
    assert_eq!(total, Some(want));
}

/// Settles until `text` is on screen, which a watch on a file has to bring.
fn comes(h: &mut Harness, text: &str) {
    for _ in 0..100 {
        h.settle();
        if h.shows(text) {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("no {text:?} in\n{}", h.snapshot());
}

#[test]
fn a_file_that_changes_on_disk_shows_again() {
    let dir = home().join("changes");
    fs::create_dir_all(&dir).unwrap();
    let file = dir.join("live.txt");
    fs::write(&file, "one\n").unwrap();
    let mut h = Harness::at(dir.clone());
    h.act(TogglePreview);
    h.select(&["live.txt"]);
    assert!(h.shows("one"));
    fs::write(&file, "two, longer\n").unwrap();
    comes(&mut h, "two, longer");
    // An editor that saves by putting a new file in its place.
    fs::write(dir.join(".live.tmp"), "three, and longer still\n").unwrap();
    fs::rename(dir.join(".live.tmp"), &file).unwrap();
    comes(&mut h, "three, and longer still");

    h.act(TogglePreview);
    h.act(QuickLook);
    fs::write(&file, "four, the longest one of them all\n").unwrap();
    comes(&mut h, "four, the longest");
    assert!(h.quicklook().read(&h.cx).loaded().app.is_some(), "the app to open it with stays known");
}

#[test]
fn one_preview_shows_and_keeps_its_state_across_views() {
    let mut h = Harness::at(look());
    h.select(&["photo.png"]);
    assert_eq!(previews(&mut h), (false, false), "the list starts without");
    h.act(ColumnsView);
    assert_eq!(previews(&mut h), (false, true), "the columns start with, as their last column");
    h.act(GridView);
    assert_eq!(previews(&mut h), (false, false), "until the button is pressed, each view keeps its own default");
    h.act(ColumnsView);
    h.select(&["photo.png"]);
    h.act(TogglePreview);
    assert_eq!(previews(&mut h), (false, false), "off, the columns end at the files");
    h.act(TogglePreview);
    assert_eq!(previews(&mut h), (false, true), "on, the last column is the only preview");
    h.act(ListView);
    h.select(&["photo.png"]);
    assert_eq!(previews(&mut h), (true, false), "the same state is the pane in the list");
    h.act(ColumnsView);
    h.select(&["photo.png"]);
    assert_eq!(previews(&mut h), (false, true), "{}", h.snapshot());
    h.act(TogglePreview);
    assert_eq!(previews(&mut h), (false, false));
    h.act(GridView);
    assert_eq!(previews(&mut h), (false, false), "off in the columns is off in the grid");
}

#[test]
fn a_film_plays_in_the_pane_and_the_column_and_only_when_asked() {
    let mut h = Harness::at(look());
    for in_columns in [false, true] {
        if in_columns {
            h.act(ColumnsView);
        } else {
            h.act(TogglePreview);
        }
        h.select(&["film.mp4"]);
        assert_eq!(previews(&mut h), (!in_columns, in_columns));
        let window = h.window.id();
        let film = by_test_id(&mut h.cx, window, "nd-preview-video");
        assert!(film.is_some(), "the player, in columns: {in_columns}\n{}", h.snapshot());
        let play = by_test_id(&mut h.cx, window, "nd-preview-play").expect("its controls");
        assert_eq!(play.name, "Play", "it waits to be asked");
    }
}

/// The card in `window` once the player gave up on a film, or without one where none came.
fn card(h: &mut Harness, window: nd::core::WindowId) -> String {
    if let Some(player) = by_test_id(&mut h.cx, window, "nd-preview-video") {
        h.cx.emit(player.id, nd::components::VideoFailed { error: "no decoder".into() });
        h.settle();
    }
    assert!(by_test_id(&mut h.cx, window, "nd-preview-plain").is_some(), "the card");
    nd::test::text(&mut h.cx, window)
}

#[test]
fn a_film_that_cannot_play_says_why() {
    const WHY: &str = "This kind of file isn\u{2019}t supported";
    let dir = home().join("films");
    fs::create_dir_all(&dir).unwrap();
    // One the player gives up on, and one that does not start like a film at all.
    let films = [("cut.mp4", &b"\0\0\0\x18ftypmp42\0\0\0\0mp42isom"[..]), ("junk.mp4", &b"\0\x01\x02\x03junk\xff"[..])];
    for (name, bytes) in films {
        fs::write(dir.join(name), bytes).unwrap();
    }
    for (name, _) in films {
        let mut h = Harness::at(dir.clone());
        let main = h.window.id();
        h.act(TogglePreview);
        h.select(&[name]);
        assert_eq!(card(&mut h, main).matches(WHY).count(), 1, "{name} in the pane\n{}", h.snapshot());
        h.act(QuickLook);
        let panel = h.panel();
        assert_eq!(card(&mut h, panel).matches(WHY).count(), 1, "{name} in Quick Look");
        // In a window whose pane never showed.
        let mut h = Harness::at(dir.clone());
        let main = h.window.id();
        h.act(ColumnsView);
        h.select(&[name]);
        assert_eq!(card(&mut h, main).matches(WHY).count(), 1, "{name} in the column\n{}", h.snapshot());
    }
}

/// New window, as the window the keys are in opens it.
fn new_window(h: &mut Harness) -> nd::core::WindowId {
    let before: Vec<_> = h.cx.window_ids().collect();
    h.act(trove::app_menu::NewWindow);
    h.cx.window_ids().find(|w| !before.contains(w)).expect("a new window")
}

#[test]
fn a_new_window_takes_the_preview_button_over() {
    let mut h = Harness::at(look());
    let unset = new_window(&mut h);
    assert_eq!(previews_in(&mut h, unset), (false, false), "no choice yet");
    h.act(TogglePreview);
    let on = new_window(&mut h);
    assert_eq!(previews_in(&mut h, on), (true, false), "on in the window it came from");
    h.act(TogglePreview);
    let off = new_window(&mut h);
    assert_eq!(previews_in(&mut h, off), (false, false));
    h.cx.dispatch_action(off, &ColumnsView);
    h.settle();
    let checked = h.cx.semantic_window(off).expect("the window");
    assert!(!format!("{checked:?}").contains("column-preview"), "off holds in the columns too");
}

#[test]
fn results_over_the_columns_keep_the_preview_in_the_last_column() {
    let mut h = Harness::at(look());
    h.act(ColumnsView);
    h.search("draft");
    h.act(FocusResults);
    assert_eq!(previews(&mut h), (false, true), "{}", h.snapshot());
    assert!(h.snapshot().contains("Where"), "a result's preview says where it is");
    h.act(TogglePreview);
    assert_eq!(previews(&mut h), (false, false));
}

#[test]
fn results_too_narrow_for_the_preview_hand_its_button_to_quick_look() {
    let mut h = Harness::at(look());
    let window = h.window.id();
    let sidebar = h.root().read(&h.cx).widths().0;
    h.act(ColumnsView);
    for room in [440., 639.] {
        h.cx.resize_window(window, Size { width: sidebar + room, height: 700. });
        h.settle();
        h.select(&["photo.png"]);
        assert!(h.has("column-preview") && h.has("preview-toggle"), "the columns have room at {room}");

        h.search("draft");
        h.act(FocusResults);
        assert!(!h.has("column-preview"), "the results have none at {room}");
        assert!(!h.has("preview-toggle"), "nor a button for it at {room}");
        h.act(TogglePreview);
        assert!(h.quicklook().read(&h.cx).is_open(), "Ctrl+I opens Quick Look at {room}");
        assert_eq!(h.root().read(&h.cx).preview_choice(), None, "and chooses nothing");
        h.act(TogglePreview);
        h.act(ClearSearch);
        assert!(h.has("preview-toggle"), "the columns get the button back at {room}");
    }
    h.search("draft");
    h.act(FocusResults);
    h.cx.resize_window(window, Size { width: sidebar + 640., height: 700. });
    h.settle();
    assert!(h.has("column-preview") && h.has("preview-toggle"), "both fit from 640");
}

#[test]
fn a_hidden_pane_loads_nothing() {
    let mut h = Harness::at(look());
    h.select(&["photo.png"]);
    assert!(h.preview().read(&h.cx).loaded().info.is_none());
    h.act(TogglePreview);
    assert!(h.preview().read(&h.cx).loaded().info.is_some(), "showing the pane loads the selection");
}

#[test]
fn a_quick_change_of_selection_keeps_only_the_last() {
    let mut h = Harness::at(look());
    h.act(TogglePreview);
    h.tab().update(&mut h.cx, |t, cx| t.select_names(&["long.txt"], cx));
    h.cx.run_until_idle();
    h.select(&["photo.png"]);
    assert_eq!(h.title().as_deref(), Some("photo.png"));
    assert!(h.shows("nd-preview-picture-") && !h.snapshot().contains("line 1"), "the text's answer was dropped");
}

#[test]
fn quick_look_opens_steps_through_the_folder_and_closes() {
    let mut h = Harness::at(look());
    h.select(&["photo.png"]);
    let main = h.window.id();
    h.key(main, "space");
    assert!(h.quicklook().read(&h.cx).is_open());
    let panel = h.panel();
    assert!(!h.has("nd-preview-pager"));
    assert!(by_test_id(&mut h.cx, panel, "nd-preview-pager").is_some());
    assert!(by_test_id(&mut h.cx, panel, "nd-preview-open").is_some());
    assert_eq!(h.cx.window(panel).unwrap().options().kind, WindowKind::Floating { parent: main });
    assert_eq!(h.quicklook().read(&h.cx).item().map(|i| i.name.clone()).as_deref(), Some("photo.png"));
    assert!(h.shows("nd-preview-picture-"));

    let names = h.tab().read(&h.cx).visible_names();
    let at = names.iter().position(|n| n == "photo.png").unwrap();
    h.key(panel, "down");
    let next = &names[at + 1];
    assert_eq!(h.quicklook().read(&h.cx).item().map(|i| i.name.clone()).as_ref(), Some(next));
    assert_eq!(&h.tab().read(&h.cx).selected_names(), std::slice::from_ref(next), "the selection moves with it");
    assert_eq!(h.panel(), panel);
    assert_eq!(h.cx.window(panel).unwrap().title().as_ref(), next);
    h.key(panel, "up");
    assert_eq!(h.quicklook().read(&h.cx).item().map(|i| i.name.clone()).as_deref(), Some("photo.png"));

    h.key(panel, "escape");
    assert!(h.cx.window(panel).is_none());
    assert!(!h.quicklook().read(&h.cx).is_open());
    assert!(!h.has("nd-preview-pager"));
}

/// nd can only resize an open window from its top-left corner, so stepping never does.
#[test]
fn quick_look_keeps_the_size_of_its_first_item() {
    let mut h = Harness::at(look());
    let shown = |h: &Harness| h.cx.window(h.panel()).unwrap().viewport_size();
    for first in ["long.txt", "photo.png", "sub"] {
        h.select(&[first]);
        h.act(QuickLook);
        let (panel, size) = (h.panel(), shown(&h));
        for next in ["photo.png", "sub", "long.txt"] {
            h.select(&[next]);
            assert_eq!((h.panel(), shown(&h)), (panel, size), "{next} after {first}");
            assert_eq!(h.cx.window(panel).unwrap().title().as_ref(), next);
        }
        h.key(panel, "escape");
    }
    assert!(h.cx.backend().window_commands().is_empty(), "nothing resized it");
}

#[test]
fn quick_look_opens_with_room_for_more_than_a_small_first_item() {
    let mut h = Harness::at(look());
    let wide = home().join("wide");
    fs::create_dir_all(&wide).unwrap();
    image::RgbImage::new(1200, 300).save(wide.join("wide.png")).unwrap();
    let main = h.window.id();
    let opens_at = |h: &mut Harness, name: &str, (width, height): (f32, f32)| {
        h.cx.resize_window(main, Size { width, height });
        h.select(&[name]);
        h.act(QuickLook);
        let size = h.cx.window(h.panel()).unwrap().viewport_size();
        h.key(h.panel(), "escape");
        (size.width.round(), size.height.round())
    };
    for small in ["sub", "photo.png"] {
        assert_eq!(opens_at(&mut h, small, (1500., 900.)), (1000., 600.), "{small}: two thirds of the main window");
        assert_eq!(opens_at(&mut h, small, (840., 600.)), (640., 480.), "{small}: no less than is comfortable");
        assert_eq!(opens_at(&mut h, small, (600., 500.)), (536., 436.), "{small}: inside a small main window");
    }
    h.act(GoTo(wide));
    assert_eq!(opens_at(&mut h, "wide.png", (1500., 900.)), (1200., 600.), "a larger item takes its own size");
}

#[test]
fn quick_look_keeps_a_size_set_by_hand_until_it_closes() {
    let mut h = Harness::at(look());
    h.select(&["long.txt"]);
    h.act(QuickLook);
    let panel = h.panel();
    let first = h.cx.window(panel).unwrap().viewport_size();
    let by_hand = Size { width: 900., height: 480. };
    h.cx.resize_window(panel, by_hand);
    for name in ["photo.png", "sub", "long.txt"] {
        h.select(&[name]);
        assert_eq!(h.cx.window(panel).unwrap().viewport_size(), by_hand, "{name}");
    }
    assert!(h.cx.backend().window_commands().is_empty());
    h.key(panel, "escape");
    h.act(QuickLook);
    assert_eq!(h.cx.window(h.panel()).unwrap().viewport_size(), first, "the next preview starts afresh");
}

#[test]
fn quick_look_steps_through_a_selection_of_several() {
    let mut h = Harness::at(look());
    h.select(&["long.txt", "photo.png", "second.png"]);
    h.act(QuickLook);
    let name = |h: &Harness| h.quicklook().read(&h.cx).item().map(|i| i.name.clone()).unwrap();
    assert_eq!(name(&h), "long.txt");
    for next in ["photo.png", "second.png"] {
        h.key(h.panel(), "right");
        assert_eq!(name(&h), next);
    }
    h.key(h.panel(), "right");
    assert_eq!(name(&h), "long.txt", "it wraps round the selection");
    assert_eq!(h.tab().read(&h.cx).selected_names(), ["long.txt", "photo.png", "second.png"], "the selection stays");
}

#[test]
fn quick_look_closes_while_a_sound_plays() {
    let dir = home().join("sounds");
    fs::create_dir_all(&dir).unwrap();
    // One second of 8-bit silence at 8 kHz.
    let mut wav =
        b"RIFF\x64\x1f\0\0WAVEfmt \x10\0\0\0\x01\0\x01\0\x40\x1f\0\0\x40\x1f\0\0\x01\0\x08\0data\x40\x1f\0\0".to_vec();
    wav.resize(wav.len() + 8000, 128);
    fs::write(dir.join("tone.wav"), wav).unwrap();
    let mut h = Harness::at(dir);
    h.select(&["tone.wav"]);
    for from_panel in [true, false] {
        for key in ["escape", "space"] {
            h.act(QuickLook);
            let panel = h.panel();
            assert_eq!(by_test_id(&mut h.cx, panel, "nd-preview-play").unwrap().name, "Pause", "it plays");
            h.key(if from_panel { panel } else { h.window.id() }, key);
            assert!(h.cx.window(panel).is_none());
        }
    }
    h.act(QuickLook);
    let panel = h.panel();
    h.key(panel, "secondary-w");
    assert!(h.cx.window(panel).is_none(), "the key that closes a window closes this one");
    assert_eq!(h.root().read(&h.cx).tabs().len(), 1, "and leaves the tab");
}

#[test]
fn quick_look_follows_main_window_selection_and_handles_both_close_buttons() {
    let mut h = Harness::at(look());
    h.act(QuickLook);
    assert_eq!(h.cx.window_ids().count(), 1, "no selection");
    h.select(&["sub"]);
    h.act(TogglePreview);
    h.act(QuickLook);
    let panel = h.panel();
    assert!(by_test_id(&mut h.cx, panel, "nd-preview-plain").is_some());
    assert!(nd::test::text(&mut h.cx, panel).contains("Modified"));
    h.select(&["long.txt"]);
    assert_eq!(h.panel(), panel);
    assert!(nd::test::text(&mut h.cx, panel).contains("line 1"));
    assert_eq!(h.cx.window(panel).unwrap().title().as_ref(), "long.txt");
    h.key(panel, "space");
    assert!(h.cx.window(panel).is_none());
    assert!(h.has("preview"));
    h.act(QuickLook);
    let panel = h.panel();
    assert!(h.cx.request_close(panel));
    assert!(!h.quicklook().read(&h.cx).is_open());
    h.act(QuickLook);
    let panel = h.panel();
    assert!(h.cx.request_close(h.window.id()));
    assert!(h.cx.window(panel).is_none());
}

#[test]
fn opening_a_folder_from_quick_look_shows_it_in_the_main_window() {
    let mut h = Harness::at(look());
    h.select(&["sub"]);
    h.act(QuickLook);
    let panel = h.panel();
    h.key(panel, "enter");
    assert!(h.cx.window(panel).is_none());
    assert_eq!(h.tab().read(&h.cx).location(), &Location::Dir(look().join("sub")));
}

#[test]
fn grid_tiles_get_thumbnails_in_the_fixture_cache() {
    let mut h = Harness::at(look().join("pics"));
    h.act(GridView);
    assert_eq!(h.tab().read(&h.cx).view(), View::Grid);
    let thumb = trove::thumbnail(&h.cx, &look().join("pics/a.png")).expect("a thumbnail for a rendered tile");
    assert!(thumb.exists());
    assert!(!thumb.starts_with(std::env::home_dir().unwrap().join(".cache")), "{}", thumb.display());
    assert!(thumb.starts_with(home().parent().unwrap()), "{}", thumb.display());
}

#[test]
fn search_lists_matches_below_the_folder_and_escape_restores_it() {
    let mut h = Harness::at(look());
    h.select(&["photo.png"]);
    h.search("r");
    assert!(!h.tab().read(&h.cx).showing_results(), "one character only filters");

    h.search("report");
    assert!(h.tab().read(&h.cx).showing_results());
    let mut names = h.result_names();
    names.sort();
    assert_eq!(names, ["report-draft.md", "report-final.txt"]);
    let results = h.tab().read(&h.cx).results();
    assert_eq!(results.place_of("report-draft.md").as_deref(), Some("look/sub"));
    assert_eq!(results.matches_of("report-final.txt"), Some(vec![(0, 6)]));
    assert!(h.has("results-table"));
    assert!(h.has("search-scope"), "a folder other than Home offers the scope switch");

    h.act(ClearSearch);
    assert!(!h.tab().read(&h.cx).showing_results());
    assert_eq!(h.tab().read(&h.cx).selected_names(), ["photo.png"], "the folder's selection is back");
}

/// The spans of the rich text drawn for `name`, as (text, accent, semibold).
fn drawn_spans(h: &TestApp, name: &str) -> Vec<(String, bool, bool)> {
    let backend = h.backend();
    let found = backend.find(|_, p| p.downcast_ref::<TextProps>().is_some_and(|t| t.rich.is_some() && t.text == name));
    let id = *found.first().unwrap_or_else(|| panic!("no rich text drawn for {name}"));
    let props = backend.props(id).and_then(|p| p.downcast_ref::<TextProps>()).and_then(|t| t.rich.clone()).unwrap();
    props
        .spans()
        .iter()
        .map(|s| (s.text.to_string(), s.style.color() == Some(TextColor::Accent), s.style.semibold))
        .collect()
}

#[test]
fn result_names_draw_their_matches_in_the_accent() {
    let mut h = Harness::at(look());
    h.search("draft");
    assert_eq!(
        drawn_spans(&h.cx, "report-draft.md"),
        [("report-".to_owned(), false, false), ("draft".to_owned(), true, true), (".md".to_owned(), false, false)]
    );
}

#[test]
fn the_scope_row_marks_the_scope_searched() {
    let mut h = Harness::at(look());
    h.search("report");
    let window = h.window.id();
    let shown = |h: &mut Harness| by_test_id(&mut h.cx, window, "search-scope-switch").expect("the switch").value;
    let folder = if nd::theme::Preset::current() == nd::theme::Preset::Adwaita {
        "This Folder"
    } else {
        "This folder \u{201c}look\u{201d}"
    };
    assert_eq!(shown(&mut h).as_deref(), Some(folder));
    let node = by_test_id(&mut h.cx, window, "search-scope-switch").expect("the switch").id;
    h.cx.perform(node, &nd::test::SemanticAction::SetValue("Home".into())).expect("Home is an option");
    h.settle();
    assert_eq!(h.tab().read(&h.cx).results().scope(), Scope::Home);
    assert_eq!(shown(&mut h).as_deref(), Some("Home"));
    assert!(h.result_names().contains(&"report-home.txt".to_owned()), "{:?}", h.result_names());
}

#[test]
fn search_scope_home_reaches_past_the_folder() {
    let mut h = Harness::at(look());
    h.search("report");
    h.tab().update(&mut h.cx, |t, cx| t.set_search_scope(Scope::Home, cx));
    h.settle();
    assert!(h.result_names().contains(&"report-home.txt".to_owned()), "{:?}", h.result_names());
    assert_eq!(h.tab().read(&h.cx).results().scope(), Scope::Home);
}

#[test]
fn results_preview_and_show_in_folder() {
    let mut h = Harness::at(look());
    h.act(TogglePreview);
    h.search("draft");
    assert_eq!(h.result_names(), ["report-draft.md"]);
    h.act(FocusResults);
    assert_eq!(h.title().as_deref(), Some("report-draft.md"), "the preview follows the result");
    let tree = h.snapshot();
    assert!(tree.contains("Where"), "a result's preview says where it is\n{tree}");

    h.act(ShowInFolder);
    assert_eq!(h.location(), Location::Dir(look().join("sub")));
    assert!(!h.tab().read(&h.cx).showing_results());
    assert_eq!(h.tab().read(&h.cx).query(), "");
    assert_eq!(h.tab().read(&h.cx).selected_names(), ["report-draft.md"]);
}

#[test]
fn every_column_keeps_the_tabs_order() {
    use trove_fs::{SortKey, SortOrder};
    let mut h = Harness::at(look());
    h.act(ColumnsView);
    let tab = h.tab();
    let order = |h: &mut Harness, ascending: bool| {
        let sort = SortOrder { key: SortKey::Name, ascending, folders_first: false };
        tab.update(&mut h.cx, |t, cx| t.set_sort(sort, cx));
        tab.read(&h.cx).column_view().names_in(home())
    };
    let up = order(&mut h, true);
    let mut down = order(&mut h, false);
    assert!(up.len() > 2, "{up:?}");
    down.reverse();
    assert_eq!(down, up, "the column of the folder above follows the tab's sort");

    // A column listed after the sort changed takes it too.
    h.select(&["sub"]);
    let inside = h.tab().read(&h.cx).column_view().names_in(&look().join("sub"));
    assert_eq!(inside, ["report-draft.md", "notes.md"]);
}

#[test]
fn columns_view_walks_folders_left_and_right() {
    let mut h = Harness::at(look());
    h.act(ColumnsView);
    assert_eq!(h.tab().read(&h.cx).view(), View::Columns);
    assert!(h.has("files-columns"));
    let ancestors = h.tab().read(&h.cx).column_view().ancestors();
    assert_eq!(ancestors, [home().to_path_buf()], "one column per folder above, from Home");

    h.select(&["sub"]);
    assert_eq!(h.tab().read(&h.cx).column_view().child(), Some(look().join("sub")));
    let mut inside = h.tab().read(&h.cx).column_view().names_in(&look().join("sub"));
    inside.sort();
    assert_eq!(inside, ["notes.md", "report-draft.md"]);

    h.act(MoveRight);
    assert_eq!(h.location(), Location::Dir(look().join("sub")));
    assert_eq!(h.tab().read(&h.cx).column_view().ancestors(), [home().to_path_buf(), look()]);

    h.select(&["notes.md"]);
    assert!(h.has("column-preview"), "a file shows its preview in the last column");

    h.act(MoveLeft);
    assert_eq!(h.location(), Location::Dir(look()));
    assert_eq!(h.tab().read(&h.cx).selected_names(), ["sub"], "going left selects the folder left");
}

#[test]
fn the_status_line_counts_results_while_they_show() {
    let mut h = Harness::at(home().to_path_buf());
    h.search("c");
    h.search("ch");
    h.search("chap");
    assert!(h.tab().read(&h.cx).showing_results());
    h.act(FocusResults);
    let found = h.tab().read(&h.cx).results().len();
    let window = h.window.id();
    let line = by_test_id(&mut h.cx, window, "status-items").expect("the status line");
    let drawn = line.name.clone();
    assert_eq!(drawn, format!("{found} results \u{b7} 1 selected"), "{}", h.snapshot());
}

#[test]
fn a_folder_left_for_one_of_its_matches_shows_whole_in_its_column() {
    let mut h = Harness::at(look());
    h.act(ColumnsView);
    let all = h.tab().read(&h.cx).total();
    h.search("b");
    let matches = h.tab().read(&h.cx).visible().len();
    assert!(matches < all, "{matches} of {all}");
    h.select(&["sub"]);
    h.act(MoveRight);
    assert_eq!(h.location(), Location::Dir(look().join("sub")));
    let window = h.window.id();
    let node = by_test_id(&mut h.cx, window, "column-1").expect("the column of the folder left").id;
    let props = h.cx.backend().props(node).unwrap();
    let handle = props.downcast_ref::<nd::virtual_list::ListProps>().unwrap().handle.clone();
    assert_eq!(handle.0.borrow().ids().len(), all);
}

#[test]
fn leave_to_read_a_large_file_is_not_for_another_in_its_place() {
    let dir = tempfile::tempdir().unwrap();
    let file = |name: &str, length: u64| {
        let path = dir.path().join(name);
        fs::File::create(&path).unwrap().set_len(length).unwrap();
        path
    };
    let paths = [file("large.bin", 210 << 20), file("b", 1), file("c", 1), file("d", 1), file("e", 1)];
    let mut h = Harness::at(look());
    let go = |h: &mut Harness, index: usize| {
        h.quicklook().update(&mut h.cx, |q, cx| q.show_files(paths.to_vec(), index, None, None, false, cx));
        h.settle();
        trove::ops::run_deferred(&mut h.cx);
        h.settle();
    };
    let is_read = |h: &Harness| {
        let view = h.quicklook().read(&h.cx).view().clone();
        let large = view.read(&h.cx).items().iter().find(|i| i.name == "large.bin").cloned().expect("it is near");
        matches!(large.content, nd::preview::Content::Ready(_))
    };
    go(&mut h, 0);
    assert!(!is_read(&h), "it waits to be asked");
    let panel = h.panel();
    click(&mut h.cx, panel, "nd-preview-load");
    h.settle();
    assert!(is_read(&h));
    go(&mut h, 2);
    go(&mut h, 1);
    assert!(is_read(&h), "the user asks once");

    go(&mut h, 2);
    fs::rename(file("other", 210 << 20), &paths[0]).unwrap();
    go(&mut h, 1);
    assert!(!is_read(&h), "nobody asked for this one");
}

/// Shows `paths` in a window on another app's files, with `index` on screen and nothing read yet
/// that the last look said.
fn shows_files(h: &mut Harness, paths: &[PathBuf], index: usize) {
    h.quicklook().update(&mut h.cx, |q, cx| q.show_files(paths.to_vec(), index, None, None, false, cx));
    h.settle();
}

#[test]
fn a_large_file_put_in_the_place_of_the_one_asked_for_is_not_read() {
    let dir = tempfile::tempdir().unwrap();
    let large = |name: &str| {
        let path = dir.path().join(name);
        fs::write(&path, b"\x89PNG\r\n\x1a\n").unwrap();
        fs::File::options().write(true).open(&path).unwrap().set_len(210 << 20).unwrap();
        path
    };
    let path = large("large.png");
    let mut h = Harness::at(look());
    shows_files(&mut h, std::slice::from_ref(&path), 0);
    trove::ops::run_deferred(&mut h.cx);
    h.settle();
    let panel = h.panel();
    click(&mut h.cx, panel, "nd-preview-load");
    h.cx.run_until_idle();
    // The view lets the list rest before it reads.
    fs::rename(large("other.png"), &path).unwrap();
    h.settle();
    assert!(!h.shows("nd-preview-picture-"), "nobody asked for this one");
    trove::ops::run_deferred(&mut h.cx);
    h.settle();
    assert!(!h.shows("nd-preview-picture-"));
    click(&mut h.cx, panel, "nd-preview-load");
    h.settle();
    assert!(h.shows("nd-preview-picture-"));
}

#[test]
fn a_look_that_is_back_after_a_step_past_the_file_counts() {
    let dir = tempfile::tempdir().unwrap();
    let paths = ["a.txt", "b.txt"].map(|name| dir.path().join(name));
    fs::write(&paths[0], "alpha").unwrap();
    fs::write(&paths[1], "beta, the first").unwrap();
    let mut h = Harness::at(look());
    shows_files(&mut h, &paths, 0);
    trove::ops::run_deferred(&mut h.cx);
    h.settle();
    fs::write(&paths[1], "beta, the second").unwrap();
    // The look is taken with the step, and what it found comes after the step back.
    shows_files(&mut h, &paths, 1);
    shows_files(&mut h, &paths, 0);
    trove::ops::run_deferred(&mut h.cx);
    h.settle();
    shows_files(&mut h, &paths, 1);
    let tree = h.snapshot();
    assert!(tree.contains("beta, the second") && !tree.contains("beta, the first"), "{tree}");
}

#[test]
fn a_folder_put_in_the_place_of_another_has_its_own_size() {
    let dir = tempfile::tempdir().unwrap();
    let folder = |name: &str, length: u64| {
        let path = dir.path().join(name);
        fs::create_dir(&path).unwrap();
        fs::File::create(path.join("file")).unwrap().set_len(length).unwrap();
        path
    };
    let (shown, other) = (folder("shown", 1000), folder("other", 5000));
    let mut h = Harness::at(look());
    let has = |h: &mut Harness, bytes: u64| {
        for _ in 0..100 {
            trove::ops::run_deferred(&mut h.cx);
            h.settle();
            if h.quicklook().read(&h.cx).loaded().total.is_some_and(|total| total / 1000 == bytes) {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!("{:?} instead of {bytes} kB", h.quicklook().read(&h.cx).loaded().total);
    };
    shows_files(&mut h, std::slice::from_ref(&shown), 0);
    has(&mut h, 1);
    fs::rename(&shown, dir.path().join("away")).unwrap();
    fs::rename(&other, &shown).unwrap();
    has(&mut h, 5);
}
