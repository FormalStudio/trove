//! Tier 1: the commands around the listing: the folder, file and path bar menus, sorting,
//! type-select from real keystrokes, Open in terminal, Properties with its permissions, and
//! batch rename. Tests that change files run on a fixture of their own.
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use nd::prelude::gpui::Keystroke;
use nd::prelude::*;
use nd::test::{Size, TestApp};
use trove::actions::*;
use trove::menus::{self, Here, Target};
use trove::{Root, Tab, View};
use trove_fs::{SortKey, SortOrder};

struct Harness {
    cx: TestApp,
    window: WindowHandle<Root>,
    root: PathBuf,
    _dir: Option<tempfile::TempDir>,
}

impl Harness {
    fn new() -> Self {
        Self::private()
    }

    /// Over a fixture of its own: the settings and state files live in it too.
    fn private() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = trove::demo_root_in(dir.path());
        Self::at(root, Some(dir))
    }

    fn at(root: PathBuf, dir: Option<tempfile::TempDir>) -> Self {
        let mut cx = TestApp::new();
        let start = root.clone();
        let window = cx.open_window(Size { width: 1200., height: 800. }, |window, cx| {
            trove::init(cx);
            cx.new(|cx| Root::new(trove::Start::Path(start), window, cx))
        });
        let mut h = Self { cx, window, root, _dir: dir };
        h.settle();
        h
    }

    fn root_view(&self) -> Entity<Root> {
        self.window.root().clone()
    }

    fn settle(&mut self) {
        self.cx.run_until_idle();
        self.root_view().update(&mut self.cx, |r, cx| r.drain(Duration::from_secs(5), cx));
        self.cx.run_until_idle();
    }

    fn act(&mut self, action: impl Action) {
        let id = self.window.id();
        self.cx.dispatch_action(id, &action);
        self.settle();
    }

    fn tab(&self) -> Entity<Tab> {
        self.root_view().read(&self.cx).active_tab().clone()
    }

    fn selected(&self) -> Vec<String> {
        self.tab().read(&self.cx).selected_names()
    }

    fn p(&self, rel: &str) -> PathBuf {
        self.root.join(rel)
    }

    fn go(&mut self, rel: &str) {
        let to = self.p(rel);
        self.act(GoTo(to));
    }

    /// Selects `names` in the table, as a click and Shift-clicks would.
    fn pick(&mut self, names: &[&str]) {
        let tab = self.tab();
        let rows = {
            let t = tab.read(&self.cx);
            let state = t.list_state();
            names
                .iter()
                .map(|name| {
                    let id = t.visible().iter().find(|id| t.entry(id).is_some_and(|e| e.name.as_ref() == *name));
                    id.and_then(|id| state.row_of(id)).unwrap_or_else(|| panic!("no row {name}"))
                })
                .collect::<Vec<_>>()
        };
        let cursor = rows.first().copied();
        let node = nd::test::by_test_id(&mut self.cx, self.window.id(), "files-table").expect("the table").id;
        self.cx.emit(node, nd::virtual_list::RowsSelected { rows, cursor });
        self.settle();
    }

    fn key(&mut self, keys: &'static str) {
        let id = self.window.id();
        let stroke = Keystroke::parse(keys).unwrap();
        self.cx.dispatch_keystroke(id, &stroke);
        self.settle();
    }

    /// The window opened last, other than the main one.
    fn sheet(&self) -> nd::core::WindowId {
        let main = self.window.id();
        self.cx.window_ids().filter(|w| *w != main).last().expect("a sheet")
    }

    fn emit_in<E: 'static>(&mut self, window: nd::core::WindowId, test_id: &str, event: E) {
        let node = nd::test::by_test_id(&mut self.cx, window, test_id)
            .unwrap_or_else(|| panic!("no `{test_id}` in\n{}", self.cx.semantic_tree().snapshot()))
            .id;
        self.cx.emit(node, event);
        self.settle();
    }
}

