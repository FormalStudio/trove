#![allow(clippy::expect_used, clippy::unwrap_used)]

//! Tier 1: the filter bar, grouping, chosen columns, per-folder views and search inside files.
//! Each test works in folders of its own under the fixture, since a folder's view is saved.

use std::path::{Path, PathBuf};
use std::time::Duration;

use nd::components::TextChanged;
use nd::prelude::gpui::Keystroke;
use nd::prelude::*;
use nd::test::{Size, TestApp, by_test_id};
use trove::actions::*;
use trove::arrange::{CloseFilter, Col, Group, GroupBy, OpenFilter, ToggleColumn, UseAsDefault};
use trove::keys::ColumnsView;
use trove::{Root, Tab, View};

thread_local! {
    static FIXTURE: PathBuf = {
        let dir = tempfile::Builder::new().prefix("trove-arrange").tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap().keep();
        trove::demo_root_in(&dir)
    };
}

fn fixture() -> PathBuf {
    FIXTURE.with(Clone::clone)
}

/// A new folder under the fixture holding `files`.
fn folder(name: &str, files: &[(&str, &[u8])]) -> PathBuf {
    let dir = fixture().join(name);
    std::fs::create_dir_all(&dir).unwrap();
    for (file, bytes) in files {
        std::fs::write(dir.join(file), bytes).unwrap();
    }
    dir
}

struct Harness {
    cx: TestApp,
    window: WindowHandle<Root>,
}