/// Every label in a menu, a submenu as "Title > item".
fn labels(items: &[MenuItem]) -> Vec<String> {
    let mut out = Vec::new();
    for item in items {
        match item {
            MenuItem::Action { label, checked, .. } => {
                out.push(if *checked == Some(true) { format!("{label} \u{2713}") } else { label.to_string() })
            }
            MenuItem::Submenu(menu) => {
                for inner in labels(&menu.items) {
                    out.push(format!("{} > {inner}", menu.title));
                }
            }
            MenuItem::Separator => out.push("-".into()),
            MenuItem::Heading(label) => out.push(format!("# {label}")),
            MenuItem::Role(_) | MenuItem::Buttons { .. } => {}
        }
    }
    out
}

fn has(labels: &[String], label: &str) -> bool {
    labels.iter().any(|l| l == label)
}

#[test]
fn the_folder_menu_has_every_view_sort_and_direction() {
    let here = Here {
        show_hidden: false,
        sort: SortOrder { key: SortKey::Created, ascending: false, folders_first: true },
        view: View::Columns,
        in_trash: false,
        recent: false,
        group: Default::default(),
        columns: Default::default(),
        archive: false,
        inside: false,
        column: None,
    };
    let l = labels(&menus::folder(ContextMenu::default(), &here, Some(&[])).items);
    for want in [
        "Open in terminal",
        "View > List",
        "View > Grid",
        "View > Columns \u{2713}",
        "Sort by > Created \u{2713}",
        "Sort by > Name",
        "Sort by > Ascending",
        "Sort by > Descending \u{2713}",
        "Sort by > Folders first \u{2713}",
        "Properties\u{2026}",
    ] {
        assert!(has(&l, want), "no {want:?} in {l:?}");
    }
    let recent = labels(&menus::folder(ContextMenu::default(), &Here { recent: true, ..here }, Some(&[])).items);
    assert!(!has(&recent, "Open in terminal") && !has(&recent, "Properties\u{2026}"), "{recent:?}");
}

#[test]
fn the_files_menu_offers_terminal_batch_rename_and_properties() {
    let mut cx = TestApp::new();
    trove::init(&mut cx);
    let one_folder = Target { paths: vec!["/x/Docs".into()], folders: 1, ..Target::default() };
    let l = labels(&menus::files(ContextMenu::default(), &one_folder).items);
    for want in ["Open in terminal", "Rename\u{2026}", "Copy path", "Properties\u{2026}"] {
        assert!(has(&l, want), "no {want:?} in {l:?}");
    }
    assert_eq!(l.last().map(String::as_str), Some("Properties\u{2026}"));

    let three = Target { paths: vec!["/x/a".into(), "/x/b".into(), "/x/c".into()], folders: 3, ..Target::default() };
    let l = labels(&menus::files(ContextMenu::default(), &three).items);
    assert!(has(&l, "Rename 3 items\u{2026}") && !has(&l, "Rename\u{2026}"), "{l:?}");
    assert!(!has(&l, "Open in terminal"), "a terminal opens on one folder");
}

#[test]
fn a_path_segment_menu_lists_the_folders_beside_it() {
    let path = Path::new("/home/me/Documents");
    let siblings = ["Desktop".to_owned(), "Documents".to_owned(), "Music".to_owned()];
    let l = labels(&menus::crumb(ContextMenu::default(), path, Some(&siblings)).items);
    assert_eq!(
        l,
        [
            "Open in new tab",
            "Open in terminal",
            "Copy path",
            "-",
            "Folders beside it > Desktop",
            "Folders beside it > Documents \u{2713}",
            "Folders beside it > Music",
        ]
    );
    let waiting = labels(&menus::crumb(ContextMenu::default(), path, None).items);
    assert!(has(&waiting, "Folders beside it > Looking\u{2026}"), "{waiting:?}");

    let mut h = Harness::new();
    h.go("Documents");
    let bar = h.root_view().read(&h.cx).pathbar().clone();
    let beside = bar.read(&h.cx).siblings(&h.p("Documents")).map(<[String]>::to_vec);
    assert_eq!(
        beside.as_deref(),
        Some(
            &["Desktop", "Documents", "Downloads", "Logs", "Music", "Pictures", "Projects", "Videos"].map(String::from)
                [..]
        ),
        "the fixture's folders, hidden ones left out"
    );
}

#[test]
fn sort_by_created_and_both_directions() {
    let mut h = Harness::new();
    h.act(SortBy(SortKey::Created));
    let sort = h.tab().read(&h.cx).sort();
    assert_eq!((sort.key, sort.ascending), (SortKey::Created, false), "newest first");
    h.act(SortAscending);
    assert!(h.tab().read(&h.cx).sort().ascending);
    h.act(SortDescending);
    assert!(!h.tab().read(&h.cx).sort().ascending);
    assert_eq!(h.tab().read(&h.cx).sort().key, SortKey::Created);
}

#[test]
fn reload_keeps_rows_until_the_first_listing_batch() {
    let mut h = Harness::private();
    let tab = h.tab();
    let rows = tab.read(&h.cx).visible().to_vec();
    assert!(!rows.is_empty());
    std::fs::write(h.p("added.txt"), "").unwrap();
    h.cx.dispatch_action(h.window.id(), &Reload);
    assert_eq!(tab.read(&h.cx).visible(), rows);
    h.settle();
    assert_eq!(tab.read(&h.cx).visible().len(), rows.len() + 1);
}

#[test]
fn type_select_takes_capitals_dashes_and_underscores() {
    let mut h = Harness::private();
    std::fs::write(h.p("snake_case.md"), "").unwrap();
    std::fs::write(h.p("snake-case.md"), "").unwrap();
    h.act(Reload);
    h.act(FocusFiles);
    for k in ["s", "n", "a", "k", "e", "_->_"] {
        h.key(k);
    }
    assert_eq!(h.selected(), ["snake_case.md"]);
    h.cx.advance_clock(2.);
    for k in ["s", "n", "a", "k", "e", "-"] {
        h.key(k);
    }
    assert_eq!(h.selected(), ["snake-case.md"]);

    h.go("Downloads");
    h.act(FocusFiles);
    for k in ["o", "p", "e", "n", "shift-s->S", "shift-u->U", "shift-s->S", "shift-e->E"] {
        h.key(k);
    }
    assert_eq!(h.selected(), ["openSUSE-Tumbleweed.iso"]);
    h.cx.advance_clock(2.);
    h.key("shift-t->T");
    assert_eq!(h.selected(), ["trove-0.1.0.tar.gz"], "a capital starts a name in either case");
}

#[test]
fn adwaita_folder_and_tab_shortcuts() {
    if nd::theme::Preset::current() != nd::theme::Preset::Adwaita {
        return;
    }
    let mut h = Harness::new();
    h.go("Documents");
    h.act(NewTab);
    h.key("alt-home");
    assert_eq!(h.tab().read(&h.cx).location(), &trove::Location::Dir(h.root.clone()));
    h.key("ctrl-pageup");
    assert_eq!(h.tab().read(&h.cx).location(), &trove::Location::Dir(h.p("Documents")));
    h.key("ctrl-pagedown");
    h.act(FocusFiles);
    h.pick(&["todo.txt"]);
    h.key("alt-enter");
    let sheet = h.sheet();
    assert!(nd::test::text(&mut h.cx, sheet).contains("todo.txt"));
}