impl Harness {
    fn at(dir: &Path) -> Self {
        fixture();
        let home = dir.to_path_buf();
        let mut cx = TestApp::new();
        let window = cx.open_window(Size { width: 1200., height: 800. }, |window, cx| {
            trove::init(cx);
            cx.new(|cx| Root::new(trove::Start::Path(home), window, cx))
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

    fn settle(&mut self) {
        self.cx.run_until_idle();
        self.root().update(&mut self.cx, |r, cx| r.drain(Duration::from_secs(30), cx));
        self.tab().update(&mut self.cx, |t, cx| t.drain_extras(Duration::from_secs(30), cx));
        self.cx.run_until_idle();
    }

    fn act(&mut self, action: impl Action) {
        let id = self.window.id();
        self.cx.dispatch_action(id, &action);
        self.settle();
    }

    fn key(&mut self, key: &'static str) {
        let id = self.window.id();
        self.cx.dispatch_keystroke(id, &Keystroke::parse(key).expect("keystroke"));
        self.settle();
    }

    fn has(&mut self, test_id: &str) -> bool {
        let id = self.window.id();
        by_test_id(&mut self.cx, id, test_id).is_some()
    }

    fn focused(&mut self, test_id: &str) -> bool {
        let id = self.window.id();
        by_test_id(&mut self.cx, id, test_id).is_some_and(|n| n.focused)
    }

    fn type_into(&mut self, test_id: &str, value: &str) {
        let id = self.window.id();
        let node = by_test_id(&mut self.cx, id, test_id)
            .unwrap_or_else(|| panic!("no `{test_id}` in\n{}", self.cx.semantic_tree().snapshot()));
        self.cx.emit(node.id, TextChanged { text: value.to_owned().into() });
        self.settle();
    }

    fn filter(&mut self, value: &str) {
        self.act(OpenFilter);
        self.type_into("filter", value);
    }

    fn names(&self) -> Vec<String> {
        self.tab().read(&self.cx).visible_names()
    }

    fn selected(&self) -> Vec<String> {
        self.tab().read(&self.cx).selected_names()
    }

    fn groups(&self) -> Vec<(&'static str, usize)> {
        self.tab().read(&self.cx).groups()
    }

    fn value(&self, name: &str, col: Col) -> String {
        self.tab().read(&self.cx).column_value(name, col).expect("a row")
    }

    fn go(&mut self, dir: &Path) {
        self.act(GoTo(dir.to_path_buf()));
    }
}

#[test]
fn the_filter_narrows_every_view_and_escape_clears_it() {
    let dir = folder("filter", &[("alpha.txt", b""), ("beta.txt", b""), ("alphabet.md", b"")]);
    let mut h = Harness::at(&dir);
    assert!(!h.has("filter"), "no bar until it is opened");
    h.filter("alp");
    assert_eq!(h.names(), ["alpha.txt", "alphabet.md"]);

    for view in [View::Grid, View::Columns, View::List] {
        h.tab().update(&mut h.cx, |t, cx| t.set_view(view, cx));
        h.settle();
        assert_eq!(h.names(), ["alpha.txt", "alphabet.md"], "{view:?}");
    }

    h.act(TypeSelect('a'));
    assert_eq!(h.selected(), ["alpha.txt"], "type-select works on the filtered rows");

    h.act(OpenFilter);
    h.key("escape");
    assert_eq!(h.names(), ["alpha.txt", "alphabet.md", "beta.txt"]);
    assert!(!h.has("filter"));
    assert!(h.focused("files-table"));
}

#[test]
fn navigating_and_closing_drop_the_filter() {
    let dir = folder("filter-leave", &[("one", b"")]);
    let next = folder("filter-next", &[("two", b"")]);
    let mut h = Harness::at(&dir);
    h.filter("zzz");
    assert!(h.names().is_empty());
    h.go(&next);
    assert_eq!(h.names(), ["two"]);
    assert_eq!(h.tab().read(&h.cx).filter_text(), None);
    h.filter("zzz");
    h.act(CloseFilter);
    assert_eq!(h.names(), ["two"]);
}

#[test]
fn slash_focuses_the_search_from_the_listing() {
    let dir = folder("slash", &[("one", b"")]);
    let mut h = Harness::at(&dir);
    h.act(FocusFiles);
    h.key("/");
    assert!(h.focused("search"), "{}", h.cx.semantic_tree().snapshot());
}

#[test]
fn groups_head_the_listing() {
    let dir = folder("groups", &[("a.txt", b"a"), ("b.png", b"b"), ("c.txt", &[0; 200_000])]);
    std::fs::create_dir_all(dir.join("sub")).unwrap();
    let mut h = Harness::at(&dir);
    h.act(GroupBy(Group::Kind));
    assert_eq!(h.groups(), [("Folder", 1), ("Image", 1), ("Text", 2)]);
    assert_eq!(h.names(), ["sub", "b.png", "a.txt", "c.txt"]);

    h.act(GroupBy(Group::Size));
    assert_eq!(h.groups(), [("Folders", 1), ("100 KB to 1 MB", 1), ("Under 100 KB", 2)]);

    h.act(GroupBy(Group::Date));
    assert_eq!(h.groups(), [("Today", 4)]);

    h.act(GroupBy(Group::Kind));
    h.filter("txt");
    assert_eq!(h.groups(), [("Text", 2)], "a filter leaves no empty header");

    h.act(CloseFilter);
    h.tab().update(&mut h.cx, |t, cx| t.set_view(View::Grid, cx));
    h.settle();
    assert_eq!(h.names(), ["sub", "b.png", "a.txt", "c.txt"]);
    h.act(TypeSelect('b'));
    assert_eq!(h.selected(), ["b.png"], "type-select lands on entries, not headers");
    h.act(GroupBy(Group::None));
    assert!(h.groups().is_empty());
}

/// Uncompressed 24-bit bitmap, header and no more.
fn bmp(width: u32, height: u32) -> Vec<u8> {
    let mut b = b"BM".to_vec();
    for v in [54_u32, 0, 54, 40, width, height] {
        b.extend(v.to_le_bytes());
    }
    b.extend(1_u16.to_le_bytes());
    b.extend(24_u16.to_le_bytes());
    b.resize(54, 0);
    b
}

/// Silent mono 8-bit PCM at 8 kHz.
fn wav(seconds: u32) -> Vec<u8> {
    let data = seconds * 8000;
    let mut w = b"RIFF".to_vec();
    w.extend((36 + data).to_le_bytes());
    w.extend(b"WAVEfmt ");
    for v in [16_u32, 0x0001_0001, 8000, 8000, 0x0008_0001] {
        w.extend(v.to_le_bytes());
    }
    w.extend(b"data");
    w.extend(data.to_le_bytes());
    w.resize(44 + data as usize, 128);
    w
}

#[test]
fn costly_columns_are_read_and_sort_the_folder() {
    let (small, large) = (bmp(2, 3), bmp(40, 30));
    let (short, long) = (wav(1), wav(3));
    let dir = folder("costly", &[("a.bmp", &large), ("b.bmp", &small), ("c.wav", &long), ("d.wav", &short)]);
    let mut h = Harness::at(&dir);
    for col in [Col::Dimensions, Col::Duration] {
        h.act(ToggleColumn(col));
    }
    assert!(h.tab().read(&h.cx).column_set().has(Col::Duration));

    let sort = |h: &mut Harness, column: &'static str| {
        let id = h.window.id();
        let table = by_test_id(&mut h.cx, id, "files-table").expect("the table");
        h.cx.emit(table.id, SortChanged { column: column.into(), direction: SortDirection::Ascending });
        h.settle();
    };
    sort(&mut h, "dimensions");
    assert_eq!(h.names(), ["b.bmp", "a.bmp", "c.wav", "d.wav"], "files with no value stay last");
    assert_eq!(h.value("a.bmp", Col::Dimensions), "40 \u{d7} 30");
    sort(&mut h, "duration");
    assert_eq!(h.names(), ["d.wav", "c.wav", "a.bmp", "b.bmp"]);
}

#[test]
fn each_folder_keeps_its_view_until_it_is_the_default() {
    let kept = folder("kept", &[("one", b"")]);
    let other = folder("other", &[("two", b"")]);
    let mut h = Harness::at(&kept);
    let shown = |h: &Harness| {
        let tab = h.tab();
        let t = tab.read(&h.cx);
        (t.view(), t.group(), t.column_set().has(Col::Permissions))
    };
    let before = shown(&h);
    h.act(GridView);
    h.act(GroupBy(Group::Kind));
    h.act(ToggleColumn(Col::Permissions));
    let chosen = (View::Grid, Group::Kind, true);
    assert_eq!(shown(&h), chosen);

    h.go(&other);
    assert_eq!(shown(&h), before, "a folder never changed by hand follows the default");
    h.go(&kept);
    assert_eq!(shown(&h), chosen);

    h.act(UseAsDefault);
    h.go(&other);
    assert_eq!(shown(&h), chosen);

    h.act(ListView);
    h.act(GroupBy(Group::None));
    h.act(ToggleColumn(Col::Permissions));
    h.act(UseAsDefault);
    h.go(&kept);
    assert_eq!(shown(&h), before, "the folder it was made from follows the default too");
}

#[test]
fn search_inside_files_is_off_until_chosen() {
    let dir = folder("contents", &[("plain.txt", b"the walrus is here"), ("walrus.txt", b"nothing")]);
    let mut h = Harness::at(&dir);
    let found = |h: &Harness| -> Vec<PathBuf> { h.tab().read(&h.cx).results().paths() };
    h.act(FocusSearch);
    h.type_into("search", "walrus");
    assert!(!h.tab().read(&h.cx).results().contents());
    assert_eq!(found(&h), [dir.join("walrus.txt")]);

    h.tab().update(&mut h.cx, |t, cx| t.set_search_contents(true, cx));
    h.settle();
    assert_eq!(found(&h), [dir.join("plain.txt")]);
}

/// 100,000 entries: the filter and the grouping keep every one and only the ones asked for.
#[test]
fn filters_and_groups_a_folder_of_100k() {
    let tmp = tempfile::tempdir_in(fixture()).unwrap();
    for i in 0..100_000 {
        let ext = if i % 4 == 0 { "png" } else { "txt" };
        std::fs::File::create(tmp.path().join(format!("file{i:06}.{ext}"))).unwrap();
    }
    let mut h = Harness::at(tmp.path());
    let shown = |h: &Harness| h.tab().read(&h.cx).visible().len();
    assert_eq!(shown(&h), 100_000);
    h.act(GroupBy(Group::Kind));
    assert_eq!(h.groups(), [("Image", 25_000), ("Text", 75_000)]);
    h.filter("file0000");
    assert_eq!(h.groups(), [("Image", 25), ("Text", 75)]);
    h.act(CloseFilter);
    assert_eq!(shown(&h), 100_000);
}

#[test]
fn each_split_pane_filters_its_own_folder() {
    let files: &[(&str, &[u8])] = &[("apple.txt", b"a"), ("pear.txt", b"p")];
    let mut h = Harness::at(&folder("split-filter", files));
    h.filter("apple");
    h.act(ToggleSplit);
    h.act(SwitchPane);
    h.act(OpenFilter);
    h.type_into("second-filter", "pear");
    assert_eq!(h.names(), ["pear.txt"]);
    h.act(SwitchPane);
    assert_eq!(h.names(), ["apple.txt"]);
}

/// 6,000 files, more than are arranged within the update that asks.
fn many(name: &str) -> PathBuf {
    let dir = folder(name, &[]);
    for i in 0..6_000 {
        std::fs::File::create(dir.join(format!("file{i:04}"))).unwrap();
    }
    dir
}

fn send_sort(h: &mut Harness, column: &'static str, direction: SortDirection) {
    let id = h.window.id();
    let table = by_test_id(&mut h.cx, id, "files-table").expect("the table");
    h.cx.emit(table.id, SortChanged { column: column.into(), direction });
}

#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

#[test]
fn a_large_folder_keeps_its_rows_until_the_last_filter_is_worked_out() {
    let mut h = Harness::at(&many("many-filter"));
    h.act(OpenFilter);
    for text in ["file000", "file001"] {
        h.tab().update(&mut h.cx, |t, cx| t.set_filter(text.into(), cx));
        assert_eq!(h.names().len(), 6_000, "{text}: no scan within the keystroke, and no empty listing");
    }
    h.settle();
    let expected: Vec<String> = (10..20).map(|i| format!("file{i:04}")).collect();
    assert_eq!(h.names(), expected);

    let mut h = Harness::at(&folder("few-filter", &[("one", b""), ("two", b"")]));
    h.act(OpenFilter);
    h.tab().update(&mut h.cx, |t, cx| t.set_filter("tw".into(), cx));
    assert_eq!(h.names(), ["two"], "a small folder follows within the keystroke");
}

#[cfg(unix)]
#[test]
fn a_large_folder_sorts_by_a_column_behind_its_rows() {
    let dir = many("many-sort");
    set_mode(&dir.join("file3000"), 0o400);
    set_mode(&dir.join("file0100"), 0o400);
    let mut h = Harness::at(&dir);
    h.act(ToggleColumn(Col::Permissions));
    let before = h.names();
    send_sort(&mut h, "permissions", SortDirection::Ascending);
    assert_eq!(h.names(), before, "not sorted within the click");
    h.settle();
    assert_eq!(h.names()[..3], ["file0100", "file3000", "file0000"]);
}

#[test]
fn the_contents_switch_acts_on_its_own_pane() {
    let mut h = Harness::at(&folder("split-contents", &[("walrus.txt", b"nothing")]));
    h.act(ToggleSplit);
    h.act(SwitchPane);
    let second = h.tab();
    h.act(FocusSearch);
    h.type_into("search", "walrus");
    h.act(SwitchPane);
    assert_ne!(h.tab(), second);
    let id = h.window.id();
    let switch = by_test_id(&mut h.cx, id, "second-search-what-switch").expect("the second pane's own switch");
    h.cx.emit(switch.id, SelectChanged { index: 1 });
    h.settle();
    assert_eq!(h.tab(), second, "using a pane makes it the active one");
    assert!(second.read(&h.cx).results().contents());
}

#[test]
fn a_column_moved_into_takes_the_sort_its_folder_kept() {
    let dir = folder("column-sort", &[]);
    let sub = folder("column-sort/sub", &[("a", b"1"), ("b", b"333"), ("c", b"22")]);
    let mut h = Harness::at(&sub);
    send_sort(&mut h, "size", SortDirection::Descending);
    h.settle();
    h.act(ColumnsView);
    h.go(&dir);
    h.act(ColumnsView);
    h.act(SortBy(trove_fs::SortKey::Name));
    h.tab().update(&mut h.cx, |t, cx| t.select_names(&["sub"], cx));
    h.settle();
    h.act(MoveRight);
    assert_eq!(h.tab().read(&h.cx).location().dir(), Some(sub.as_path()));
    assert_eq!(h.names(), ["b", "c", "a"]);
}

#[cfg(unix)]
#[test]
fn the_default_view_keeps_a_sort_by_a_column() {
    let files: &[(&str, &[u8])] = &[("a", b""), ("b", b""), ("c", b"")];
    let (from, other) = (folder("default-sort", files), folder("default-sort-other", files));
    for (name, mode) in [("a", 0o600), ("b", 0o644), ("c", 0o400)] {
        set_mode(&other.join(name), mode);
    }
    let mut h = Harness::at(&from);
    h.act(ToggleColumn(Col::Permissions));
    send_sort(&mut h, "permissions", SortDirection::Ascending);
    h.settle();
    h.act(UseAsDefault);
    h.go(&other);
    assert_eq!(h.names(), ["c", "a", "b"]);
}

#[test]
fn a_new_folder_the_filter_hides_is_shown_and_renamed() {
    let mut h = Harness::at(&folder("filter-new", &[("alpha", b"")]));
    h.filter("alpha");
    h.act(NewFolder);
    assert_eq!(h.selected(), ["untitled folder"]);
    assert_eq!(h.tab().read(&h.cx).filter_text(), None);
    assert!(h.has(trove::RENAME_FIELD));
}

#[test]
fn sorting_by_another_column_ends_the_read_of_the_folder() {
    let dir = folder("costly-left", &[]);
    for i in 0..600 {
        std::fs::File::create(dir.join(format!("file{i:03}"))).unwrap();
    }
    let mut h = Harness::at(&dir);
    h.act(ToggleColumn(Col::Owner));
    send_sort(&mut h, "owner", SortDirection::Ascending);
    send_sort(&mut h, "name", SortDirection::Ascending);
    h.settle();
    let read = (0..600).filter(|i| !h.value(&format!("file{i:03}"), Col::Owner).is_empty()).count();
    assert!(read < 450, "{read} of 600 files were read for a sort nobody waits for");
}

/// How long a filter keystroke and a sort change take at 100,000 entries. Of the `TROVE_TRACE=1`
/// spans, `rows` is the other thread's part, which runs inside the call here, and `arrange` the
/// UI thread's once it ends: `TROVE_TRACE=1 cargo test --release --test arrange -- --ignored
/// --nocapture ui_thread_times`.
#[test]
#[ignore = "a benchmark"]
fn ui_thread_times_at_100k() {
    let tmp = tempfile::tempdir_in(fixture()).unwrap();
    for i in 0..100_000 {
        let ext = if i % 4 == 0 { "png" } else { "txt" };
        std::fs::File::create(tmp.path().join(format!("file{i:06}.{ext}"))).unwrap();
    }
    let mut h = Harness::at(tmp.path());
    for group in [Group::None, Group::Kind] {
        h.act(GroupBy(group));
        h.act(OpenFilter);
        for text in ["f", "fi", "file0", "file00", "file0000", "file00", "file0", "9", "99", "9", ""] {
            eprintln!("-- {group:?}, filter {text:?}");
            let t0 = std::time::Instant::now();
            h.tab().update(&mut h.cx, |t, cx| t.set_filter(text.into(), cx));
            let set = t0.elapsed();
            h.settle();
            eprintln!("   call {set:?}, settled {:?}, {} shown", t0.elapsed(), h.names().len());
        }
        h.act(CloseFilter);
    }
    h.act(GroupBy(Group::None));
    h.act(ToggleColumn(Col::Permissions));
    let id = h.window.id();
    for (column, direction) in [
        ("size", SortDirection::Ascending),
        ("name", SortDirection::Descending),
        ("permissions", SortDirection::Ascending),
        ("permissions", SortDirection::Descending),
    ] {
        eprintln!("-- sort {column} {direction:?}");
        let table = by_test_id(&mut h.cx, id, "files-table").expect("the table");
        let t0 = std::time::Instant::now();
        h.cx.emit(table.id, SortChanged { column: column.into(), direction });
        eprintln!("   call {:?}", t0.elapsed());
        h.settle();
    }
}

#[test]
fn a_click_made_while_a_cleared_search_brings_its_rows_back_stands() {
    let mut h = Harness::at(&many("many-restore"));
    h.tab().update(&mut h.cx, |t, cx| t.select_names(&["file0003"], cx));
    h.act(FocusSearch);
    h.type_into("search", "file00");
    let id = h.window.id();
    let field = by_test_id(&mut h.cx, id, "search").expect("the search field");
    h.cx.emit(field.id, TextChanged { text: "".into() });
    h.tab().update(&mut h.cx, |t, cx| t.select_names(&["file0005"], cx));
    h.settle();
    assert_eq!(h.selected(), ["file0005"]);

    h.type_into("search", "file00");
    h.type_into("search", "");
    assert_eq!(h.selected(), ["file0005"], "with no click the selection comes back");
}