#[cfg(unix)]
#[test]
fn properties_change_permissions_and_undo_takes_them_back() {
    let mut h = Harness::private();
    let file = h.p("todo.txt");
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
    h.pick(&["todo.txt"]);
    h.act(Properties);
    let sheet = h.sheet();
    let text = nd::test::text(&mut h.cx, sheet);
    for want in ["todo.txt", "Kind", "Text", "Size", "Modified", "Owner", "Permissions"] {
        assert!(text.contains(want), "no {want:?} in {text}");
    }
    let exec = nd::test::by_test_id(&mut h.cx, sheet, "perm-owner-execute").expect("a checkbox");
    assert_eq!(exec.checked, Some(false));

    h.emit_in(sheet, "perm-owner-execute", Toggled { checked: true });
    let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o7777;
    assert_eq!(mode(&file), 0o744);
    let exec = nd::test::by_test_id(&mut h.cx, sheet, "perm-owner-execute").expect("a checkbox");
    assert_eq!(exec.checked, Some(true), "the box shows what the file has now");

    h.cx.close_window(sheet);
    h.settle();
    h.act(Undo);
    assert_eq!(mode(&file), 0o644);
}

#[cfg(unix)]
#[test]
fn properties_over_several_items_show_mixed_bits_and_the_total() {
    let mut h = Harness::private();
    std::fs::set_permissions(h.p("todo.txt"), std::fs::Permissions::from_mode(0o600)).unwrap();
    std::fs::set_permissions(h.p("Notes.md"), std::fs::Permissions::from_mode(0o644)).unwrap();
    h.pick(&["Notes.md", "todo.txt"]);
    h.act(Properties);
    let sheet = h.sheet();
    let text = nd::test::text(&mut h.cx, sheet);
    assert!(text.contains("2 items") && text.contains("2 files"), "{text}");
    let read = nd::test::by_test_id(&mut h.cx, sheet, "perm-group-read").expect("a checkbox");
    assert_eq!(read.value.as_deref(), Some("mixed"), "{read:?}");
    h.emit_in(sheet, "perm-group-read", Toggled { checked: true });
    let mode = |p: PathBuf| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!((mode(h.p("Notes.md")), mode(h.p("todo.txt"))), (0o644, 0o640));
}

#[test]
fn batch_rename_previews_flags_conflicts_and_undoes_as_one() {
    let mut h = Harness::private();
    h.go("Documents");
    h.pick(&["chapter1.md", "chapter2.md", "chapter10.md"]);
    h.act(BatchRename);
    let sheet = h.sheet();
    h.emit_in(sheet, "rename-find", TextChanged { text: "chapter".into() });
    h.emit_in(sheet, "rename-with", TextChanged { text: "Part ".into() });
    let text = nd::test::text(&mut h.cx, sheet);
    assert!(text.contains("Part 1.md") && text.contains("Part 2.md"), "{text}");
    assert!(text.contains("3 of 3 names change"), "{text}");

    h.emit_in(sheet, "rename-with", TextChanged { text: "Roadmap.pptx".into() });
    h.emit_in(sheet, "rename-regex", Toggled { checked: true });
    h.emit_in(sheet, "rename-find", TextChanged { text: r"^chapter1\.md$".into() });
    let text = nd::test::text(&mut h.cx, sheet);
    assert!(text.contains("Already exists") && text.contains("1 name can\u{2019}t be used"), "{text}");
    let commit = nd::test::by_test_id(&mut h.cx, sheet, "rename-commit").expect("a button");
    assert!(!commit.enabled, "a taken name stops the rename");

    h.emit_in(sheet, "rename-mode", SelectChanged { index: 1 });
    h.emit_in(sheet, "rename-base", TextChanged { text: "Chapter".into() });
    let text = nd::test::text(&mut h.cx, sheet);
    assert!(text.contains("Chapter 01.md") && text.contains("3 of 3 names change"), "{text}");
    h.emit_in(sheet, "rename-commit", ClickEvent);

    let names = |h: &Harness| {
        let mut n: Vec<String> = std::fs::read_dir(h.p("Documents"))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|n| n.to_lowercase().starts_with("chapter"))
            .collect();
        n.sort();
        n
    };
    assert_eq!(names(&h), ["Chapter 01.md", "Chapter 02.md", "Chapter 03.md"]);
    assert_eq!(h.selected().len(), 3, "the renamed items stay selected");
    h.act(Undo);
    assert_eq!(names(&h), ["chapter1.md", "chapter10.md", "chapter2.md"], "one undo puts every name back");
}

#[test]
fn split_view_keeps_both_histories_and_closes_on_the_active_folder() {
    let mut h = Harness::new();
    let first = h.tab();
    let id = h.window.id();
    let present = |h: &mut Harness, name: &str| nd::test::by_test_id(&mut h.cx, id, name).is_some();
    assert!(!present(&mut h, "folder-panes"));
    h.act(FocusFiles);
    h.key("f3");
    assert!(present(&mut h, "folder-panes"));
    let second = h.root_view().read(&h.cx).other_pane().unwrap().clone();
    assert_eq!(h.tab(), first);
    assert_eq!(h.root_view().read(&h.cx).tabs().len(), 1);
    h.go("Documents");
    h.act(GridView);
    h.key("f6");
    assert_eq!(h.tab(), second);
    assert_eq!(second.read(&h.cx).location(), &trove::Location::Dir(h.root.clone()));
    assert_eq!(second.read(&h.cx).view(), View::List);
    h.go("Downloads");
    h.act(NewTab);
    assert!(!present(&mut h, "folder-panes"));
    h.act(PreviousTab);
    assert_eq!(h.tab(), second);
    assert!(present(&mut h, "second-files-table"));
    h.act(TogglePreview);
    let root = h.root_view();
    let preview = root.read(&h.cx).preview().clone();
    assert_eq!(preview.read(&h.cx).title().as_deref(), Some("Downloads"));
    let tab = first.read(&h.cx);
    let row = tab.list_state().row_of(&tab.visible()[0]).unwrap();
    h.emit_in(id, "files-grid", nd::virtual_list::RowsSelected { rows: vec![row], cursor: Some(row) });
    assert_eq!(h.tab(), first);
    let selected = h.selected().pop().unwrap();
    let window = root.read(&h.cx);
    assert_eq!(window.pathbar().read(&h.cx).segments().last().unwrap().label, "Documents");
    assert!(window.status().read(&h.cx).summary(&h.cx).0.contains(&selected));
    assert_eq!(preview.read(&h.cx).title(), Some(selected));
    h.act(Back);
    assert_eq!(first.read(&h.cx).location(), &trove::Location::Dir(h.root.clone()));
    assert_eq!(second.read(&h.cx).location(), &trove::Location::Dir(h.p("Downloads")));
    h.act(SwitchPane);
    h.act(ToggleSplit);
    assert_eq!(h.tab(), second);
    assert!(present(&mut h, "files-table"));
    assert!(!present(&mut h, "second-files-table"));
    assert!(h.root_view().read(&h.cx).other_pane().is_none());
}

#[test]
fn tab_into_the_other_pane_makes_its_selection_the_one_commands_act_on() {
    let mut h = Harness::new();
    let id = h.window.id();
    h.act(ToggleSplit);
    let first = h.tab();
    let second = h.root_view().read(&h.cx).other_pane().unwrap().clone();
    h.act(FocusFiles);
    for (key, want) in [("tab", &second), ("shift-tab", &first)] {
        for _ in 0..40 {
            h.key(key);
            if h.tab() == *want {
                break;
            }
        }
        assert_eq!(h.tab(), *want, "{key} reaches the other list");
        let list = want.read(&h.cx).focus_target();
        let (focused, tree) = (h.cx.focused(id).unwrap(), h.cx.semantic_window(id).unwrap());
        let node = tree.root.iter().find(|n| n.test_id.as_deref() == Some(list)).unwrap();
        assert!(node.find(focused).is_some(), "{key} leaves the keys on {list}");
    }
}

#[test]
fn terminal_panel_only_mounts_while_open() {
    let mut h = Harness::new();
    let window = h.window.id();
    let mounted = |h: &mut Harness| nd::test::by_test_id(&mut h.cx, window, "terminal-panel").is_some();
    assert!(!mounted(&mut h));
    h.act(FocusFiles);
    h.key("f4");
    assert!(mounted(&mut h));
    h.go("Documents");
    assert!(mounted(&mut h));
    h.act(ToggleTerminal);
    assert!(!mounted(&mut h));
}

#[test]
fn tags_and_a_rating_from_properties_show_in_the_listing_and_undo() {
    let mut h = Harness::private();
    let file = h.p("Desktop/Meeting notes.txt");
    h.go("Desktop");
    h.pick(&["Meeting notes.txt"]);
    h.act(Properties);
    let sheet = h.sheet();
    h.emit_in(sheet, "properties-tags", TextChanged { text: "work, urgent".into() });
    h.emit_in(sheet, "properties-tags", TextEditingEnded { text: "work, urgent".into() });
    // Finder keeps tags and no rating.
    let rated = trove_ops::marks::RATINGS;
    if rated {
        h.emit_in(sheet, "properties-star-4", ClickEvent);
    }
    let marks = trove_ops::marks::read(&file);
    assert_eq!(marks.tags, ["work", "urgent"]);
    assert_eq!(marks.rating, if rated { 8 } else { 0 });
    h.cx.close_window(sheet);
    h.settle();
    let main = h.window.id();
    let shown = nd::test::text(&mut h.cx, main);
    let stars = if rated { "\u{2605}\u{2605}\u{2605}\u{2605}" } else { "" };
    for want in ["work", "urgent", stars] {
        assert!(shown.contains(want), "no {want:?} in {shown}");
    }
    // The rating and the tags were saved apart, so they come back apart.
    if rated {
        h.act(Undo);
        assert_eq!(trove_ops::marks::read(&file).rating, 0);
    }
    h.act(Undo);
    assert!(trove_ops::marks::read(&file).is_empty());
    assert!(nd::test::by_test_id(&mut h.cx, main, "marks-Meeting notes.txt").is_none(), "undo reads the row again");
}

#[test]
fn rating_a_file_leaves_tags_that_changed_since_properties_opened() {
    if !trove_ops::marks::RATINGS {
        return;
    }
    let mut h = Harness::private();
    let file = h.p("Desktop/Meeting notes.txt");
    h.go("Desktop");
    h.pick(&["Meeting notes.txt"]);
    h.act(Properties);
    let sheet = h.sheet();
    let tags = trove_ops::marks::Edit { tags: Some(vec!["elsewhere".into()]), rating: None };
    trove_ops::marks::write(&file, &tags).unwrap();
    h.emit_in(sheet, "properties-star-4", ClickEvent);
    let marks = trove_ops::marks::read(&file);
    assert_eq!((marks.tags, marks.rating), (vec!["elsewhere".to_owned()], 8));
}

#[test]
fn other_application_searches_the_apps_and_opens_with_the_one_chosen() {
    let mut h = Harness::private();
    h.pick(&["todo.txt"]);
    h.act(OtherApp);
    let sheet = h.sheet();
    let shown = nd::test::text(&mut h.cx, sheet);
    assert!(shown.contains("Document Viewer") && shown.contains("Image Viewer"), "{shown}");
    h.emit_in(sheet, "apps-search", TextChanged { text: "editor".into() });
    let shown = nd::test::text(&mut h.cx, sheet);
    assert!(shown.contains("Text Editor") && !shown.contains("Image Viewer"), "{shown}");
    h.emit_in(sheet, "apps-open", ClickEvent);
    assert!(!h.cx.window_ids().any(|w| w == sheet), "the sheet closes once an app is chosen");
}
